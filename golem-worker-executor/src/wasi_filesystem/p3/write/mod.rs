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

use super::*;

pub(super) type P3WriteFutureResult =
    wasmtime::Result<Result<(usize, WritePlacement), types::ErrorCode>>;

/// The write task's report of a chunk. The error of a chunk is a trap.
type FilesystemWriteReport = wasmtime::Result<(usize, FilesystemWriteResult)>;

pub struct FilesystemWriteChunk {
    result_tx: tokio::sync::oneshot::Sender<FilesystemWriteReport>,
    bytes: Bytes,
}

#[derive(Clone, Debug)]
pub(super) enum FilesystemWriteFailure {
    Guest(types::ErrorCode),
}

pub(super) type FilesystemWriteResult = Result<(), FilesystemWriteFailure>;

pub struct FilesystemWriteConsumer {
    chunks_tx: Option<tokio::sync::mpsc::UnboundedSender<FilesystemWriteChunk>>,
    pending_chunk: Option<PendingFilesystemWriteChunk>,
}

struct PendingFilesystemWriteChunk {
    result_rx: tokio::sync::oneshot::Receiver<FilesystemWriteReport>,
}

impl PendingFilesystemWriteChunk {
    /// Polls the write task's report of the chunk. A task that drops the chunk without a report
    /// is an error.
    fn poll_result(&mut self, cx: &mut Context<'_>) -> Poll<FilesystemWriteReport> {
        Pin::new(&mut self.result_rx).poll(cx).map(|result| {
            result.unwrap_or_else(|_| {
                Err(wasmtime::Error::msg(
                    "filesystem write task dropped before reporting its effect",
                ))
            })
        })
    }
}

impl FilesystemWriteConsumer {
    pub fn new(chunks_tx: tokio::sync::mpsc::UnboundedSender<FilesystemWriteChunk>) -> Self {
        Self {
            chunks_tx: Some(chunks_tx),
            pending_chunk: None,
        }
    }

    fn cancel(&mut self) {
        self.chunks_tx.take();
    }

    pub async fn finish_native(&mut self) -> wasmtime::Result<()> {
        self.cancel();
        if let Some(pending) = &mut self.pending_chunk {
            let outcome = std::future::poll_fn(|cx| pending.poll_result(cx)).await;
            self.pending_chunk = None;
            let (_, result) = outcome?;
            filesystem_write_result_to_wasi(result)?.map_err(wasmtime::Error::from)?;
        }
        Ok(())
    }

    pub async fn write_native(&mut self, bytes: Bytes) -> wasmtime::Result<usize> {
        if let Some(pending) = &mut self.pending_chunk {
            let outcome = std::future::poll_fn(|cx| pending.poll_result(cx)).await;
            self.pending_chunk = None;
            let (_, result) = outcome?;
            filesystem_write_result_to_wasi(result)?.map_err(wasmtime::Error::from)?;
        }
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        self.chunks_tx
            .as_ref()
            .ok_or_else(|| wasmtime::Error::msg("filesystem write stream closed"))?
            .send(FilesystemWriteChunk { result_tx, bytes })
            .map_err(|_| wasmtime::Error::msg("filesystem write task dropped"))?;
        let pending = self
            .pending_chunk
            .insert(PendingFilesystemWriteChunk { result_rx });
        let outcome = std::future::poll_fn(|cx| pending.poll_result(cx)).await;
        self.pending_chunk = None;
        let (written, result) = outcome?;
        filesystem_write_result_to_wasi(result)?.map_err(wasmtime::Error::from)?;
        Ok(written)
    }
}

impl<D> StreamConsumer<D> for FilesystemWriteConsumer {
    type Item = u8;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        store: StoreContextMut<D>,
        src: Source<Self::Item>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let mut src = src.as_direct(store);

        if finish {
            self.cancel();
            if self.pending_chunk.is_none() {
                return Poll::Ready(Ok(StreamResult::Cancelled));
            }
        }

        loop {
            // Wait for the write task's report of the chunk in flight before reading more.
            // The receiver must be polled here (not just stored) so its waker is registered;
            // otherwise the write task's report could be missed, hanging the stream.
            if let Some(pending) = &mut self.pending_chunk {
                let result = match pending.poll_result(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(result) => result,
                };
                self.pending_chunk = None;
                return match result {
                    Ok((written, Ok(()))) => {
                        src.mark_read(written);
                        Poll::Ready(Ok(if finish {
                            StreamResult::Cancelled
                        } else {
                            StreamResult::Completed
                        }))
                    }
                    Ok((written, Err(FilesystemWriteFailure::Guest(_)))) => {
                        self.chunks_tx.take();
                        src.mark_read(written);
                        Poll::Ready(Ok(StreamResult::Dropped))
                    }
                    Err(error) => {
                        self.chunks_tx.take();
                        Poll::Ready(Err(error))
                    }
                };
            }

            let bytes = src.remaining();
            if bytes.is_empty() {
                return Poll::Ready(Ok(StreamResult::Completed));
            }

            let Some(chunks_tx) = &self.chunks_tx else {
                return Poll::Ready(Ok(StreamResult::Dropped));
            };

            let (result_tx, result_rx) = tokio::sync::oneshot::channel();
            chunks_tx
                .send(FilesystemWriteChunk {
                    result_tx,
                    bytes: Bytes::copy_from_slice(bytes),
                })
                .map_err(|_| wasmtime::Error::msg("filesystem write task dropped"))?;
            self.pending_chunk = Some(PendingFilesystemWriteChunk { result_rx });
            // Loop back to poll the freshly created receiver and register its waker.
        }
    }
}

impl Drop for FilesystemWriteConsumer {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Writes the guest's data stream to the agent filesystem chunk by chunk, in a task of the
/// Store. Each chunk's write is an effect at the stream's next ordering point, and its
/// acknowledgement reaches the guest at the ordering point after it; the stream's result gets a
/// release of its own when the guest ends the stream. The file effect is driven by the input
/// stream, never by the liveness of the returned result future. The bytes are not recorded:
/// on replay the guest issues the same writes, which rebuild the agent filesystem.
pub struct FilesystemWriteTask<Ctx> {
    chunks_rx: tokio::sync::mpsc::UnboundedReceiver<FilesystemWriteChunk>,
    result_tx: tokio::sync::oneshot::Sender<wasmtime::Result<Result<(), types::ErrorCode>>>,
    descriptor: AgentDescriptor,
    placement: WritePlacement,
    activity: TailActivity,
    order: StreamOrder,
    _authorization_permit: Option<LiveAuthorizationPermit>,
    _phantom: PhantomData<fn() -> Ctx>,
}

impl<Ctx> FilesystemWriteTask<Ctx> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chunks_rx: tokio::sync::mpsc::UnboundedReceiver<FilesystemWriteChunk>,
        result_tx: tokio::sync::oneshot::Sender<wasmtime::Result<Result<(), types::ErrorCode>>>,
        descriptor: AgentDescriptor,
        placement: WritePlacement,
        activity: TailActivity,
        order: StreamOrder,
        authorization_permit: Option<LiveAuthorizationPermit>,
    ) -> Self {
        Self {
            chunks_rx,
            result_tx,
            descriptor,
            placement,
            activity,
            order,
            _authorization_permit: authorization_permit,
            _phantom: PhantomData,
        }
    }
}

impl<Ctx> FilesystemWriteTask<Ctx>
where
    Ctx: WorkerCtx,
{
    pub async fn run<U: Send + 'static>(
        self,
        accessor: &impl crate::durable_host::concurrent::DurableAccess<U, DurableP3<Ctx>>,
    ) -> wasmtime::Result<()> {
        let FilesystemWriteTask {
            mut chunks_rx,
            mut result_tx,
            descriptor,
            placement,
            activity,
            mut order,
            _authorization_permit,
            _phantom,
        } = self;
        let result = run_streaming_filesystem_write(
            accessor,
            &mut chunks_rx,
            &descriptor,
            placement,
            &activity,
            &mut order,
        )
        .await;
        if result.is_err() {
            // A trap stops the guest; its release is not recorded.
            let _ = result_tx.send(result);
            return Ok(());
        }
        let delivery = tokio::select! {
            biased;
            () = result_tx.closed() => return Ok(()),
            delivery = order.delivery() => delivery.map_err(wasmtime::Error::from)?,
        };
        let _ = result_tx.send(result);
        delivery.delivered().await.map_err(wasmtime::Error::from)?;
        Ok(())
    }
}

pub(super) async fn wait_filesystem_task_result(
    result_rx: tokio::sync::oneshot::Receiver<wasmtime::Result<Result<(), types::ErrorCode>>>,
    interrupt: FilesystemInterruptSignal,
) -> wasmtime::Result<Result<(), types::ErrorCode>> {
    observe_filesystem_operation(interrupt, result_rx)
        .await
        .map_err(wasmtime::Error::from)?
        .unwrap_or_else(|_| Err(wasmtime::Error::msg("filesystem stream task dropped")))
}

async fn run_streaming_filesystem_write<Ctx: WorkerCtx, U: Send + 'static>(
    accessor: &impl crate::durable_host::concurrent::DurableAccess<U, DurableP3<Ctx>>,
    chunks_rx: &mut tokio::sync::mpsc::UnboundedReceiver<FilesystemWriteChunk>,
    descriptor: &AgentDescriptor,
    mut placement: WritePlacement,
    activity: &TailActivity,
    order: &mut StreamOrder,
) -> wasmtime::Result<Result<(), types::ErrorCode>> {
    let mut result: FilesystemWriteResult = Ok(());
    // Safe park: each chunk is guest-produced stream data.
    while let Some(mut chunk) = activity.park(chunks_rx.recv()).await {
        let written_len = if result.is_ok() {
            match write_stream_chunk(
                accessor,
                descriptor,
                &mut placement,
                order,
                chunk.bytes.clone(),
            )
            .await
            {
                Ok(Ok(written)) => written,
                Ok(Err(error)) => {
                    result = Err(FilesystemWriteFailure::Guest(error));
                    0
                }
                Err(trap) => {
                    let _ = chunk.result_tx.send(Err(copy_stream_trap(&trap)));
                    return Err(trap);
                }
            }
        } else {
            0
        };

        let delivery = tokio::select! {
            biased;
            () = chunk.result_tx.closed() => None,
            delivery = order.delivery() => Some(delivery),
        };
        let Some(delivery) = delivery else {
            return Err(wasmtime::Error::msg(
                "filesystem write progress could not be delivered",
            ));
        };
        let delivery = match delivery {
            Ok(delivery) => delivery,
            Err(error) => {
                let _ = chunk.result_tx.send(Err(error.clone().into()));
                return Err(error.into());
            }
        };
        let _ = chunk.result_tx.send(Ok((written_len, result.clone())));
        delivery.delivered().await.map_err(wasmtime::Error::from)?;
    }

    filesystem_write_result_to_wasi(result)
}

/// The ordered write of one chunk, shared by guest consumers and native writers. The caller
/// releases the acknowledgement at the next delivery point, after observing this result.
pub async fn write_stream_chunk<Ctx: WorkerCtx, U: Send + 'static>(
    accessor: &impl crate::durable_host::concurrent::DurableAccess<U, DurableP3<Ctx>>,
    descriptor: &AgentDescriptor,
    placement: &mut WritePlacement,
    order: &mut StreamOrder,
    bytes: Bytes,
) -> wasmtime::Result<Result<usize, types::ErrorCode>> {
    let generation = filesystem_generation::<Ctx, U>(accessor);
    if !descriptor.with_node(|node| matches!(node, OpenNode::File(_))) {
        return Ok(Err(types::ErrorCode::BadDescriptor));
    }
    let descriptor = descriptor.clone();
    let at = *placement;
    let operation = async move {
        let result = generation
            .call_when_ready(|handle| {
                descriptor.with_node(|node| match node {
                    OpenNode::File(file) => {
                        agent_filesystem::write(handle, file, at, bytes.clone())
                    }
                    OpenNode::Directory(_) => Err(agent_filesystem::AccessError::NotAFile),
                })
            })
            .await;
        p3_agent_write_result(result, at)
    };
    match order
        .effect(operation)
        .await
        .map_err(wasmtime::Error::from)??
    {
        Ok((written, next)) => {
            *placement = next;
            Ok(Ok(written))
        }
        Err(error) => Ok(Err(error)),
    }
}

pub(super) fn filesystem_write_result_to_wasi(
    result: FilesystemWriteResult,
) -> wasmtime::Result<Result<(), types::ErrorCode>> {
    match result {
        Ok(()) => Ok(Ok(())),
        Err(FilesystemWriteFailure::Guest(error)) => Ok(Err(error)),
    }
}

#[cfg(test)]
mod tests;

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

pub const FILESYSTEM_READ_CHUNK_SIZE: usize = 64 * 1024;

pub type FilesystemReadResult = wasmtime::Result<Result<(), types::ErrorCode>>;

/// The position of a read stream in its file.
pub struct FileReadCursor {
    descriptor: AgentDescriptor,
    offset: u64,
}

impl FileReadCursor {
    pub fn new(descriptor: AgentDescriptor, offset: u64) -> Self {
        Self { descriptor, offset }
    }

    /// Starts a read of at most `length` bytes at the cursor through the Store's generation
    /// handle at the read. An empty result is the end of the file. The cursor moves only when
    /// the guest gets the bytes ([`Self::advance`]).
    pub fn read(
        &self,
        generation_handle: &FilesystemGenerationHandle,
        length: usize,
        interrupt: FilesystemInterruptSignal,
    ) -> FilesystemResult<impl Future<Output = FilesystemResult<Bytes>> + Send + 'static + use<>>
    {
        if !self
            .descriptor
            .with_node(|node| matches!(node, OpenNode::File(_)))
        {
            return Err(types::ErrorCode::BadDescriptor.into());
        }
        let descriptor = self.descriptor.clone();
        let generation = generation_handle.clone();
        let range = agent_filesystem::ReadRange {
            offset: self.offset,
            length,
        };
        Ok(observe_p3_filesystem(interrupt, async move {
            generation
                .call_when_ready(|handle| {
                    descriptor.with_node(|node| match node {
                        OpenNode::File(file) => agent_filesystem::read_file(handle, file, range),
                        OpenNode::Directory(_) => unreachable!("read cursor must hold a file"),
                    })
                })
                .await
                .map_err(p3_agent_error)
        }))
    }

    /// Moves the cursor past `read` bytes that the guest got.
    pub fn advance(&mut self, read: usize) -> FilesystemResult<()> {
        self.offset = self
            .offset
            .checked_add(read as u64)
            .ok_or(types::ErrorCode::Overflow)?;
        Ok(())
    }
}

/// A read that the producer asks the read task for.
pub struct ReadDemand {
    length: usize,
    reply: tokio::sync::oneshot::Sender<ReadReply>,
}

/// The read task's answer to a demand.
pub enum ReadReply {
    Data(Bytes),
    /// The stream ended: at the end of the file or at a failed read. The stream's result says
    /// which.
    End,
    /// The read trapped.
    Failed(wasmtime::Error),
}

/// The guest's side of a `read-via-stream`. The bytes that the open call read come first; each
/// later read is a demand to the stream's [`FilesystemReadTask`], which reads and releases the
/// bytes at the stream's ordering points.
pub struct FilesystemReadProducer {
    buffered: Bytes,
    stream: ReadStream,
}

enum ReadStream {
    /// The stream can read more; `pending` is the reply to the demand in flight.
    Open {
        demands: tokio::sync::mpsc::Sender<ReadDemand>,
        pending: Option<tokio::sync::oneshot::Receiver<ReadReply>>,
    },
    Ended,
}

impl FilesystemReadProducer {
    pub(crate) fn empty() -> Self {
        Self {
            buffered: Bytes::new(),
            stream: ReadStream::Ended,
        }
    }

    /// The producer of a stream whose first bytes are `buffered`, with later reads demanded
    /// through `demands`.
    pub fn new(buffered: Bytes, demands: tokio::sync::mpsc::Sender<ReadDemand>) -> Self {
        Self {
            buffered,
            stream: ReadStream::Open {
                demands,
                pending: None,
            },
        }
    }

    pub(crate) async fn read_native(&mut self, length: usize) -> wasmtime::Result<Bytes> {
        if length == 0 {
            return Ok(Bytes::new());
        }
        if !self.buffered.is_empty() {
            return Ok(self.take_buffered(length));
        }
        match std::future::poll_fn(|cx| self.poll_reply(cx, length.min(FILESYSTEM_READ_CHUNK_SIZE)))
            .await?
        {
            ReadReply::Data(bytes) => {
                self.buffered = bytes;
                Ok(self.take_buffered(length))
            }
            ReadReply::End => {
                self.stream = ReadStream::Ended;
                Ok(Bytes::new())
            }
            ReadReply::Failed(error) => {
                self.stream = ReadStream::Ended;
                Err(error)
            }
        }
    }

    fn take_buffered(&mut self, length: usize) -> Bytes {
        let length = self.buffered.len().min(length);
        self.buffered.split_to(length)
    }

    fn has_pending(&self) -> bool {
        matches!(
            self.stream,
            ReadStream::Open {
                pending: Some(_),
                ..
            }
        )
    }

    /// Polls the reply to the demand in flight, or sends a demand for `length` bytes.
    fn poll_reply(
        &mut self,
        cx: &mut Context<'_>,
        length: usize,
    ) -> Poll<wasmtime::Result<ReadReply>> {
        let ReadStream::Open { demands, pending } = &mut self.stream else {
            return Poll::Ready(Ok(ReadReply::End));
        };
        loop {
            if let Some(reply) = pending {
                let reply = match Pin::new(reply).poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(reply) => reply,
                };
                *pending = None;
                return Poll::Ready(reply.map_err(|_| {
                    wasmtime::Error::msg("filesystem read task dropped before replying")
                }));
            }
            let (reply, reply_rx) = tokio::sync::oneshot::channel();
            if demands.try_send(ReadDemand { length, reply }).is_err() {
                // The producer keeps at most one demand in flight, so the channel is never
                // full; a closed channel means the read task is gone.
                return Poll::Ready(Err(wasmtime::Error::msg("filesystem read task is gone")));
            }
            *pending = Some(reply_rx);
        }
    }
}

impl<D> StreamProducer<D> for FilesystemReadProducer {
    type Item = u8;
    type Buffer = BytesMut;

    fn poll_produce<'a>(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut store: StoreContextMut<'a, D>,
        dst: Destination<'a, Self::Item, Self::Buffer>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        // A demand in flight may already have its ordering point, so a cancelled read still
        // waits for its bytes and returns them.
        let pending = self.has_pending();
        if finish && !pending {
            return Poll::Ready(Ok(StreamResult::Cancelled));
        }
        if !pending && dst.remaining(store.as_context_mut()) == Some(0) {
            return Poll::Ready(Ok(StreamResult::Completed));
        }

        let mut dst = dst.as_direct(store, FILESYSTEM_READ_CHUNK_SIZE);
        let length = dst.remaining().len().min(FILESYSTEM_READ_CHUNK_SIZE);
        if !pending && !self.buffered.is_empty() {
            let bytes = self.take_buffered(length);
            let length = bytes.len();
            dst.remaining()[..length].copy_from_slice(&bytes);
            dst.mark_written(length);
            return Poll::Ready(Ok(StreamResult::Completed));
        }
        match self.poll_reply(cx, length) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(ReadReply::Data(bytes))) => {
                self.buffered = bytes;
                let bytes = self.take_buffered(length);
                let length = bytes.len();
                dst.remaining()[..length].copy_from_slice(&bytes);
                dst.mark_written(length);
                Poll::Ready(Ok(StreamResult::Completed))
            }
            Poll::Ready(Ok(ReadReply::End)) => {
                self.stream = ReadStream::Ended;
                Poll::Ready(Ok(StreamResult::Dropped))
            }
            Poll::Ready(Ok(ReadReply::Failed(error)) | Err(error)) => {
                self.stream = ReadStream::Ended;
                Poll::Ready(Err(error))
            }
        }
    }
}

/// Reads a file stream on the guest's demand, in a task of the Store. Each read is an effect at
/// the stream's next ordering point, and its bytes reach the guest at the ordering point after
/// it, so replay reads the same bytes and releases them where the live run did. The stream's
/// result resolves in the release of its end; when the guest drops the stream before its end,
/// the result gets a release of its own.
pub struct FilesystemReadTask<Ctx> {
    demands: tokio::sync::mpsc::Receiver<ReadDemand>,
    cursor: FileReadCursor,
    order: StreamOrder,
    result_tx: tokio::sync::oneshot::Sender<FilesystemReadResult>,
    activity: TailActivity,
    _phantom: PhantomData<fn() -> Ctx>,
}

impl<Ctx: WorkerCtx> FilesystemReadTask<Ctx> {
    pub fn new(
        demands: tokio::sync::mpsc::Receiver<ReadDemand>,
        cursor: FileReadCursor,
        order: StreamOrder,
        result_tx: tokio::sync::oneshot::Sender<FilesystemReadResult>,
        activity: TailActivity,
    ) -> Self {
        Self {
            demands,
            cursor,
            order,
            result_tx,
            activity,
            _phantom: PhantomData,
        }
    }

    pub(crate) async fn run<U: Send + 'static>(
        self,
        accessor: &impl crate::durable_host::concurrent::DurableAccess<U, DurableP3<Ctx>>,
    ) -> wasmtime::Result<()> {
        let FilesystemReadTask {
            mut demands,
            mut cursor,
            mut order,
            mut result_tx,
            activity,
            _phantom,
        } = self;
        let result = loop {
            // Safe park: each demand is a guest read.
            let Some(mut demand) = activity.park(demands.recv()).await else {
                break Ok(Ok(()));
            };
            let read = match cursor.read(
                &filesystem_generation::<Ctx, U>(accessor),
                demand.length,
                filesystem_interrupt::<Ctx, U>(accessor),
            ) {
                Ok(read) => match order.effect(read).await {
                    Ok(read) => read,
                    Err(error) => Err(FilesystemError::trap(wasmtime::Error::from(error))),
                },
                Err(error) => Err(error),
            };
            let (reply, end) = match read {
                Ok(bytes) if bytes.is_empty() => (ReadReply::End, Some(Ok(Ok(())))),
                Ok(bytes) => (ReadReply::Data(bytes), None),
                Err(error) => match error.downcast() {
                    Ok(code) => (ReadReply::End, Some(Ok(Err(code)))),
                    Err(error) => {
                        if let Some(kind) = error.downcast_ref::<InterruptKind>().copied() {
                            let _ = result_tx.send(Err(wasmtime::Error::from(kind)));
                            let _ = demand.reply.send(ReadReply::Failed(error));
                        } else {
                            let _ = result_tx.send(Err(error));
                            let _ = demand.reply.send(ReadReply::End);
                        }
                        return Ok(());
                    }
                },
            };
            let delivery = tokio::select! {
                biased;
                () = demand.reply.closed() => None,
                delivery = order.delivery() => Some(delivery.map_err(wasmtime::Error::from)?),
            };
            let Some(delivery) = delivery else {
                // The guest dropped the stream; it never gets these bytes.
                match end {
                    Some(end) => break end,
                    None => continue,
                }
            };
            let (reply, end) = match reply {
                ReadReply::Data(bytes) => match cursor.advance(bytes.len()) {
                    Ok(()) => (ReadReply::Data(bytes), end),
                    Err(error) => (ReadReply::End, Some(Ok(Err(error.downcast()?)))),
                },
                reply => (reply, end),
            };
            if let Some(end) = end {
                let _ = result_tx.send(end);
                let _ = demand.reply.send(reply);
                delivery.delivered().await.map_err(wasmtime::Error::from)?;
                return Ok(());
            }
            let _ = demand.reply.send(reply);
            delivery.delivered().await.map_err(wasmtime::Error::from)?;
        };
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

#[cfg(test)]
mod tests;

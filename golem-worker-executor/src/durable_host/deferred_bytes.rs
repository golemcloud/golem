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

use std::io::Cursor;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::BytesMut;
use wasmtime::AsContextMut;
use wasmtime::StoreContextMut;
use wasmtime::component::{Destination, StreamProducer, StreamResult};

const STREAM_BUFFER_CAPACITY: usize = 8192;

enum State {
    Awaiting(tokio::sync::oneshot::Receiver<wasmtime::Result<Vec<u8>>>),
    Streaming(Cursor<BytesMut>),
    Done,
}

pub(super) struct DeferredByteProducer {
    state: State,
    task_dropped: &'static str,
}

impl DeferredByteProducer {
    pub(super) fn new(
        rx: tokio::sync::oneshot::Receiver<wasmtime::Result<Vec<u8>>>,
        task_dropped: &'static str,
    ) -> Self {
        Self {
            state: State::Awaiting(rx),
            task_dropped,
        }
    }
}

impl<D> StreamProducer<D> for DeferredByteProducer {
    type Item = u8;
    type Buffer = BytesMut;

    fn poll_produce<'a>(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut store: StoreContextMut<'a, D>,
        dst: Destination<'a, Self::Item, Self::Buffer>,
        _finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        loop {
            match &mut self.state {
                State::Awaiting(rx) => match Pin::new(rx).poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(Ok(contents))) => {
                        self.state =
                            State::Streaming(Cursor::new(BytesMut::from(contents.as_slice())));
                    }
                    Poll::Ready(Ok(Err(error))) => {
                        self.state = State::Done;
                        return Poll::Ready(Err(error));
                    }
                    Poll::Ready(Err(_)) => {
                        self.state = State::Done;
                        return Poll::Ready(Err(wasmtime::Error::msg(self.task_dropped)));
                    }
                },
                State::Streaming(contents) => {
                    if dst.remaining(store.as_context_mut()) == Some(0) {
                        return Poll::Ready(Ok(StreamResult::Completed));
                    }

                    let bytes = contents.get_ref();
                    let position = contents.position() as usize;
                    if position >= bytes.len() {
                        self.state = State::Done;
                        return Poll::Ready(Ok(StreamResult::Dropped));
                    }

                    let mut dst = dst.as_direct(store, STREAM_BUFFER_CAPACITY);
                    let remaining = &bytes[position..];
                    let n = remaining.len().min(dst.remaining().len());
                    dst.remaining()[..n].copy_from_slice(&remaining[..n]);
                    dst.mark_written(n);
                    contents.set_position((position + n) as u64);
                    return Poll::Ready(Ok(StreamResult::Completed));
                }
                State::Done => {
                    return Poll::Ready(Ok(StreamResult::Dropped));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;
    use tokio::sync::{mpsc, oneshot};
    use wasmtime::component::{Source, StreamConsumer, StreamReader};
    use wasmtime::{Config, Engine, Store};

    struct Sink(mpsc::UnboundedSender<Vec<u8>>);

    impl StreamConsumer<()> for Sink {
        type Item = u8;

        fn poll_consume(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            store: StoreContextMut<'_, ()>,
            source: Source<'_, u8>,
            finish: bool,
        ) -> Poll<wasmtime::Result<StreamResult>> {
            let mut source = source.as_direct(store);
            let bytes = source.remaining();
            let len = bytes.len();
            if len > 0 {
                self.0.send(bytes.to_vec()).unwrap();
            }
            source.mark_read(len);
            Poll::Ready(Ok(if finish {
                StreamResult::Dropped
            } else {
                StreamResult::Completed
            }))
        }
    }

    async fn drain(producer: DeferredByteProducer) -> wasmtime::Result<Vec<u8>> {
        let engine = Engine::new(Config::new().concurrency_support(true))?;
        let mut store = Store::new(&engine, ());
        let reader = StreamReader::new(&mut store, producer)?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        store
            .run_concurrent(async move |accessor| -> wasmtime::Result<Vec<u8>> {
                accessor.with(|mut store| reader.pipe(&mut store, Sink(tx)))?;
                let mut result = Vec::new();
                while let Some(chunk) = rx.recv().await {
                    result.extend(chunk);
                }
                Ok(result)
            })
            .await?
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn deferred_bytes_preserve_order_and_eof() {
        for len in [0, 1, 8191, 8192, 8193, 24593] {
            let bytes: Vec<_> = (0..len).map(|i| (i % 251) as u8).collect();
            let (tx, rx) = oneshot::channel();
            let producer = DeferredByteProducer::new(rx, "dropped");
            tx.send(Ok(bytes.clone())).unwrap();
            assert_eq!(drain(producer).await.unwrap(), bytes);
        }
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn deferred_bytes_distinguish_task_failure_and_cancellation() {
        let (tx, rx) = oneshot::channel();
        let producer = DeferredByteProducer::new(rx, "task dropped");
        drop(tx);
        assert!(format!("{:#}", drain(producer).await.unwrap_err()).contains("task dropped"));

        let (tx, rx) = oneshot::channel();
        let producer = DeferredByteProducer::new(rx, "task dropped");
        tx.send(Err(wasmtime::Error::msg("task failed"))).unwrap();
        assert!(format!("{:#}", drain(producer).await.unwrap_err()).contains("task failed"));

        let (tx, rx) = oneshot::channel();
        drop(DeferredByteProducer::new(rx, "task dropped"));
        assert!(tx.is_closed());
    }
}

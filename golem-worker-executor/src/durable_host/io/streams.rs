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

use crate::durable_host::io::native_wait::NativeIoWait;
use crate::durable_host::io::recipe::PollableOrigin;
use crate::durable_host::io::tcp_streams;
use crate::durable_host::io::{ManagedStdErr, ManagedStdOut};
use crate::durable_host::{DurabilityHost, DurableWorkerCtx};
use crate::model::event::InternalWorkerEvent;
use crate::wasi_filesystem::p2::types::{FileInputStream, FileOutputStream, FileStreamOperation};
use crate::workerctx::WorkerCtx;
use bytes::Bytes;
use wasmtime::component::Resource;
use wasmtime_wasi::StreamError;
use wasmtime_wasi::p2::bindings::io::streams::{
    Host, HostInputStream, HostOutputStream, InputStream, OutputStream, Pollable,
};

// Raw TCP input and raw TCP splice have no durable call to complete.
// Race only their native wait, never file operations or resource deletion.
pub(super) async fn interruptible_tcp_input<T>(
    native: impl Future<Output = Result<T, StreamError>>,
    wait: NativeIoWait,
) -> Result<T, StreamError> {
    wait.wait(native)
        .await
        .unwrap_or_else(|kind| Err(StreamError::Trap(wasmtime::Error::from_anyhow(kind.into()))))
}

impl<Ctx: WorkerCtx> HostInputStream for DurableWorkerCtx<Ctx> {
    async fn read(
        &mut self,
        self_: Resource<InputStream>,
        len: u64,
    ) -> Result<Vec<u8>, StreamError> {
        let handle = self_.rep();
        self.observe_function_call("io::streams::input_stream", "read");
        if self.state.open_tcp_input_streams.contains_key(&handle) {
            tcp_streams::read(self, handle, len).await
        } else if let Some((stream, operation)) = self.file_input_stream(handle) {
            stream
                .read(len, operation)
                .await
                .map(|bytes| bytes.to_vec())
        } else {
            HostInputStream::read(self.table(), self_, len).await
        }
    }

    async fn blocking_read(
        &mut self,
        self_: Resource<InputStream>,
        len: u64,
    ) -> Result<Vec<u8>, StreamError> {
        let handle = self_.rep();
        self.observe_function_call("io::streams::input_stream", "blocking_read");
        if self.state.open_tcp_input_streams.contains_key(&handle) {
            tcp_streams::blocking_read(self, handle, len).await
        } else if let Some((stream, operation)) = self.file_input_stream(handle) {
            stream
                .read(len, operation)
                .await
                .map(|bytes| bytes.to_vec())
        } else {
            HostInputStream::blocking_read(self.table(), self_, len).await
        }
    }

    async fn skip(&mut self, self_: Resource<InputStream>, len: u64) -> Result<u64, StreamError> {
        let handle = self_.rep();
        self.observe_function_call("io::streams::input_stream", "skip");
        if self.state.open_tcp_input_streams.contains_key(&handle) {
            tcp_streams::skip(self, handle, len).await
        } else if let Some((stream, operation)) = self.file_input_stream(handle) {
            stream.skip(len, operation).await
        } else {
            HostInputStream::skip(self.table(), self_, len).await
        }
    }

    async fn blocking_skip(
        &mut self,
        self_: Resource<InputStream>,
        len: u64,
    ) -> Result<u64, StreamError> {
        let handle = self_.rep();
        self.observe_function_call("io::streams::input_stream", "blocking_skip");
        if self.state.open_tcp_input_streams.contains_key(&handle) {
            tcp_streams::blocking_skip(self, handle, len).await
        } else if let Some((stream, operation)) = self.file_input_stream(handle) {
            stream.skip(len, operation).await
        } else {
            HostInputStream::blocking_skip(self.table(), self_, len).await
        }
    }

    fn subscribe(&mut self, self_: Resource<InputStream>) -> wasmtime::Result<Resource<Pollable>> {
        self.observe_function_call("io::streams::input_stream", "subscribe");
        let parent = self_.rep();
        let pollable = HostInputStream::subscribe(self.table(), self_)?;
        self.state
            .pollable_origins
            .insert(pollable.rep(), PollableOrigin::InputStream(parent));
        Ok(pollable)
    }

    async fn drop(&mut self, rep: Resource<InputStream>) -> wasmtime::Result<()> {
        self.observe_function_call("io::streams::input_stream", "drop");
        let stream_rep = rep.rep();
        let result = HostInputStream::drop(self.table(), rep).await;
        if result.is_ok() {
            // Reps can be reused only after a successful drop.
            self.state.open_tcp_input_streams.remove(&stream_rep);
            self.state.open_filesystem_input_streams.remove(&stream_rep);
        }
        result
    }
}

impl<Ctx: WorkerCtx> HostOutputStream for DurableWorkerCtx<Ctx> {
    async fn check_write(&mut self, self_: Resource<OutputStream>) -> Result<u64, StreamError> {
        let handle = self_.rep();
        self.observe_function_call("io::streams::output_stream", "check_write");
        if self.state.open_tcp_output_streams.contains_key(&handle) {
            tcp_streams::check_write(self, handle).await
        } else if let Some(stream) = self.state.open_filesystem_output_streams.get(&handle) {
            stream.check_write()
        } else {
            HostOutputStream::check_write(self.table(), self_).await
        }
    }

    async fn write(
        &mut self,
        self_: Resource<OutputStream>,
        contents: Vec<u8>,
    ) -> Result<(), StreamError> {
        self.observe_function_call("io::streams::output_stream", "write");
        if self
            .state
            .open_tcp_output_streams
            .contains_key(&self_.rep())
        {
            return tcp_streams::write(self, self_.rep(), contents).await;
        }
        if let Some((stream, operation)) = self.file_output_stream(self_.rep()) {
            return stream.write(Bytes::from(contents), operation).await;
        }
        let invocation_id = self.current_invocation_id().map(|id| id.id());
        let output = self.table().get(&self_)?;
        let event = if output.as_any().downcast_ref::<ManagedStdOut>().is_some() {
            Some(InternalWorkerEvent::stdout(contents.clone(), invocation_id))
        } else if output.as_any().downcast_ref::<ManagedStdErr>().is_some() {
            Some(InternalWorkerEvent::stderr(contents.clone(), invocation_id))
        } else {
            None
        };
        if let Some(event) = event {
            self.emit_log_event(event).await;
            Ok(())
        } else {
            HostOutputStream::write(self.table(), self_, contents).await
        }
    }

    async fn blocking_write_and_flush(
        &mut self,
        self_: Resource<OutputStream>,
        contents: Vec<u8>,
    ) -> Result<(), StreamError> {
        if self
            .state
            .open_tcp_output_streams
            .contains_key(&self_.rep())
        {
            self.observe_function_call("io::streams::output_stream", "blocking_write_and_flush");
            return tcp_streams::blocking_write_and_flush(self, self_.rep(), contents).await;
        }
        let self2 = Resource::new_borrow(self_.rep());
        HostOutputStream::write(self, self_, contents).await?;
        self.blocking_flush(self2).await
    }

    async fn flush(&mut self, self_: Resource<OutputStream>) -> Result<(), StreamError> {
        let handle = self_.rep();
        self.observe_function_call("io::streams::output_stream", "flush");
        if self.state.open_tcp_output_streams.contains_key(&handle) {
            tcp_streams::flush(self, handle).await
        } else if let Some(stream) = self.state.open_filesystem_output_streams.get(&handle) {
            stream.flush()
        } else {
            HostOutputStream::flush(self.table(), self_).await
        }
    }

    async fn blocking_flush(&mut self, self_: Resource<OutputStream>) -> Result<(), StreamError> {
        let handle = self_.rep();
        self.observe_function_call("io::streams::output_stream", "blocking_flush");
        if self.state.open_tcp_output_streams.contains_key(&handle) {
            tcp_streams::blocking_flush(self, handle).await
        } else if let Some(stream) = self.state.open_filesystem_output_streams.get(&handle) {
            stream.flush()
        } else {
            HostOutputStream::blocking_flush(self.table(), self_).await
        }
    }

    fn subscribe(&mut self, self_: Resource<OutputStream>) -> wasmtime::Result<Resource<Pollable>> {
        self.observe_function_call("io::streams::output_stream", "subscribe");
        let parent = self_.rep();
        let pollable = HostOutputStream::subscribe(self.table(), self_)?;
        self.state
            .pollable_origins
            .insert(pollable.rep(), PollableOrigin::OutputStream(parent));
        Ok(pollable)
    }

    async fn write_zeroes(
        &mut self,
        self_: Resource<OutputStream>,
        len: u64,
    ) -> Result<(), StreamError> {
        self.observe_function_call("io::streams::output_stream", "write_zeroes");
        let handle = self_.rep();
        if self.state.open_tcp_output_streams.contains_key(&handle) {
            tcp_streams::write_zeroes(self, handle, len).await
        } else if let Some((stream, operation)) = self.file_output_stream(handle) {
            let len = usize::try_from(len).map_err(|_| {
                StreamError::trap("write-zeroes length exceeds the host's address space")
            })?;
            stream.write(Bytes::from(vec![0; len]), operation).await
        } else {
            HostOutputStream::write_zeroes(self.table(), self_, len).await
        }
    }

    async fn blocking_write_zeroes_and_flush(
        &mut self,
        self_: Resource<OutputStream>,
        len: u64,
    ) -> Result<(), StreamError> {
        if self
            .state
            .open_tcp_output_streams
            .contains_key(&self_.rep())
        {
            self.observe_function_call(
                "io::streams::output_stream",
                "blocking_write_zeroes_and_flush",
            );
            return tcp_streams::blocking_write_zeroes_and_flush(self, self_.rep(), len).await;
        }
        let self2 = Resource::new_borrow(self_.rep());
        self.write_zeroes(self_, len).await?;
        self.blocking_flush(self2).await
    }

    async fn splice(
        &mut self,
        self_: Resource<OutputStream>,
        src: Resource<InputStream>,
        len: u64,
    ) -> Result<u64, StreamError> {
        self.observe_function_call("io::streams::output_stream", "splice");
        if self.splices_through_durable_host(self_.rep(), src.rep()) {
            tcp_streams::splice(self, self_.rep(), src.rep(), len, false).await
        } else {
            HostOutputStream::splice(self.table(), self_, src, len).await
        }
    }

    async fn blocking_splice(
        &mut self,
        self_: Resource<OutputStream>,
        src: Resource<InputStream>,
        len: u64,
    ) -> Result<u64, StreamError> {
        self.observe_function_call("io::streams::output_stream", "blocking_splice");
        if self.splices_through_durable_host(self_.rep(), src.rep()) {
            tcp_streams::splice(self, self_.rep(), src.rep(), len, true).await
        } else {
            HostOutputStream::blocking_splice(self.table(), self_, src, len).await
        }
    }

    async fn drop(&mut self, rep: Resource<OutputStream>) -> wasmtime::Result<()> {
        self.observe_function_call("io::streams::output_stream", "drop");
        let handle = rep.rep();
        let result = HostOutputStream::drop(self.table(), rep).await;
        if result.is_ok() {
            self.state.open_tcp_output_streams.remove(&handle);
            self.state.open_filesystem_output_streams.remove(&handle);
        }
        result
    }
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    /// The file input stream of the resource `rep`, with what its next operation runs with.
    fn file_input_stream(
        &mut self,
        rep: u32,
    ) -> Option<(&mut FileInputStream, FileStreamOperation)> {
        if !self.state.open_filesystem_input_streams.contains_key(&rep) {
            return None;
        }
        let operation = self.file_stream_operation();
        self.state
            .open_filesystem_input_streams
            .get_mut(&rep)
            .map(|stream| (stream, operation))
    }

    /// The file output stream of the resource `rep`, with what its next operation runs with.
    fn file_output_stream(
        &mut self,
        rep: u32,
    ) -> Option<(&mut FileOutputStream, FileStreamOperation)> {
        if !self.state.open_filesystem_output_streams.contains_key(&rep) {
            return None;
        }
        let operation = self.file_stream_operation();
        self.state
            .open_filesystem_output_streams
            .get_mut(&rep)
            .map(|stream| (stream, operation))
    }

    /// Whether a splice from `src` to `dest` runs as the durable host calls of its parts: when a
    /// side is a TCP stream or a file stream, whose operations the durable host runs.
    fn splices_through_durable_host(&self, dest: u32, src: u32) -> bool {
        self.state.open_tcp_output_streams.contains_key(&dest)
            || self.state.open_tcp_input_streams.contains_key(&src)
            || self
                .state
                .open_filesystem_output_streams
                .contains_key(&dest)
            || self.state.open_filesystem_input_streams.contains_key(&src)
    }
}

impl<Ctx: WorkerCtx> Host for DurableWorkerCtx<Ctx> {
    fn convert_stream_error(
        &mut self,
        err: StreamError,
    ) -> wasmtime::Result<wasmtime_wasi::p2::bindings::io::streams::StreamError> {
        Host::convert_stream_error(self.table(), err)
    }
}

#[cfg(test)]
mod tcp_input_tests {
    use super::{NativeIoWait, interruptible_tcp_input};
    use golem_common::model::InterruptKind;
    use golem_common::model::Timestamp;
    use std::future::{pending, poll_fn, ready};
    use std::task::Poll;
    use test_r::{test, timeout};
    use wasmtime_wasi::StreamError;

    fn assert_interrupt<T: std::fmt::Debug>(
        result: Result<T, StreamError>,
        expected: InterruptKind,
    ) {
        match result {
            Err(StreamError::Trap(error)) => {
                assert_eq!(error.downcast_ref::<InterruptKind>(), Some(&expected))
            }
            other => panic!("expected typed interrupt trap, got {other:?}"),
        }
    }

    #[test]
    #[timeout("10s")]
    async fn prepublished_signal_interrupts_tcp_input() {
        let kind = InterruptKind::Suspend(Timestamp::now_utc());
        assert_interrupt(
            interruptible_tcp_input(
                pending::<Result<u64, StreamError>>(),
                NativeIoWait::with_signal(ready(kind)),
            )
            .await,
            kind,
        );
    }

    #[test]
    #[timeout("10s")]
    async fn signal_interrupts_pending_tcp_input() {
        let kind = InterruptKind::Suspend(Timestamp::now_utc());
        let (pending_tx, pending_rx) = tokio::sync::oneshot::channel();
        let (signal_tx, signal_rx) = tokio::sync::oneshot::channel();
        let mut pending_tx = Some(pending_tx);
        let native = poll_fn(|_| {
            if let Some(tx) = pending_tx.take() {
                let _ = tx.send(());
            }
            Poll::<Result<u64, StreamError>>::Pending
        });
        let input = interruptible_tcp_input(
            native,
            NativeIoWait::with_signal(async { signal_rx.await.unwrap() }),
        );
        let trigger = async {
            pending_rx.await.unwrap();
            signal_tx.send(kind).unwrap();
        };
        let (result, ()) = tokio::join!(input, trigger);
        assert_interrupt(result, kind);
    }

    #[test]
    #[timeout("10s")]
    async fn tcp_input_completion_before_signal_keeps_result() {
        let (signal_tx, signal_rx) = tokio::sync::oneshot::channel();
        let result = interruptible_tcp_input(
            ready(Ok::<_, StreamError>(vec![b'x'])),
            NativeIoWait::with_signal(async { signal_rx.await.unwrap() }),
        )
        .await;
        assert_eq!(result.unwrap(), vec![b'x']);
        assert!(
            signal_tx
                .send(InterruptKind::Suspend(Timestamp::now_utc()))
                .is_err()
        );
    }
}

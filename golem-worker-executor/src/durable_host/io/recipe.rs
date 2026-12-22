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

//! Recipes of the P2 I/O resources: input and output streams, pollables and errors.
//!
//! A stream is stdio, a file stream or a TCP stream. Stdio holds no state. A file stream is
//! recreated as replay leaves it: on its file, at its offset, with its effects at the next
//! ordering points of its permission check. A TCP stream is the stand-in that a replayed
//! `finish-connect` pushes, as a child of its socket: replay connects nothing. A replayed
//! failure of a stream operation counts as the stand-in's first failure, so the stand-in has
//! failed when an operation of the stream failed before the image, live or in replay, and its
//! next operation then reports a closed stream.
//!
//! A pollable is recreated by the `subscribe` that made it, on the recreated resource it
//! subscribes to; a timer by the same deadline in the guest's monotonic clock. An error is
//! recreated from the form a replayed stream operation rebuilds it from.

use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::clocks::monotonic_clock::subscribe_timer;
use crate::durable_host::io::error::debug_string_without_backtrace;
use crate::durable_host::io::{ManagedStdErr, ManagedStdIn, ManagedStdOut};
use crate::durable_host::runtime_image::codec::Decline;
use crate::durable_host::runtime_image::recipes::{
    Recipe, Recorded, declined, decode, delete, parent,
};
use crate::durable_host::runtime_image::resources::PushResource;
use crate::durable_host::sockets::tcp::{LostTcpInputStream, LostTcpOutputStream, OpenTcpStream};
use crate::wasi_filesystem::p2::types::{
    FileInputStreamRecord, FileOutputStreamRecord, record_file_input_stream,
    record_file_output_stream, recreate_file_input_stream, recreate_file_output_stream,
};
use crate::wasi_oplog::filesystem::{record_fs_code, replay_fs_code};
use crate::wasi_oplog::sockets::{record_stream_failure, replay_stream_failure};
use crate::workerctx::WorkerCtx;
use desert_rust::BinaryCodec;
use futures::future::BoxFuture;
use golem_common::model::oplog::types::{SerializableFsErrorCode, SerializableTcpStreamFailure};
use wasmtime::component::{Resource, ResourceType};
use wasmtime_wasi::p2::bindings::cli::{stderr, stdin, stdout};
use wasmtime_wasi::p2::bindings::filesystem::types::ErrorCode as FsErrorCode;
use wasmtime_wasi::p2::bindings::io::error::Error;
use wasmtime_wasi::p2::bindings::io::poll::{HostPollable, Pollable};
use wasmtime_wasi::p2::bindings::io::streams::{
    HostInputStream, HostOutputStream, InputStream, OutputStream,
};
use wasmtime_wasi::p2::bindings::sockets::ip_name_lookup::{
    HostResolveAddressStream, ResolveAddressStream,
};
use wasmtime_wasi::p2::bindings::sockets::network::ErrorCode as SocketErrorCode;
use wasmtime_wasi::p2::bindings::sockets::tcp::{HostTcpSocket, TcpSocket};
use wasmtime_wasi::p2::bindings::sockets::udp::{
    HostIncomingDatagramStream, HostOutgoingDatagramStream, HostUdpSocket, IncomingDatagramStream,
    OutgoingDatagramStream, UdpSocket,
};

/// What a P2 pollable subscribes to: the rep of a resource, or a deadline of the guest's
/// monotonic clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
pub(crate) enum PollableOrigin {
    InputStream(u32),
    OutputStream(u32),
    TcpSocket(u32),
    UdpSocket(u32),
    IncomingDatagramStream(u32),
    OutgoingDatagramStream(u32),
    ResolveAddressStream(u32),
    Timer(u64),
}

/// The record of a pollable: what it subscribes to. The resource it subscribes to is the one the
/// record depends on.
#[derive(BinaryCodec)]
enum PollableRecord {
    InputStream,
    OutputStream,
    TcpSocket,
    UdpSocket,
    IncomingDatagramStream,
    OutgoingDatagramStream,
    ResolveAddressStream,
    Timer(u64),
}

impl PollableOrigin {
    fn record(self) -> (PollableRecord, Vec<u32>) {
        match self {
            Self::InputStream(parent) => (PollableRecord::InputStream, vec![parent]),
            Self::OutputStream(parent) => (PollableRecord::OutputStream, vec![parent]),
            Self::TcpSocket(parent) => (PollableRecord::TcpSocket, vec![parent]),
            Self::UdpSocket(parent) => (PollableRecord::UdpSocket, vec![parent]),
            Self::IncomingDatagramStream(parent) => {
                (PollableRecord::IncomingDatagramStream, vec![parent])
            }
            Self::OutgoingDatagramStream(parent) => {
                (PollableRecord::OutgoingDatagramStream, vec![parent])
            }
            Self::ResolveAddressStream(parent) => {
                (PollableRecord::ResolveAddressStream, vec![parent])
            }
            Self::Timer(when) => (PollableRecord::Timer(when), Vec::new()),
        }
    }
}

#[derive(BinaryCodec)]
enum InputStreamRecord {
    Stdin,
    File(FileInputStreamRecord),
    /// A stream of the TCP socket that the record depends on, and whether one of its operations
    /// failed.
    Tcp {
        failed: bool,
    },
}

#[derive(BinaryCodec)]
enum OutputStreamRecord {
    Stdout,
    Stderr,
    File(FileOutputStreamRecord),
    /// A stream of the TCP socket that the record depends on, and whether one of its operations
    /// failed.
    Tcp {
        failed: bool,
    },
}

#[derive(BinaryCodec)]
enum ErrorRecord {
    /// The error of a file stream operation, which replay runs again.
    Filesystem(SerializableFsErrorCode),
    /// The error of a TCP stream operation, which replay rebuilds from the recorded failure.
    Stream(SerializableTcpStreamFailure),
}

pub(crate) fn add<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
    recipes.push(Box::new(InputStreamRecipe));
    recipes.push(Box::new(OutputStreamRecipe));
    recipes.push(Box::new(PollableRecipe));
    recipes.push(Box::new(ErrorRecipe));
}

struct InputStreamRecipe;

impl<Ctx: WorkerCtx> Recipe<Ctx> for InputStreamRecipe {
    fn name(&self) -> &'static str {
        "wasi:io@0.2/input-stream"
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::host::<InputStream>()
    }

    fn dependencies(&self, payload: &[u8]) -> Result<Vec<ResourceType>, String> {
        Ok(match decode::<InputStreamRecord>(payload)? {
            InputStreamRecord::Tcp { .. } => vec![ResourceType::host::<TcpSocket>()],
            _ => Vec::new(),
        })
    }

    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            if let Some(stream) = ctx.state.open_tcp_input_streams.get(&rep).copied() {
                return Recorded::depending_on(
                    &InputStreamRecord::Tcp {
                        failed: stream.failed,
                    },
                    vec![stream.socket],
                );
            }
            if ctx.state.open_filesystem_input_streams.contains_key(&rep) {
                let record = record_file_input_stream(ctx, rep).await?;
                return Recorded::new(&InputStreamRecord::File(record));
            }
            let stream = ctx
                .table()
                .get(&Resource::<InputStream>::new_borrow(rep))
                .map_err(declined)?;
            if stream.as_any().is::<ManagedStdIn>() {
                Recorded::new(&InputStreamRecord::Stdin)
            } else {
                Err(Decline(
                    "the input stream is of no kind a recipe recreates".to_string(),
                ))
            }
        })
    }

    fn recreate<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        payload: &'a [u8],
        depends: &'a [u32],
    ) -> BoxFuture<'a, Result<u32, String>> {
        Box::pin(async move {
            match decode::<InputStreamRecord>(payload)? {
                InputStreamRecord::Stdin => stdin::Host::get_stdin(ctx)
                    .map(|stream| stream.rep())
                    .map_err(|error| error.to_string()),
                InputStreamRecord::File(record) => recreate_file_input_stream(ctx, record).await,
                InputStreamRecord::Tcp { failed } => {
                    let socket = parent(depends)?;
                    let stream: InputStream = Box::new(LostTcpInputStream { failed });
                    let stream = ctx
                        .table()
                        .push_child_resource(stream, &Resource::<TcpSocket>::new_borrow(socket))
                        .map_err(|error| error.to_string())?;
                    ctx.state
                        .open_tcp_input_streams
                        .insert(stream.rep(), OpenTcpStream { socket, failed });
                    Ok(stream.rep())
                }
            }
        })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        delete::<Ctx, InputStream>(ctx, rep)?;
        ctx.state.open_tcp_input_streams.remove(&rep);
        ctx.state.open_filesystem_input_streams.remove(&rep);
        Ok(())
    }
}

struct OutputStreamRecipe;

impl<Ctx: WorkerCtx> Recipe<Ctx> for OutputStreamRecipe {
    fn name(&self) -> &'static str {
        "wasi:io@0.2/output-stream"
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::host::<OutputStream>()
    }

    fn dependencies(&self, payload: &[u8]) -> Result<Vec<ResourceType>, String> {
        Ok(match decode::<OutputStreamRecord>(payload)? {
            OutputStreamRecord::Tcp { .. } => vec![ResourceType::host::<TcpSocket>()],
            _ => Vec::new(),
        })
    }

    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            if let Some(stream) = ctx.state.open_tcp_output_streams.get(&rep).copied() {
                return Recorded::depending_on(
                    &OutputStreamRecord::Tcp {
                        failed: stream.failed,
                    },
                    vec![stream.socket],
                );
            }
            if ctx.state.open_filesystem_output_streams.contains_key(&rep) {
                let record = record_file_output_stream(ctx, rep).await?;
                return Recorded::new(&OutputStreamRecord::File(record));
            }
            let stream = ctx
                .table()
                .get(&Resource::<OutputStream>::new_borrow(rep))
                .map_err(declined)?;
            if stream.as_any().is::<ManagedStdOut>() {
                Recorded::new(&OutputStreamRecord::Stdout)
            } else if stream.as_any().is::<ManagedStdErr>() {
                Recorded::new(&OutputStreamRecord::Stderr)
            } else {
                Err(Decline(
                    "the output stream is of no kind a recipe recreates".to_string(),
                ))
            }
        })
    }

    fn recreate<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        payload: &'a [u8],
        depends: &'a [u32],
    ) -> BoxFuture<'a, Result<u32, String>> {
        Box::pin(async move {
            match decode::<OutputStreamRecord>(payload)? {
                OutputStreamRecord::Stdout => stdout::Host::get_stdout(ctx)
                    .map(|stream| stream.rep())
                    .map_err(|error| error.to_string()),
                OutputStreamRecord::Stderr => stderr::Host::get_stderr(ctx)
                    .map(|stream| stream.rep())
                    .map_err(|error| error.to_string()),
                OutputStreamRecord::File(record) => recreate_file_output_stream(ctx, record).await,
                OutputStreamRecord::Tcp { failed } => {
                    let socket = parent(depends)?;
                    let stream: OutputStream = Box::new(LostTcpOutputStream { failed });
                    let stream = ctx
                        .table()
                        .push_child_resource(stream, &Resource::<TcpSocket>::new_borrow(socket))
                        .map_err(|error| error.to_string())?;
                    ctx.state
                        .open_tcp_output_streams
                        .insert(stream.rep(), OpenTcpStream { socket, failed });
                    Ok(stream.rep())
                }
            }
        })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        delete::<Ctx, OutputStream>(ctx, rep)?;
        ctx.state.open_tcp_output_streams.remove(&rep);
        ctx.state.open_filesystem_output_streams.remove(&rep);
        Ok(())
    }
}

struct PollableRecipe;

impl<Ctx: WorkerCtx> Recipe<Ctx> for PollableRecipe {
    fn name(&self) -> &'static str {
        "wasi:io@0.2/pollable"
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::host::<Pollable>()
    }

    fn dependencies(&self, payload: &[u8]) -> Result<Vec<ResourceType>, String> {
        Ok(match decode::<PollableRecord>(payload)? {
            PollableRecord::InputStream => vec![ResourceType::host::<InputStream>()],
            PollableRecord::OutputStream => vec![ResourceType::host::<OutputStream>()],
            PollableRecord::TcpSocket => vec![ResourceType::host::<TcpSocket>()],
            PollableRecord::UdpSocket => vec![ResourceType::host::<UdpSocket>()],
            PollableRecord::IncomingDatagramStream => {
                vec![ResourceType::host::<IncomingDatagramStream>()]
            }
            PollableRecord::OutgoingDatagramStream => {
                vec![ResourceType::host::<OutgoingDatagramStream>()]
            }
            PollableRecord::ResolveAddressStream => {
                vec![ResourceType::host::<ResolveAddressStream>()]
            }
            PollableRecord::Timer(_) => Vec::new(),
        })
    }

    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            let origin = ctx
                .state
                .pollable_origins
                .get(&rep)
                .copied()
                .ok_or_else(|| {
                    Decline("the pollable subscribes to nothing a recipe recreates".to_string())
                })?;
            let (record, depends) = origin.record();
            Recorded::depending_on(&record, depends)
        })
    }

    fn recreate<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        payload: &'a [u8],
        depends: &'a [u32],
    ) -> BoxFuture<'a, Result<u32, String>> {
        Box::pin(async move {
            let pollable = match decode::<PollableRecord>(payload)? {
                PollableRecord::InputStream => {
                    HostInputStream::subscribe(ctx, Resource::new_borrow(parent(depends)?))
                }
                PollableRecord::OutputStream => {
                    HostOutputStream::subscribe(ctx, Resource::new_borrow(parent(depends)?))
                }
                PollableRecord::TcpSocket => {
                    HostTcpSocket::subscribe(ctx, Resource::new_borrow(parent(depends)?))
                }
                PollableRecord::UdpSocket => {
                    HostUdpSocket::subscribe(ctx, Resource::new_borrow(parent(depends)?))
                }
                PollableRecord::IncomingDatagramStream => HostIncomingDatagramStream::subscribe(
                    ctx,
                    Resource::new_borrow(parent(depends)?),
                ),
                PollableRecord::OutgoingDatagramStream => HostOutgoingDatagramStream::subscribe(
                    ctx,
                    Resource::new_borrow(parent(depends)?),
                ),
                PollableRecord::ResolveAddressStream => {
                    HostResolveAddressStream::subscribe(ctx, Resource::new_borrow(parent(depends)?))
                }
                PollableRecord::Timer(when) => subscribe_timer(ctx, when),
            };
            pollable
                .map(|pollable| pollable.rep())
                .map_err(|error| error.to_string())
        })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        HostPollable::drop(ctx, Resource::new_own(rep)).map_err(|error| error.to_string())
    }
}

struct ErrorRecipe;

/// What a guest can read of an error: its debug string, and the codes that
/// `filesystem-error-code` and `network-error-code` give for it.
fn error_view(error: &wasmtime::Error) -> (String, Option<FsErrorCode>, Option<SocketErrorCode>) {
    (
        debug_string_without_backtrace(error),
        error.downcast_ref::<FsErrorCode>().copied().or_else(|| {
            error
                .downcast_ref::<std::io::Error>()
                .map(FsErrorCode::from)
        }),
        error
            .downcast_ref::<std::io::Error>()
            .map(SocketErrorCode::from),
    )
}

fn rebuilt_error(record: ErrorRecord) -> wasmtime::Error {
    match record {
        ErrorRecord::Filesystem(code) => wasmtime::Error::from(replay_fs_code(code)),
        ErrorRecord::Stream(failure) => replay_stream_failure(failure),
    }
}

impl<Ctx: WorkerCtx> Recipe<Ctx> for ErrorRecipe {
    fn name(&self) -> &'static str {
        "wasi:io@0.2/error"
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::host::<Error>()
    }

    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            let error = ctx
                .table()
                .get(&Resource::<Error>::new_borrow(rep))
                .map_err(declined)?;
            let record = || match error.downcast_ref::<FsErrorCode>() {
                Some(code) => ErrorRecord::Filesystem(record_fs_code(*code)),
                None => ErrorRecord::Stream(record_stream_failure(error)),
            };
            // An error that the recorded form does not give back, such as one with a cause,
            // cannot be recreated as the guest sees it.
            if error_view(&rebuilt_error(record())) != error_view(error) {
                return Err(Decline(
                    "the error is not one that a stream operation fails with".to_string(),
                ));
            }
            Recorded::new(&record())
        })
    }

    fn recreate<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        payload: &'a [u8],
        _depends: &'a [u32],
    ) -> BoxFuture<'a, Result<u32, String>> {
        Box::pin(async move {
            let error = rebuilt_error(decode::<ErrorRecord>(payload)?);
            ctx.table()
                .push_resource(error)
                .map(|error| error.rep())
                .map_err(|error| error.to_string())
        })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        delete::<Ctx, Error>(ctx, rep).map(drop)
    }
}

crate::durable_host::runtime_image::resources::host_resources! {
    InputStream,
    OutputStream,
    Pollable,
    Error,
}

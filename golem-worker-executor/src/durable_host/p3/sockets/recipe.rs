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

//! Recipes of the P3 TCP and UDP sockets. As for P2, a socket is recreated as replay rebuilds it
//! from its socket entry: a new native socket that holds no endpoint, the options the guest set,
//! and the entry's recorded addresses, phase and taken streams. A connected TCP socket comes back
//! `Lost`; a UDP endpoint is bound again by its first live operation.

use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::runtime_image::codec::Decline;
use crate::durable_host::runtime_image::recipes::{Recipe, Recorded, decode, delete};
use crate::durable_host::sockets::recipe::{SocketRecord, Transport, entry_record};
use crate::workerctx::WorkerCtx;
use futures::future::BoxFuture;
use wasmtime::component::{Resource, ResourceType};
use wasmtime_wasi::p3::bindings::sockets::types::{HostTcpSocket, HostUdpSocket};
use wasmtime_wasi::p3::sockets::SocketError;
use wasmtime_wasi::sockets::{TcpSocket, UdpSocket, WasiSocketsView as _};

pub(crate) fn add<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
    recipes.push(Box::new(TcpSocketRecipe));
    recipes.push(Box::new(UdpSocketRecipe));
}

struct TcpSocketRecipe;

impl<Ctx: WorkerCtx> Recipe<Ctx> for TcpSocketRecipe {
    fn name(&self) -> &'static str {
        "wasi:sockets@0.3/tcp-socket"
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::host::<TcpSocket>()
    }

    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move { Recorded::new(&entry_record::<Ctx, TcpSocket>(ctx, rep)?) })
    }

    fn recreate<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        payload: &'a [u8],
        _depends: &'a [u32],
    ) -> BoxFuture<'a, Result<u32, String>> {
        Box::pin(async move {
            let record = decode::<SocketRecord>(payload)?;
            let socket = {
                let mut wasi = ctx.as_wasi_view();
                let mut view = wasi.sockets();
                let socket = HostTcpSocket::create(&mut view, record.family())
                    .map_err(|error| format!("{error:?}"))?;
                let requested = record.requested();
                let rep = socket.rep();
                let borrow = || Resource::<TcpSocket>::new_borrow(rep);
                let set = (|| {
                    if let Some(value) = requested.keep_alive_enabled {
                        HostTcpSocket::set_keep_alive_enabled(&mut view, borrow(), value)?;
                    }
                    if let Some(value) = requested.keep_alive_idle_time {
                        HostTcpSocket::set_keep_alive_idle_time(&mut view, borrow(), value)?;
                    }
                    if let Some(value) = requested.keep_alive_interval {
                        HostTcpSocket::set_keep_alive_interval(&mut view, borrow(), value)?;
                    }
                    if let Some(value) = requested.keep_alive_count {
                        HostTcpSocket::set_keep_alive_count(&mut view, borrow(), value)?;
                    }
                    if let Some(value) = requested.hop_limit {
                        HostTcpSocket::set_hop_limit(&mut view, borrow(), value)?;
                    }
                    if let Some(value) = requested.receive_buffer_size {
                        HostTcpSocket::set_receive_buffer_size(&mut view, borrow(), value)?;
                    }
                    if let Some(value) = requested.send_buffer_size {
                        HostTcpSocket::set_send_buffer_size(&mut view, borrow(), value)?;
                    }
                    Ok::<_, SocketError>(())
                })();
                if let Err(error) = set {
                    let _ = view.table.delete(socket);
                    return Err(format!("an option of the socket does not set: {error:?}"));
                }
                socket
            };
            ctx.state
                .socket_entries
                .insert(socket.rep(), record.replayed(Transport::Tcp));
            Ok(socket.rep())
        })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        delete::<Ctx, TcpSocket>(ctx, rep)?;
        ctx.state.socket_entries.remove(&rep);
        Ok(())
    }
}

struct UdpSocketRecipe;

impl<Ctx: WorkerCtx> Recipe<Ctx> for UdpSocketRecipe {
    fn name(&self) -> &'static str {
        "wasi:sockets@0.3/udp-socket"
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::host::<UdpSocket>()
    }

    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move { Recorded::new(&entry_record::<Ctx, UdpSocket>(ctx, rep)?) })
    }

    fn recreate<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        payload: &'a [u8],
        _depends: &'a [u32],
    ) -> BoxFuture<'a, Result<u32, String>> {
        Box::pin(async move {
            let record = decode::<SocketRecord>(payload)?;
            let socket = {
                let mut wasi = ctx.as_wasi_view();
                let mut view = wasi.sockets();
                let socket = HostUdpSocket::create(&mut view, record.family())
                    .await
                    .map_err(|error| format!("{error:?}"))?;
                let requested = record.requested();
                let rep = socket.rep();
                let borrow = || Resource::<UdpSocket>::new_borrow(rep);
                let set = (|| {
                    if let Some(value) = requested.hop_limit {
                        HostUdpSocket::set_unicast_hop_limit(&mut view, borrow(), value)?;
                    }
                    if let Some(value) = requested.receive_buffer_size {
                        HostUdpSocket::set_receive_buffer_size(&mut view, borrow(), value)?;
                    }
                    if let Some(value) = requested.send_buffer_size {
                        HostUdpSocket::set_send_buffer_size(&mut view, borrow(), value)?;
                    }
                    Ok::<_, SocketError>(())
                })();
                if let Err(error) = set {
                    let _ = view.table.delete(socket);
                    return Err(format!("an option of the socket does not set: {error:?}"));
                }
                socket
            };
            ctx.state
                .socket_entries
                .insert(socket.rep(), record.replayed(Transport::Udp));
            Ok(socket.rep())
        })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        delete::<Ctx, UdpSocket>(ctx, rep)?;
        ctx.state.socket_entries.remove(&rep);
        Ok(())
    }
}

crate::durable_host::runtime_image::resources::host_resources! {
    TcpSocket,
    UdpSocket,
}

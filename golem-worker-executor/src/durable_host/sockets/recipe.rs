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

//! Recipes of the P2 network resources: the network, TCP and UDP sockets, UDP datagram streams
//! and address lookups.
//!
//! A socket is recreated as replay rebuilds it from its [`SocketEntry`]: a new native socket of
//! its family that holds no endpoint, with the options the guest set, and the entry's recorded
//! addresses and phase. Replay binds and connects nothing natively, so a connected TCP socket
//! comes back `Lost`, and the native endpoint of a UDP socket is bound again at its first live
//! operation. A datagram stream comes back without a native stream, as a replayed `stream`
//! returns it. An address lookup holds the addresses that the guest has not read yet.

use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::runtime_image::codec::Decline;
use crate::durable_host::runtime_image::recipes::{
    Recipe, Recorded, Stateless, declined, decode, delete, parent,
};
use crate::durable_host::runtime_image::resources::PushResource;
use crate::durable_host::sockets::udp::{
    DurableIncomingDatagramStream, DurableOutgoingDatagramStream,
};
use crate::durable_host::sockets::{RequestedSocketOptions, SocketEntry, SocketPhase};
use crate::wasi_oplog::sockets as wire;
use crate::workerctx::WorkerCtx;
use desert_rust::BinaryCodec;
use futures::future::BoxFuture;
use golem_common::model::oplog::types::{
    SerializableIpAddresses, SerializableP3IpSocketAddress, SerializableP3SocketErrorCode,
};
use std::sync::OnceLock;
use wasmtime::component::{Resource, ResourceType};
use wasmtime_wasi::p2::bindings::sockets::instance_network;
use wasmtime_wasi::p2::bindings::sockets::ip_name_lookup::{
    HostResolveAddressStream, ResolveAddressStream,
};
use wasmtime_wasi::p2::bindings::sockets::network::{IpAddressFamily, Network};
use wasmtime_wasi::p2::bindings::sockets::tcp::{HostTcpSocket, TcpSocket};
use wasmtime_wasi::p2::bindings::sockets::udp::{
    HostUdpSocket, IncomingDatagramStream, OutgoingDatagramStream, UdpSocket,
};
use wasmtime_wasi::p2::bindings::sockets::{tcp_create_socket, udp_create_socket};
use wasmtime_wasi::p3::bindings::sockets::types::IpAddressFamily as P3IpAddressFamily;
use wasmtime_wasi::sockets::WasiSocketsView as _;

#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
enum PhaseRecord {
    Created,
    Bound,
    Connecting,
    Connected,
    Lost,
    Closed(SerializableP3SocketErrorCode),
}

/// What a socket entry holds that replay rebuilds. The native state of the socket is not part
/// of it: replay does not rebuild it.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub(crate) struct SocketRecord {
    ipv6: bool,
    phase: PhaseRecord,
    local_address: Option<SerializableP3IpSocketAddress>,
    remote_address: Option<SerializableP3IpSocketAddress>,
    bind_request: Option<SerializableP3IpSocketAddress>,
    send_taken: bool,
    receive_taken: bool,
    bind_pending: bool,
    requested: RequestedSocketOptions,
}

/// The transport of a socket, which decides what replay leaves of a connection.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transport {
    Tcp,
    Udp,
}

impl SocketRecord {
    pub(crate) fn of(entry: &SocketEntry) -> Self {
        Self {
            ipv6: entry.family == P3IpAddressFamily::Ipv6,
            phase: match &entry.phase {
                SocketPhase::Created => PhaseRecord::Created,
                SocketPhase::Bound => PhaseRecord::Bound,
                SocketPhase::Connecting => PhaseRecord::Connecting,
                SocketPhase::Connected => PhaseRecord::Connected,
                SocketPhase::Lost => PhaseRecord::Lost,
                SocketPhase::Closed(code) => PhaseRecord::Closed(code.clone()),
            },
            local_address: entry.local_address.clone(),
            remote_address: entry.remote_address.clone(),
            bind_request: entry.bind_request.clone(),
            send_taken: entry.send_taken,
            receive_taken: entry.receive_taken,
            bind_pending: entry.bind_pending,
            requested: entry.requested.clone(),
        }
    }

    pub(crate) fn family(&self) -> P3IpAddressFamily {
        if self.ipv6 {
            P3IpAddressFamily::Ipv6
        } else {
            P3IpAddressFamily::Ipv4
        }
    }

    pub(crate) fn p2_family(&self) -> IpAddressFamily {
        if self.ipv6 {
            IpAddressFamily::Ipv6
        } else {
            IpAddressFamily::Ipv4
        }
    }

    pub(crate) fn requested(&self) -> &RequestedSocketOptions {
        &self.requested
    }

    /// The entry that replay of the socket's recorded calls leaves on a new native socket. A TCP
    /// connection is lost; a UDP endpoint is bound again by the first live operation.
    pub(crate) fn replayed(&self, transport: Transport) -> SocketEntry {
        let mut entry = SocketEntry::new(self.family());
        entry.phase = match &self.phase {
            PhaseRecord::Created => SocketPhase::Created,
            PhaseRecord::Bound => SocketPhase::Bound,
            PhaseRecord::Connecting => SocketPhase::Connecting,
            PhaseRecord::Connected if transport == Transport::Tcp => SocketPhase::Lost,
            PhaseRecord::Connected => SocketPhase::Connected,
            PhaseRecord::Lost => SocketPhase::Lost,
            PhaseRecord::Closed(code) => SocketPhase::Closed(code.clone()),
        };
        entry.local_address = self.local_address.clone();
        entry.remote_address = self.remote_address.clone();
        entry.bind_request = self.bind_request.clone();
        entry.send_taken = self.send_taken;
        entry.receive_taken = self.receive_taken;
        entry.bind_pending = self.bind_pending;
        entry.requested = self.requested.clone();
        // A setter clears its cached value, and the next getter reads the native one.
        let options = &mut entry.options;
        fn set<T>(value: bool) -> Option<OnceLock<T>> {
            value.then(OnceLock::new)
        }
        options.keep_alive_enabled = set(self.requested.keep_alive_enabled.is_some());
        options.keep_alive_idle_time = set(self.requested.keep_alive_idle_time.is_some());
        options.keep_alive_interval = set(self.requested.keep_alive_interval.is_some());
        options.keep_alive_count = set(self.requested.keep_alive_count.is_some());
        options.hop_limit = set(self.requested.hop_limit.is_some());
        options.receive_buffer_size = set(self.requested.receive_buffer_size.is_some());
        options.send_buffer_size = set(self.requested.send_buffer_size.is_some());
        entry
    }
}

/// The record of the socket entry of the socket of table type `T` at `rep`.
pub(crate) fn entry_record<Ctx: WorkerCtx, T: 'static>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    rep: u32,
) -> Result<SocketRecord, Decline> {
    ctx.table()
        .get(&Resource::<T>::new_borrow(rep))
        .map_err(declined)?;
    ctx.state
        .socket_entries
        .get(&rep)
        .map(SocketRecord::of)
        .ok_or_else(|| Decline("the socket has no socket entry".to_string()))
}

pub(crate) fn add<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
    recipes.push(Box::new(Stateless::<Ctx, Network> {
        name: "wasi:sockets@0.2/network",
        make: |ctx: &mut DurableWorkerCtx<Ctx>| instance_network::Host::instance_network(ctx),
    }));
    recipes.push(Box::new(TcpSocketRecipe));
    recipes.push(Box::new(UdpSocketRecipe));
    recipes.push(Box::new(IncomingDatagramStreamRecipe));
    recipes.push(Box::new(OutgoingDatagramStreamRecipe));
    recipes.push(Box::new(ResolveAddressStreamRecipe));
}

struct TcpSocketRecipe;

impl<Ctx: WorkerCtx> Recipe<Ctx> for TcpSocketRecipe {
    fn name(&self) -> &'static str {
        "wasi:sockets@0.2/tcp-socket"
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
                let socket =
                    tcp_create_socket::Host::create_tcp_socket(&mut view, record.p2_family())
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
                    Ok::<_, wasmtime_wasi::p2::SocketError>(())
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
        "wasi:sockets@0.2/udp-socket"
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
                let socket =
                    udp_create_socket::Host::create_udp_socket(&mut view, record.p2_family())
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
                    Ok::<_, wasmtime_wasi::p2::SocketError>(())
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

/// The record of a datagram stream of the UDP socket that the record depends on.
#[derive(BinaryCodec)]
struct DatagramStreamRecord {
    /// The datagrams that the last `check-send` permitted; `None` for an incoming stream.
    permit: Option<u64>,
}

struct IncomingDatagramStreamRecipe;

impl<Ctx: WorkerCtx> Recipe<Ctx> for IncomingDatagramStreamRecipe {
    fn name(&self) -> &'static str {
        "wasi:sockets@0.2/incoming-datagram-stream"
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::host::<IncomingDatagramStream>()
    }

    fn dependencies(&self, _payload: &[u8]) -> Result<Vec<ResourceType>, String> {
        Ok(vec![ResourceType::host::<UdpSocket>()])
    }

    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            let stream = ctx
                .table()
                .get(&Resource::<DurableIncomingDatagramStream>::new_borrow(rep))
                .map_err(declined)?;
            let socket = stream.socket;
            Recorded::depending_on(&DatagramStreamRecord { permit: None }, vec![socket])
        })
    }

    fn recreate<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        payload: &'a [u8],
        depends: &'a [u32],
    ) -> BoxFuture<'a, Result<u32, String>> {
        Box::pin(async move {
            if decode::<DatagramStreamRecord>(payload)?.permit.is_some() {
                return Err("the record of an incoming datagram stream has a permit".to_string());
            }
            let socket = parent(depends)?;
            ctx.table()
                .push_child_resource(
                    DurableIncomingDatagramStream {
                        socket,
                        native: None,
                    },
                    &Resource::<UdpSocket>::new_borrow(socket),
                )
                .map(|stream| stream.rep())
                .map_err(|error| error.to_string())
        })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        delete::<Ctx, DurableIncomingDatagramStream>(ctx, rep).map(drop)
    }
}

struct OutgoingDatagramStreamRecipe;

impl<Ctx: WorkerCtx> Recipe<Ctx> for OutgoingDatagramStreamRecipe {
    fn name(&self) -> &'static str {
        "wasi:sockets@0.2/outgoing-datagram-stream"
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::host::<OutgoingDatagramStream>()
    }

    fn dependencies(&self, _payload: &[u8]) -> Result<Vec<ResourceType>, String> {
        Ok(vec![ResourceType::host::<UdpSocket>()])
    }

    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            let stream = ctx
                .table()
                .get(&Resource::<DurableOutgoingDatagramStream>::new_borrow(rep))
                .map_err(declined)?;
            let socket = stream.socket;
            Recorded::depending_on(
                &DatagramStreamRecord {
                    permit: Some(stream.permit),
                },
                vec![socket],
            )
        })
    }

    fn recreate<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        payload: &'a [u8],
        depends: &'a [u32],
    ) -> BoxFuture<'a, Result<u32, String>> {
        Box::pin(async move {
            let record = decode::<DatagramStreamRecord>(payload)?;
            let socket = parent(depends)?;
            ctx.table()
                .push_child_resource(
                    DurableOutgoingDatagramStream {
                        socket,
                        native: None,
                        permit: record.permit.ok_or_else(|| {
                            "the record of an outgoing datagram stream has no permit".to_string()
                        })?,
                    },
                    &Resource::<UdpSocket>::new_borrow(socket),
                )
                .map(|stream| stream.rep())
                .map_err(|error| error.to_string())
        })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        delete::<Ctx, DurableOutgoingDatagramStream>(ctx, rep).map(drop)
    }
}

struct ResolveAddressStreamRecipe;

impl<Ctx: WorkerCtx> Recipe<Ctx> for ResolveAddressStreamRecipe {
    fn name(&self) -> &'static str {
        "wasi:sockets@0.2/resolve-address-stream"
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::host::<ResolveAddressStream>()
    }

    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            // The addresses can be read only by taking them; the stream gets them back unread.
            let mut addresses = Vec::new();
            let mut wasi = ctx.as_wasi_view();
            let mut view = wasi.sockets();
            while let Some(address) =
                HostResolveAddressStream::resolve_next_address(&mut view, Resource::new_borrow(rep))
                    .map_err(|error| Decline(format!("the lookup failed: {error:?}")))?
            {
                addresses.push(address);
            }
            let addresses = wire::record_ips(addresses);
            *view
                .table
                .get_mut(&Resource::<ResolveAddressStream>::new_borrow(rep))
                .map_err(declined)? = ResolveAddressStream::from_addresses(
                addresses
                    .0
                    .iter()
                    .cloned()
                    .map(std::net::IpAddr::from)
                    .collect(),
            );
            Recorded::new(&addresses)
        })
    }

    fn recreate<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        payload: &'a [u8],
        _depends: &'a [u32],
    ) -> BoxFuture<'a, Result<u32, String>> {
        Box::pin(async move {
            let addresses = decode::<SerializableIpAddresses>(payload)?
                .0
                .into_iter()
                .map(Into::into)
                .collect();
            ctx.table()
                .push_resource(ResolveAddressStream::from_addresses(addresses))
                .map(|stream| stream.rep())
                .map_err(|error| error.to_string())
        })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        delete::<Ctx, ResolveAddressStream>(ctx, rep).map(drop)
    }
}

crate::durable_host::runtime_image::resources::host_resources! {
    Network,
    TcpSocket,
    UdpSocket,
    DurableIncomingDatagramStream as IncomingDatagramStream,
    DurableOutgoingDatagramStream as OutgoingDatagramStream,
    ResolveAddressStream,
}

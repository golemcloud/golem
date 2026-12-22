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

use crate::durable_host::io::recipe::PollableOrigin;
use crate::durable_host::runtime_image::resources::PushResource;
use crate::wasi_oplog::sockets as wire;
use wasmtime::component::Resource;

use crate::durable_host::authorization::targets::dns_target;
use crate::durable_host::concurrent::{
    CallReplayOutcome, DurableCallSession, NotCancellable, ResolvedCall,
};
use crate::durable_host::durability::{GuestTaskContext, HostFailureKind, InternalRetryResult};
use crate::durable_host::{DurabilityHost, DurableWorkerCtx};
use crate::workerctx::WorkerCtx;
use golem_common::model::oplog::host_functions::SocketsIpNameLookupResolveAddresses;
use golem_common::model::oplog::{
    DurableFunctionType, HostRequestSocketsResolveName, HostResponseSocketsResolveName,
};
use wasmtime_wasi::p2::SocketError;
use wasmtime_wasi::p2::bindings::sockets::ip_name_lookup::{
    Host, HostResolveAddressStream, IpAddress, Network, ResolveAddressStream,
};
use wasmtime_wasi::p2::bindings::sockets::network::ErrorCode;
use wasmtime_wasi::sockets::WasiSocketsView as _;
use wasmtime_wasi::{DynPollable, Pollable};

impl<Ctx: WorkerCtx> HostResolveAddressStream for DurableWorkerCtx<Ctx> {
    fn resolve_next_address(
        &mut self,
        self_: Resource<ResolveAddressStream>,
    ) -> Result<Option<IpAddress>, SocketError> {
        self.observe_function_call(
            "sockets::ip_name_lookup::resolve_address_stream",
            "resolve_next_address",
        );
        HostResolveAddressStream::resolve_next_address(&mut self.as_wasi_view().sockets(), self_)
    }

    fn subscribe(
        &mut self,
        self_: Resource<ResolveAddressStream>,
    ) -> wasmtime::Result<Resource<DynPollable>> {
        self.observe_function_call(
            "sockets::ip_name_lookup::resolve_address_stream",
            "subscribe",
        );
        let stream = self_.rep();
        let pollable =
            HostResolveAddressStream::subscribe(&mut self.as_wasi_view().sockets(), self_)?;
        self.state
            .pollable_origins
            .insert(pollable.rep(), PollableOrigin::ResolveAddressStream(stream));
        Ok(pollable)
    }

    async fn drop(&mut self, rep: Resource<ResolveAddressStream>) -> wasmtime::Result<()> {
        self.observe_function_call("sockets::ip_name_lookup::resolve_address_stream", "drop");
        HostResolveAddressStream::drop(&mut self.as_wasi_view().sockets(), rep).await
    }
}

impl<Ctx: WorkerCtx> Host for DurableWorkerCtx<Ctx> {
    async fn resolve_addresses(
        &mut self,
        network: Resource<Network>,
        name: String,
    ) -> Result<Resource<ResolveAddressStream>, SocketError> {
        let custom_invocation =
            wasmtime::component::current_guest_task_context::<GuestTaskContext>()
                .map_err(SocketError::trap)?;
        // `ReadRemote` with a one-shot/loop in-function retry. The eager `Start` captures the
        // request name; on replay a committed `Start` without its `End` is re-executable (read), so
        // the live side effect runs from a single shared block for both the live and
        // incomplete-replay paths.
        let begun =
            DurableCallSession::<SocketsIpNameLookupResolveAddresses, NotCancellable>::begin(
                self,
                DurableFunctionType::ReadRemote,
            )
            .await
            .map_err(SocketError::trap)?;

        // Whether this call records its `End` now, which is where a P2 lookup links.
        let mut recorded = true;
        let result = 'resp: {
            let mut handle = match begun.resolve(self).await? {
                ResolvedCall::Live(begun) => {
                    let denial = match dns_target(&name) {
                        Ok(target) => match self.authorize_live_permission(&target).await {
                            Ok(Ok(_)) => None,
                            Ok(Err(error)) => Some(error.to_string()),
                            Err(error) => Some(error.to_string()),
                        },
                        Err(error) => Some(error.to_string()),
                    };
                    let request = HostRequestSocketsResolveName { name: name.clone() };
                    if let Some(denial) = denial {
                        break 'resp begun
                            .start_live_denied(self, request, denial)
                            .await
                            .map_err(|e| SocketError::trap(wasmtime::Error::from_anyhow(e)))?;
                    }
                    begun.start_live(self, request).await?
                }
                ResolvedCall::Replay(mut handle) => {
                    match handle.replay(self).await? {
                        CallReplayOutcome::Replayed(response) => {
                            recorded = false;
                            break 'resp response;
                        }
                        CallReplayOutcome::Incomplete(live) => handle = live,
                    }
                    handle
                }
            };

            // A native lookup reaches a resolver. The refusal comes before the retry and the
            // serialization, so it never becomes a recorded socket error.
            self.state
                .refuse_native_peer_effect("sockets::ip_name_lookup::resolve_addresses")
                .map_err(|error| SocketError::trap(wasmtime::Error::from(error)))?;
            let result = loop {
                let network_borrow = Resource::new_borrow(network.rep());
                let result = resolve_and_drain_addresses(self, network_borrow, name.clone()).await;
                match handle
                    .try_trigger_retry_or_loop(self, &result, |err| match err.downcast_ref() {
                        Some(
                            ErrorCode::NameUnresolvable
                            | ErrorCode::PermanentResolverFailure
                            | ErrorCode::AccessDenied,
                        ) => HostFailureKind::Permanent,
                        _ => HostFailureKind::Transient,
                    })
                    .await
                    .map_err(|e| SocketError::trap(wasmtime::Error::from_anyhow(e)))?
                {
                    InternalRetryResult::Persist => break result,
                    InternalRetryResult::RetryInternally => continue,
                }
            };

            let serializable_result = match result {
                Ok(addresses) => Ok(wire::record_ips(addresses)),
                Err(error) => Err(wire::record_lookup_socket_error(error)),
            };
            handle
                .complete(
                    self,
                    HostResponseSocketsResolveName {
                        result: serializable_result,
                    },
                )
                .await?
        };

        match result.result {
            Ok(addresses) => {
                self.link_resolved_addresses(
                    custom_invocation.as_deref(),
                    &name,
                    addresses.0.iter().cloned().map(std::net::IpAddr::from),
                    recorded,
                )
                .map_err(|error| SocketError::trap(wasmtime::Error::from(error)))?;
                let addresses = addresses
                    .0
                    .into_iter()
                    .map(std::net::IpAddr::from)
                    .collect();
                let stream = ResolveAddressStream::from_addresses(addresses);
                Ok(self.table().push_resource(stream)?)
            }
            Err(err) => Err(wire::replay_socket_error(err)),
        }
    }
}

async fn resolve_and_drain_addresses<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    network: Resource<Network>,
    name: String,
) -> Result<Vec<IpAddress>, SocketError> {
    let stream = Host::resolve_addresses(&mut ctx.as_wasi_view().sockets(), network, name).await?;
    let stream = ctx.table().delete(stream)?;
    let addresses = drain_resolve_address_stream(ctx, stream).await?;
    Ok(addresses)
}

async fn drain_resolve_address_stream<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    mut stream: ResolveAddressStream,
) -> Result<Vec<IpAddress>, SocketError> {
    let mut addresses = Vec::new();

    stream.ready().await;
    // Keep the stream locally owned, including on cancellation or a drain error.
    let mut table = wasmtime::component::ResourceTable::new();
    let resource = table.push_resource(stream)?;
    let mut view = ctx.as_wasi_view();
    let mut sockets = view.sockets();
    sockets.table = &mut table;
    while let Some(address) = HostResolveAddressStream::resolve_next_address(
        &mut sockets,
        Resource::new_borrow(resource.rep()),
    )? {
        addresses.push(address);
    }
    Ok(addresses)
}

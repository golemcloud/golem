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

use crate::durable_host::attribution::Attributed;
use crate::durable_host::cancel_delivery::CancelDelivery;
use crate::durable_host::concurrent::{DurableCallSession, NotCancellable};
use crate::durable_host::{DurabilityHost, DurableFunctionType, DurableWorkerCtx};
use crate::preview2::golem::agent::invocation_context::{
    CurrentInvocationId, Host, HostWithStore, InvocationCaller,
};
use crate::services::HasWorker;
use crate::workerctx::WorkerCtx;
use golem_common::model::oplog::host_functions::GolemAgentIsCancelRequested;
use golem_common::model::oplog::{HostRequestNoInput, HostResponseGolemAgentCancelRequested};
use golem_schema::schema::wit::wire;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use wasmtime::StoreContextMut;
use wasmtime::component::{Access, FutureProducer, FutureReader, HasSelf};

/// `invocation-id` and `caller` read values that the invocation start recorded, so neither is a
/// durable call. `is-cancel-requested` is a durable read of the worker's cancel requests.
impl<Ctx: WorkerCtx> Host for DurableWorkerCtx<Ctx> {
    async fn invocation_id(&mut self) -> anyhow::Result<Option<CurrentInvocationId>> {
        DurabilityHost::observe_function_call(self, "golem_agent", "invocation_id");
        Ok(self
            .current_invocation_id()
            .map(|invocation_id| CurrentInvocationId {
                owner: match invocation_id.owner() {
                    golem_common::model::InvocationOwner::Agent(agent) => {
                        wire::InvocationOwner::Agent(golem_component_host::agent::encode_agent_id(
                            *agent,
                        ))
                    }
                    golem_common::model::InvocationOwner::Tool(tool) => {
                        wire::InvocationOwner::Tool(tool.to_string())
                    }
                },
                id: invocation_id.uuid().into(),
            }))
    }

    async fn caller(&mut self) -> anyhow::Result<InvocationCaller> {
        DurabilityHost::observe_function_call(self, "golem_agent", "caller");
        Ok(self.invocation_caller()?.into())
    }

    async fn is_cancel_requested(&mut self) -> anyhow::Result<bool> {
        DurabilityHost::observe_function_call(self, "golem_agent", "is_cancel_requested");
        let Some(invocation_id) = self.own_invocation_id() else {
            return Ok(false);
        };
        let handle = DurableCallSession::<GolemAgentIsCancelRequested, NotCancellable>::start(
            self,
            HostRequestNoInput {},
            DurableFunctionType::ReadLocal,
        )
        .await?;
        let result = handle
            .run(self, async |ctx| -> wasmtime::Result<_> {
                Ok(HostResponseGolemAgentCancelRequested {
                    requested: ctx
                        .public_state
                        .worker()
                        .cancel_requests()
                        .is_requested(&invocation_id),
                })
            })
            .await?;
        Ok(result.requested)
    }
}

impl<U: Send + 'static, Ctx: WorkerCtx> HostWithStore<U> for HasSelf<DurableWorkerCtx<Ctx>> {
    fn cancel_requested(mut host: Access<U, Self>) -> anyhow::Result<FutureReader<()>> {
        let ctx = host.get();
        DurabilityHost::observe_function_call(ctx, "golem_agent", "cancel_requested");
        let delivered = ctx
            .own_invocation_id()
            .and(ctx.state.invocation_state().cancel_delivery.as_ref())
            .map(|delivery| {
                let delivered: DeliveredFuture = Box::pin(delivery.delivered());
                (delivery.clone(), delivered)
            });
        let producer = Attributed::new(ctx.attribution.clone(), CancelRequestedProducer(delivered));
        Ok(FutureReader::new(&mut host, producer)?)
    }
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    /// The invocation whose cancel request the guest code of this Store observes. An entity
    /// Store observes none: its body does not receive the enclosing invocation's request.
    fn own_invocation_id(&self) -> Option<golem_common::model::InvocationId> {
        if self.entity_invocation_scope.is_some() {
            return None;
        }
        self.current_invocation_id().map(|id| id.id())
    }
}

type DeliveredFuture = Pin<Box<dyn Future<Output = Result<(), WorkerExecutorError>> + Send>>;

/// Resolves when the invocation's cancel request reached the guest code, and drives that delivery
/// while the Store polls it. Without a delivery, outside an invocation, it never resolves. A
/// dropped or cancelled read records nothing.
struct CancelRequestedProducer(Option<(Arc<CancelDelivery>, DeliveredFuture)>);

impl<D: Send + 'static> FutureProducer<D> for CancelRequestedProducer {
    type Item = ();

    fn poll_produce(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        _store: StoreContextMut<D>,
        finish: bool,
    ) -> Poll<wasmtime::Result<Option<Self::Item>>> {
        if finish {
            // A cancelled read may keep the reader for a later read. It releases what the
            // driving future holds, so another future of the invocation can take over.
            if let Some((delivery, delivered)) = self.0.as_mut() {
                *delivered = Box::pin(delivery.delivered());
            }
            return Poll::Ready(Ok(None));
        }
        let Some((_, delivered)) = self.0.as_mut() else {
            return Poll::Pending;
        };
        let result = std::task::ready!(delivered.as_mut().poll(cx));
        self.0 = None;
        Poll::Ready(result.map(Some).map_err(wasmtime::Error::from))
    }
}

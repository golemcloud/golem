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
use crate::worker::suspension::{RuntimeStore, SuspensionWait};
use crate::workerctx::WorkerCtx;
use golem_common::model::InterruptKind;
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
/// durable call. `is-cancel-requested` is a durable read of the worker's cancel requests, or, for
/// work that a settled invocation left, of the requests recorded before that settlement.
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
        let Some(scope) = self.cancel_scope() else {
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
                // The registry drops a request at the settlement of its invocation.
                let settled = scope.entity_parent_start_index.is_none()
                    && ctx
                        .state
                        .invocations
                        .is_closed(ctx.state.attribution.resolve());
                let requested = if settled {
                    ctx.state
                        .replay_state
                        .cancel_requested_before_settlement(scope.invocation_id)
                } else {
                    ctx.public_state
                        .worker()
                        .cancel_requests()
                        .is_requested(&scope)
                };
                Ok(HostResponseGolemAgentCancelRequested { requested })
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
            .cancel_scope()
            .and(ctx.state.cancel_delivery())
            .map(|delivery| {
                let delivered: DeliveredFuture = Box::pin(delivery.delivered());
                (delivery.clone(), delivered)
            });
        let producer = Attributed::new(
            ctx.attribution.clone(),
            CancelRequestedProducer {
                delivered,
                suspended: ctx.runtime_suspension.as_ref().map(|runtime| {
                    let suspended: SuspendedFuture = Box::pin(runtime.suspended());
                    suspended
                }),
                runtime: ctx.runtime_suspension.clone(),
                wait: None,
            },
        );
        Ok(FutureReader::new(&mut host, producer)?)
    }
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    /// Entity bodies keep the enclosing invocation ID but observe only their own request.
    pub fn cancel_scope(&self) -> Option<golem_common::model::InvocationCancelScope> {
        self.current_invocation_id()
            .map(|id| golem_common::model::InvocationCancelScope {
                invocation_id: id.id(),
                entity_parent_start_index: self.entity_parent_start_index(),
            })
    }
}

type DeliveredFuture = Pin<Box<dyn Future<Output = Result<(), WorkerExecutorError>> + Send>>;
type SuspendedFuture = Pin<Box<dyn Future<Output = InterruptKind> + Send>>;

/// Resolves when the invocation's cancel request reached the guest code, and drives that delivery
/// while the Store polls it. Without a delivery, outside an invocation, it never resolves. A
/// dropped or cancelled read records nothing.
struct CancelRequestedProducer {
    delivered: Option<(Arc<CancelDelivery>, DeliveredFuture)>,
    runtime: Option<Arc<RuntimeStore>>,
    /// Lets the agent suspend while the read is pending: a cancel request resumes it.
    wait: Option<SuspensionWait>,
    /// Stops the instance once the agent suspends. The read can be the only wait of the guest, so
    /// it must not leave that to another import.
    suspended: Option<SuspendedFuture>,
}

impl<D: Send + 'static> FutureProducer<D> for CancelRequestedProducer {
    type Item = ();

    fn poll_produce(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        store: StoreContextMut<D>,
        finish: bool,
    ) -> Poll<wasmtime::Result<Option<Self::Item>>> {
        if finish {
            self.wait = None;
            // A cancelled read may keep the reader for a later read. It releases what the
            // driving future holds, so another future of the invocation can take over.
            if let Some((delivery, delivered)) = self.delivered.as_mut() {
                *delivered = Box::pin(delivery.delivered());
            }
            return Poll::Ready(Ok(None));
        }
        if let Some(suspended) = self.suspended.as_mut()
            && let Poll::Ready(kind) = suspended.as_mut().poll(cx)
        {
            self.suspended = None;
            return Poll::Ready(Err(wasmtime::Error::from_anyhow(kind.into())));
        }
        let activity = store.runtime_activity();
        if self.wait.is_none()
            && let Some(activity) = activity
        {
            self.wait = self
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.promise(activity));
        }
        let delivered = self
            .delivered
            .as_mut()
            .map_or(Poll::Pending, |(_, delivered)| delivered.as_mut().poll(cx));
        let Poll::Ready(result) = delivered else {
            // The guest's read polls outside any activity. Wasmtime starts the transfer that
            // continues a pending read right after this poll.
            if activity.is_none()
                && let Some(runtime) = &self.runtime
            {
                runtime.next_transfer_waits_for_cancel();
            }
            return Poll::Pending;
        };
        self.wait = None;
        self.delivered = None;
        Poll::Ready(result.map(Some).map_err(wasmtime::Error::from))
    }
}

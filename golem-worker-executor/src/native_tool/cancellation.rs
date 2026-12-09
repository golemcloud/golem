// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use super::*;
use crate::durable_host::concurrent::{
    AccessClaimOptions, Cancellable, DeferredCallReplayOutcome, DurableCallSession,
};
use golem_common::model::oplog::host_functions::{
    GolemAgentCancelRequested, GolemAgentIsCancelRequested,
};
use golem_common::model::oplog::{
    DurableFunctionType, HostPayloadPair, HostRequestNoInput, HostResponseGolemAgentCancelRequested,
};
use std::sync::{Mutex, Weak};
use std::task::{Poll, Waker};

/// The native body owns the context. Escaped observation handles become inert at its end.
pub(super) struct NativeCancellationScope<Ctx: WorkerCtx> {
    observer: Arc<NativeCancellationObserver<Ctx>>,
}

struct NativeCancellationObserver<Ctx: WorkerCtx> {
    state: Mutex<ObservationState<Ctx>>,
    tasks: NativeReconstructionSpawner,
}

struct ObservationState<Ctx: WorkerCtx> {
    context: Option<SharedDurableContext<Ctx>>,
    operations: Vec<Weak<Mutex<Observation>>>,
}

struct Observation {
    future: Option<std::pin::Pin<Box<dyn Future<Output = Option<bool>> + Send>>>,
    waiter: Option<Waker>,
}

impl<Ctx: WorkerCtx> NativeCancellationScope<Ctx> {
    pub(super) fn new(
        context: SharedDurableContext<Ctx>,
        tasks: NativeReconstructionSpawner,
    ) -> Self {
        Self {
            observer: Arc::new(NativeCancellationObserver {
                state: Mutex::new(ObservationState {
                    context: Some(context),
                    operations: Vec::new(),
                }),
                tasks,
            }),
        }
    }

    pub(super) fn handle(&self) -> golem_native_tool::NativeToolCancellation {
        golem_native_tool::NativeToolCancellation::from_observer(self.observer.clone())
    }

    pub(super) fn close(&self) {
        let operations = {
            let mut state = self.observer.state.lock().unwrap();
            state.context.take();
            std::mem::take(&mut state.operations)
        };
        for operation in operations
            .into_iter()
            .filter_map(|operation| operation.upgrade())
        {
            let (future, waiter) = {
                let mut operation = operation.lock().unwrap();
                (operation.future.take(), operation.waiter.take())
            };
            // Reclaim the call before the entity's final cleanup drain, even when its
            // caller retains the observation future without ever polling it again.
            drop(future);
            if let Some(waiter) = waiter {
                waiter.wake();
            }
        }
    }
}

impl<Ctx: WorkerCtx> Drop for NativeCancellationScope<Ctx> {
    fn drop(&mut self) {
        self.close();
    }
}

impl<Ctx: WorkerCtx> NativeCancellationObserver<Ctx> {
    async fn observe<Pair>(&self, wait: bool) -> Option<bool>
    where
        Pair:
            HostPayloadPair<Req = HostRequestNoInput, Resp = HostResponseGolemAgentCancelRequested>,
    {
        let operation = {
            let mut state = self.state.lock().unwrap();
            let context = state.context.clone()?;
            let tasks = self.tasks.clone();
            let operation = Arc::new(Mutex::new(Observation {
                future: Some(Box::pin(Self::run::<Pair>(context, tasks, wait))),
                waiter: None,
            }));
            state
                .operations
                .retain(|operation| operation.strong_count() != 0);
            state.operations.push(Arc::downgrade(&operation));
            operation
        };
        std::future::poll_fn(|cx| {
            let mut operation = operation.lock().unwrap();
            operation.waiter = Some(cx.waker().clone());
            let result = match &mut operation.future {
                Some(future) => future.as_mut().poll(cx),
                None => Poll::Ready(None),
            };
            if result.is_ready() {
                operation.future.take();
                operation.waiter.take();
            }
            result
        })
        .await
    }

    async fn run<Pair>(
        mut context: SharedDurableContext<Ctx>,
        tasks: NativeReconstructionSpawner,
        wait: bool,
    ) -> Option<bool>
    where
        Pair:
            HostPayloadPair<Req = HostRequestNoInput, Resp = HostResponseGolemAgentCancelRequested>,
    {
        let observation = async {
            let scope = context.with_ctx(|ctx| ctx.cancel_scope());
            let Some(scope) = scope else {
                return Ok::<_, anyhow::Error>(false);
            };
            let requests =
                context.with_ctx(|ctx| ctx.public_state.worker().cancel_requests().clone());
            let call = DurableCallSession::<Pair, Cancellable>::start_context_with_options(
                &context,
                |ctx: &mut Ctx| ctx.durable_ctx_mut(),
                DurableFunctionType::ReadLocal,
                AccessClaimOptions::default(),
                async |_| Ok(HostRequestNoInput {}),
            )
            .await?;
            let replayed = if call.is_live() {
                DeferredCallReplayOutcome::Incomplete(call)
            } else {
                call.replay_deferred(&mut context).await?
            };
            let (response, mut delivery) = match replayed {
                DeferredCallReplayOutcome::Replayed(response, delivery) => (response, delivery),
                DeferredCallReplayOutcome::Incomplete(call) => {
                    if wait {
                        requests.requested(scope).await;
                    }
                    call.complete_deferred(
                        &mut context,
                        HostResponseGolemAgentCancelRequested {
                            requested: requests.is_requested(&scope),
                        },
                    )
                    .await?
                }
            };
            if delivery.is_replay_discarded() {
                return std::future::pending().await;
            }
            delivery.prepare_host_delivery(None).await?;
            delivery.delivered();
            Ok(response.requested)
        };
        match observation.await {
            Ok(requested) => Some(requested),
            Err(error) => {
                let failure = context.with_ctx(|ctx| native_host_failure(ctx, error));
                let _ = tasks.report_body_failure(failure);
                drop(context);
                std::future::pending().await
            }
        }
    }
}

impl<Ctx: WorkerCtx> golem_native_tool::NativeToolCancellationObserver
    for NativeCancellationObserver<Ctx>
{
    fn is_cancelled(&self) -> std::pin::Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        Box::pin(async {
            self.observe::<GolemAgentIsCancelRequested>(false)
                .await
                .unwrap_or(false)
        })
    }

    fn cancelled(&self) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async {
            if self.observe::<GolemAgentCancelRequested>(true).await != Some(true) {
                std::future::pending::<()>().await;
            }
        })
    }
}

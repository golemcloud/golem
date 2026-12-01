// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use super::*;
use crate::durable_host::concurrent::{ContextWindow, DurableAccess, SharedDurableContext};
use crate::worker::tasks::NativeReconstructionSpawner;

/// Tool-local task capabilities. Durable calls still use the ordinary context protocol;
/// only ownership of helper tasks and guest delivery depends on the caller's runtime.
pub(crate) trait ToolAccess<Ctx: WorkerCtx>:
    DurableAccess<Self::Data, Self::View> + Sync
{
    type Data: Send + 'static;
    type View: HasData + ?Sized + 'static;

    fn getter(&self) -> fn(&mut Self::Data) -> &mut DurableWorkerCtx<Ctx>;
    fn guest_accessor(&self) -> Option<&Accessor<Self::Data, Self::View>>;
    fn capture_settlement(&self) -> wasmtime::Result<EntitySettlementContext<Ctx>>;
    fn retain_supervisor_join(&self, _join: tokio::task::JoinHandle<Option<()>>) {}
    fn spawn_input_task(
        &self,
        task: crate::durable_host::durable_session::InputProducerTask<Ctx>,
    ) -> wasmtime::Result<()>;
    fn native_stdin(
        &self,
        endpoint: DurableInputEndpoint,
    ) -> anyhow::Result<Resource<ToolStdinEntry>>;

    fn with_tool<R>(&self, f: impl FnOnce(ToolWindow<'_, Ctx>) -> R) -> R {
        self.with(|mut access| {
            f(ToolWindow {
                ctx: (self.getter())(access.data_mut()),
            })
        })
    }
}

pub(crate) struct ToolWindow<'a, Ctx: WorkerCtx> {
    ctx: &'a mut DurableWorkerCtx<Ctx>,
}

impl<Ctx: WorkerCtx> ToolWindow<'_, Ctx> {
    pub(crate) fn get(&mut self) -> &mut DurableWorkerCtx<Ctx> {
        self.ctx
    }
}

impl<U: Send + 'static, Ctx: WorkerCtx> ToolAccess<Ctx>
    for Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>
{
    type Data = U;
    type View = HasSelf<DurableWorkerCtx<Ctx>>;

    fn getter(&self) -> fn(&mut U) -> &mut DurableWorkerCtx<Ctx> {
        Accessor::<U, HasSelf<DurableWorkerCtx<Ctx>>>::getter(self)
    }

    fn guest_accessor(&self) -> Option<&Accessor<U, Self::View>> {
        Some(self)
    }

    fn capture_settlement(&self) -> wasmtime::Result<EntitySettlementContext<Ctx>> {
        EntitySettlementContext::capture(self, self.getter())
    }

    fn spawn_input_task(
        &self,
        task: crate::durable_host::durable_session::InputProducerTask<Ctx>,
    ) -> wasmtime::Result<()> {
        let get_ctx = self.getter();
        let captured = self.with_tool(|mut access| access.get().attribution.capture());
        self.spawn(async move |access| captured.run(task.run(access, get_ctx)).await)?;
        Ok(())
    }

    fn native_stdin(
        &self,
        endpoint: DurableInputEndpoint,
    ) -> anyhow::Result<Resource<ToolStdinEntry>> {
        super::endpoints::create_native_underlying_stdin(self, endpoint)
    }
}

pub(super) struct NativeToolAccess<Ctx: WorkerCtx> {
    pub(super) context: SharedDurableContext<Ctx>,
    pub(super) tasks: NativeReconstructionSpawner,
}

impl<Ctx: WorkerCtx> Clone for NativeToolAccess<Ctx> {
    fn clone(&self) -> Self {
        Self {
            context: self.context.clone(),
            tasks: self.tasks.clone(),
        }
    }
}

impl<Ctx: WorkerCtx> DurableAccess<Ctx, HasSelf<Ctx>> for NativeToolAccess<Ctx> {
    fn with<R>(&self, f: impl FnOnce(ContextWindow<'_, Ctx>) -> R) -> R {
        self.context.with(f)
    }

    fn custom_invocation_scope(
        &self,
    ) -> Result<Option<crate::durable_host::durability::CustomInvocationScope>, WorkerExecutorError>
    {
        self.context.custom_invocation_scope()
    }

    fn call_invocation_id<C: WorkerCtx>(
        &self,
        get_ctx: fn(&mut Ctx) -> &mut DurableWorkerCtx<C>,
        observed_by_custom_invocation: bool,
    ) -> Result<Option<golem_common::model::oplog::DurableInvocationId>, WorkerExecutorError> {
        self.context
            .call_invocation_id(get_ctx, observed_by_custom_invocation)
    }

    fn runtime_activity(&self) -> Option<wasmtime::component::RuntimeActivityId> {
        None
    }
}

impl<Ctx: WorkerCtx> ToolAccess<Ctx> for NativeToolAccess<Ctx> {
    type Data = Ctx;
    type View = HasSelf<Ctx>;

    fn getter(&self) -> fn(&mut Ctx) -> &mut DurableWorkerCtx<Ctx> {
        |ctx| ctx.durable_ctx_mut()
    }

    fn guest_accessor(&self) -> Option<&Accessor<Ctx, Self::View>> {
        None
    }

    fn capture_settlement(&self) -> wasmtime::Result<EntitySettlementContext<Ctx>> {
        EntitySettlementContext::capture_shared(&self.context, &self.tasks)
    }

    fn retain_supervisor_join(&self, join: tokio::task::JoinHandle<Option<()>>) {
        self.tasks.retain_supervisor_join(join);
    }

    fn spawn_input_task(
        &self,
        task: crate::durable_host::durable_session::InputProducerTask<Ctx>,
    ) -> wasmtime::Result<()> {
        let captured = self.context.with_ctx(|ctx| ctx.attribution.capture());
        let context = self.context.clone();
        self.tasks
            .spawn(async move {
                captured
                    .run(task.run(&context, |ctx| ctx.durable_ctx_mut()))
                    .await
                    .map_err(|error| WorkerExecutorError::from(anyhow::Error::from(error)))
            })
            .map_err(Into::into)
    }

    fn native_stdin(
        &self,
        endpoint: DurableInputEndpoint,
    ) -> anyhow::Result<Resource<ToolStdinEntry>> {
        super::endpoints::create_host_underlying_stdin(self, endpoint)
    }
}

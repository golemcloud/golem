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

use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::attribution::Attributed;
use crate::durable_host::concurrent::DropEvent;
use crate::durable_host::durability::DurabilityHost;
use crate::durable_host::durable_session::{
    DurableInputEndpoint, DurableInputEvent, DurableInputProducer, DurableInputReceiveAdmission,
    ForwardedDurableInput,
};
use crate::durable_host::runtime_image::resources::PushResource;
use crate::durable_host::stream_transport::{
    LiveInputProducer, LiveStreamEndpoint, OutputStart, accounted_output_stream_pair,
    relay_stream_pair,
};
use crate::workerctx::WorkerCtx;
use golem_common::model::OplogIndex;
use golem_common::model::durable_stream::{
    LocalStreamReaderId, StreamError, StreamTerminal, StreamTerminalAuthor, StreamTerminalOrigin,
};
use golem_common::model::oplog::payload::QuotaTokenId;
use golem_schema::schema::schema_value::{
    PermissionCardValuePayload, QuotaTokenValuePayload, SecretValuePayload,
};
use golem_schema::schema::tool::compatibility::{
    ProjectionPlan, ProjectionStreamHandler, apply_projection,
};
use golem_schema::schema::wit::wire::{
    Host, HostQuotaToken, HostSchemaValueStream, HostSchemaValueStreamWithStore, HostSecret,
    HostWithStore, SchemaValueTree, StreamOutcome, Uuid,
};
use golem_schema::schema::wit::{
    PermissionCardHandleRep, PermissionCardResolver, QuotaTokenHandleRep, QuotaTokenResolver,
    SchemaValueStreamResolver, SecretHandleRep, SecretResolver,
};
use golem_schema::schema::{SchemaValueStream, SchemaValueStreamHandleRep};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::mpsc;
use wasmtime::component::{
    Access, Accessor, FutureReader, HasData, HasSelf, Resource, StreamReader,
};
use wasmtime::{AsContextMut, StoreContextMut};

pub use golem_service_base::model::tool_command::contains_stream;

#[derive(Clone)]
pub(crate) struct ExecutorProjectionStreams {
    pub(crate) capacity: usize,
    pub(crate) runtime_teardown: Arc<dyn Fn() -> bool + Send + Sync + 'static>,
    pub(crate) drop_event_sink: mpsc::UnboundedSender<DropEvent>,
    pub(crate) durable_receives: Option<mpsc::UnboundedSender<DurableInputReceiveAdmission>>,
    pub(crate) body_trap: Option<tokio::sync::watch::Receiver<Option<String>>>,
}

struct ProjectionReceiveDispatcher {
    receiver: mpsc::UnboundedReceiver<DurableInputReceiveAdmission>,
}

impl ProjectionReceiveDispatcher {
    async fn run<U: Send + 'static, Ctx: WorkerCtx>(
        mut self,
        accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    ) -> wasmtime::Result<()> {
        while let Some(request) = self.receiver.recv().await {
            accessor.spawn(async move |accessor| request.run(accessor).await)?;
        }
        Ok(())
    }
}

impl ExecutorProjectionStreams {
    async fn body_trapped(
        mut receiver: Option<tokio::sync::watch::Receiver<Option<String>>>,
    ) -> String {
        if let Some(receiver) = &mut receiver {
            loop {
                if let Some(details) = receiver.borrow_and_update().clone() {
                    return details;
                }
                if receiver.changed().await.is_err() {
                    break;
                }
            }
        }
        // Normal release and runtime loss do not select a producer terminal.
        std::future::pending().await
    }

    async fn store_closed(&self) {
        match &self.durable_receives {
            Some(sender) => sender.closed().await,
            None => std::future::pending().await,
        }
    }

    pub(crate) fn new<U: Send + 'static, Ctx: WorkerCtx>(
        accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    ) -> wasmtime::Result<Self> {
        let (sender, receiver) = mpsc::unbounded_channel();
        let task = ProjectionReceiveDispatcher { receiver };
        accessor.spawn(async move |accessor| task.run(accessor).await)?;
        Ok(accessor.with(|mut access| {
            let ctx = access.get();
            Self {
                capacity: ctx.live_stream_event_capacity(),
                runtime_teardown: ctx.stream_runtime_teardown_probe(),
                drop_event_sink: ctx
                    .state
                    .dropped_call_event_sender()
                    .expect("dropped-call event sender is always available"),
                durable_receives: Some(sender),
                body_trap: Some(
                    ctx.state
                        .invocation_state()
                        .streams()
                        .producers()
                        .projection_trap(),
                ),
            }
        }))
    }

    #[cfg(test)]
    pub(crate) fn for_test(capacity: usize) -> Self {
        let (drop_event_sink, _) = mpsc::unbounded_channel();
        Self {
            capacity,
            runtime_teardown: Arc::new(|| false),
            drop_event_sink,
            durable_receives: None,
            body_trap: None,
        }
    }
}

impl ProjectionStreamHandler for ExecutorProjectionStreams {
    fn project_stream(
        &mut self,
        stream: SchemaValueStream,
        item_plan: Option<ProjectionPlan>,
    ) -> Result<SchemaValueStream, String> {
        let Some(item_plan) = item_plan else {
            return Ok(stream);
        };
        let durable = stream
            .with_host_endpoint::<DurableInputEndpoint, _>(|_| ())
            .is_ok();
        if !durable && let Err(error) = stream.with_host_endpoint::<LiveStreamEndpoint, _>(|_| ()) {
            self.discard_stream(stream);
            return Err(error);
        }
        let (publisher, target) = relay_stream_pair(self.capacity)?;
        let target_lifecycle = target.lifecycle();
        let item_context = self.clone();
        if durable {
            let endpoint = stream.take_host_endpoint::<DurableInputEndpoint>()?;
            let mut source = DurableInputProducer::new(endpoint)
                .with_drop_cleanup(self.drop_event_sink.clone(), self.runtime_teardown.clone());
            tokio::spawn(async move {
                let mut trapped = Box::pin(Self::body_trapped(item_context.body_trap.clone()));
                loop {
                    let event = tokio::select! {
                        biased;
                        details = &mut trapped => {
                            source.abort_for_teardown();
                            if publisher.publish_terminal_with_origin(
                                StreamTerminalAuthor::Host,
                                StreamTerminalOrigin::Control,
                                StreamTerminal::Failed(StreamError::Trapped(details)),
                            ).await.is_err() {
                                target_lifecycle.abort();
                            }
                            return;
                        },
                        _ = item_context.store_closed() => {
                            source.abort_for_teardown();
                            target_lifecycle.abort();
                            return;
                        },
                        _ = target_lifecycle.cancelled() => return,
                        event = source.receive_value(item_context.durable_receives.as_ref()) => event,
                    };
                    let (publication, terminal): (Pin<Box<dyn Future<Output = _> + Send>>, bool) =
                        match event {
                            Ok(Some(DurableInputEvent::Item(value, reader, ordinal))) => {
                                let mut context = item_context.clone();
                                match apply_projection(&item_plan, value, &mut context) {
                                    Ok(value) => (Box::pin(publisher.publish_projected_item(value, Some((reader, ordinal)))), false),
                                    Err(error) => (
                                        Box::pin(publisher.publish_terminal(
                                            StreamTerminalAuthor::Protocol,
                                            StreamTerminal::Failed(StreamError::Interrupted(format!(
                                                "schema stream item projection failed at {}: {}",
                                                error.path, error.message
                                            ))),
                                        )),
                                        true,
                                    ),
                                }
                            }
                            Ok(Some(DurableInputEvent::Terminal {
                                authored_by,
                                terminal,
                            })) => (
                                Box::pin(publisher.publish_terminal(authored_by, terminal)),
                                true,
                            ),
                            Ok(None) => {
                                source.abort_for_teardown();
                                target_lifecycle.abort();
                                return;
                            }
                            Err(error)
                                if error
                                    .downcast_ref::<golem_common::model::InterruptKind>()
                                    .is_some() =>
                            {
                                source.abort_for_teardown();
                                target_lifecycle.abort();
                                return;
                            }
                            Err(error) => {
                                let message = format!("durable stream receive failed: {error}");
                                (Box::pin(publisher.publish_host_error(error, message)), true)
                            }
                        };
                    tokio::select! {
                        biased;
                        details = &mut trapped => {
                            source.abort_for_teardown();
                            if publisher.publish_terminal_with_origin(
                                StreamTerminalAuthor::Host,
                                StreamTerminalOrigin::Control,
                                StreamTerminal::Failed(StreamError::Trapped(details)),
                            ).await.is_err() {
                                target_lifecycle.abort();
                            }
                            return;
                        },
                        _ = item_context.store_closed() => {
                            source.abort_for_teardown();
                            target_lifecycle.abort();
                            return;
                        },
                        _ = target_lifecycle.cancelled() => return,
                        result = publication => {
                            if result.is_err() { target_lifecycle.abort(); return; }
                            if terminal { return; }
                        }
                    }
                }
            });
        } else {
            let source = stream.take_host_endpoint::<LiveStreamEndpoint>()?;
            let source_lifecycle = source.lifecycle();
            source_lifecycle.forward_to(&target_lifecycle, publisher.retirement());
            let activity = source.external_activity();
            let mut source = source.activate();
            tokio::spawn(async move {
                let _activity = activity;
                loop {
                    let event = tokio::select! {
                        biased;
                        _ = source_lifecycle.cancelled() => {
                            target_lifecycle.abort();
                            return;
                        },
                        _ = target_lifecycle.cancelled() => return,
                        event = source.recv() => event,
                    };
                    let mut terminal = true;
                    let publication: Pin<Box<dyn Future<Output = _> + Send>> = match event {
                        Ok(event) => match event.payload {
                            crate::durable_host::stream_bus::LiveStreamEventPayload::Item(
                                value,
                            ) => {
                                let mut context = item_context.clone();
                                match apply_projection(&item_plan, value, &mut context) {
                                    Ok(value) => {
                                        terminal = false;
                                        Box::pin(publisher.publish_projected_item(
                                            value,
                                            event.durable_item_position,
                                        ))
                                    }
                                    Err(error) => Box::pin(publisher.publish_terminal(
                                        StreamTerminalAuthor::Protocol,
                                        StreamTerminal::Failed(StreamError::Interrupted(format!(
                                            "schema stream item projection failed at {}: {}",
                                            error.path, error.message
                                        ))),
                                    )),
                                }
                            }
                            crate::durable_host::stream_bus::LiveStreamEventPayload::Terminal {
                                authored_by,
                                terminal,
                            } => Box::pin(publisher.publish_terminal_with_origin(
                                authored_by,
                                event.terminal_origin.expect("live terminal origin"),
                                terminal,
                            )),
                        },
                        Err(error) => Box::pin(publisher.publish_terminal(
                            StreamTerminalAuthor::Host,
                            StreamTerminal::Failed(StreamError::Interrupted(format!(
                                "live stream receive failed: {error:?}"
                            ))),
                        )),
                    };
                    tokio::select! {
                        biased;
                        _ = source_lifecycle.cancelled() => {
                            target_lifecycle.abort();
                            return;
                        },
                        _ = target_lifecycle.cancelled() => return,
                        result = publication => {
                            if result.is_err() {
                                target_lifecycle.abort();
                                return;
                            }
                            if terminal { return; }
                        },
                    }
                }
            });
        }
        Ok(SchemaValueStream::from_host_endpoint(target))
    }

    fn discard_stream(&mut self, stream: SchemaValueStream) {
        DurableInputProducer::drop_unread(
            stream.clone(),
            self.drop_event_sink.clone(),
            self.runtime_teardown.clone(),
        );
        if let Ok(endpoint) = stream.take_host_endpoint::<LiveStreamEndpoint>() {
            drop(endpoint);
        }
    }
}

pub struct StoreValueResolver<'a, Ctx: WorkerCtx> {
    ctx: &'a mut DurableWorkerCtx<Ctx>,
    quota_origin: Option<QuotaOrigin>,
    quota_ordinal: u64,
}

enum QuotaOrigin {
    InvocationInput(OplogIndex),
    RpcReply(OplogIndex),
    ToolReply(OplogIndex, u64),
    EntityInput(OplogIndex),
    MiddlewareParameters(OplogIndex),
    StreamItem(LocalStreamReaderId, u64),
}

impl<'a, Ctx: WorkerCtx> StoreValueResolver<'a, Ctx> {
    pub fn new(store: &'a mut StoreContextMut<'_, Ctx>) -> Self {
        Self {
            ctx: store.data_mut().durable_ctx_mut(),
            quota_origin: None,
            quota_ordinal: 0,
        }
    }

    pub(crate) fn for_invocation_input(store: &'a mut StoreContextMut<'_, Ctx>) -> Self {
        let mut resolver = Self::new(store);
        resolver.quota_origin = resolver
            .ctx
            .state
            .loop_invocation_state()
            .start_index
            .map(QuotaOrigin::InvocationInput);
        resolver
    }

    pub(crate) fn for_rpc_reply(
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        start: Option<OplogIndex>,
    ) -> Self {
        Self {
            ctx,
            quota_origin: start.map(QuotaOrigin::RpcReply),
            quota_ordinal: 0,
        }
    }

    pub(super) fn for_tool_reply(
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        start: Option<OplogIndex>,
        slot: u64,
    ) -> Self {
        Self {
            ctx,
            quota_origin: start.map(|start| QuotaOrigin::ToolReply(start, slot)),
            quota_ordinal: 0,
        }
    }

    pub(super) fn for_entity_input(
        store: &'a mut StoreContextMut<'_, Ctx>,
        start: Option<OplogIndex>,
    ) -> Self {
        let mut resolver = Self::new(store);
        resolver.quota_origin = start.map(QuotaOrigin::EntityInput);
        resolver
    }

    pub(super) fn for_middleware_parameters(
        store: &'a mut StoreContextMut<'_, Ctx>,
        start: Option<OplogIndex>,
    ) -> Self {
        let mut resolver = Self::new(store);
        resolver.quota_origin = start.map(QuotaOrigin::MiddlewareParameters);
        resolver
    }

    pub(super) fn for_stream_item(
        store: &'a mut StoreContextMut<'_, Ctx>,
        reader: LocalStreamReaderId,
        read_ordinal: u64,
    ) -> Self {
        let mut resolver = Self::new(store);
        resolver.quota_origin = Some(QuotaOrigin::StreamItem(reader, read_ordinal));
        resolver
    }
}

impl<Ctx: WorkerCtx> QuotaTokenResolver for StoreValueResolver<'_, Ctx> {
    type Error = WorkerExecutorError;

    fn snapshot_handle(
        &mut self,
        handle: Resource<QuotaTokenHandleRep>,
    ) -> Result<QuotaTokenValuePayload, Self::Error> {
        self.ctx.snapshot_handle(handle)
    }

    fn handle_from_snapshot(
        &mut self,
        snapshot: &QuotaTokenValuePayload,
    ) -> Result<Resource<QuotaTokenHandleRep>, Self::Error> {
        let id = self.quota_origin.as_ref().map(|origin| {
            let ordinal = self.quota_ordinal;
            self.quota_ordinal += 1;
            match origin {
                QuotaOrigin::InvocationInput(start) => QuotaTokenId::InvocationInput {
                    invocation_start: *start,
                    ordinal,
                },
                QuotaOrigin::RpcReply(start) => QuotaTokenId::RpcReply {
                    call_start: *start,
                    ordinal,
                },
                QuotaOrigin::ToolReply(start, slot) => QuotaTokenId::ToolReply {
                    call_start: *start,
                    response_slot: *slot,
                    ordinal,
                },
                QuotaOrigin::EntityInput(start) => QuotaTokenId::EntityInput {
                    entity_start: *start,
                    ordinal,
                },
                QuotaOrigin::MiddlewareParameters(start) => QuotaTokenId::MiddlewareParameters {
                    entity_start: *start,
                    ordinal,
                },
                QuotaOrigin::StreamItem(reader, read_ordinal) => QuotaTokenId::StreamItem {
                    reader: *reader,
                    read_ordinal: *read_ordinal,
                    ordinal,
                },
            }
        });
        self.ctx.restore_quota_token(snapshot, id)
    }

    fn drop_handle(&mut self, handle: Resource<QuotaTokenHandleRep>) {
        self.ctx.drop_handle(handle)
    }
}

impl<Ctx: WorkerCtx> SecretResolver for StoreValueResolver<'_, Ctx> {
    type Error = WorkerExecutorError;

    fn snapshot_secret_handle(
        &mut self,
        handle: Resource<SecretHandleRep>,
    ) -> Result<SecretValuePayload, Self::Error> {
        self.ctx.snapshot_secret_handle(handle)
    }

    fn secret_handle_from_snapshot(
        &mut self,
        snapshot: &SecretValuePayload,
    ) -> Result<Resource<SecretHandleRep>, Self::Error> {
        self.ctx.secret_handle_from_snapshot(snapshot)
    }

    fn drop_secret_handle(&mut self, handle: Resource<SecretHandleRep>) {
        self.ctx.drop_secret_handle(handle)
    }
}

impl<Ctx: WorkerCtx> PermissionCardResolver for StoreValueResolver<'_, Ctx> {
    type Error = WorkerExecutorError;

    fn snapshot_permission_card_handle(
        &mut self,
        handle: Resource<PermissionCardHandleRep>,
    ) -> Result<PermissionCardValuePayload, Self::Error> {
        self.ctx.snapshot_permission_card_handle(handle)
    }

    fn permission_card_handle_from_snapshot(
        &mut self,
        snapshot: &PermissionCardValuePayload,
    ) -> Result<Resource<PermissionCardHandleRep>, Self::Error> {
        self.ctx.permission_card_handle_from_snapshot(snapshot)
    }

    fn drop_permission_card_handle(&mut self, handle: Resource<PermissionCardHandleRep>) {
        self.ctx.drop_permission_card_handle(handle)
    }
}

impl<Ctx: WorkerCtx> SchemaValueStreamResolver for StoreValueResolver<'_, Ctx> {
    type Error = WorkerExecutorError;

    fn handle_from_stream(
        &mut self,
        stream: SchemaValueStream,
    ) -> Result<Resource<SchemaValueStreamHandleRep>, Self::Error> {
        self.ctx.handle_from_stream(stream)
    }

    fn stream_from_handle(
        &mut self,
        handle: Resource<SchemaValueStreamHandleRep>,
    ) -> Result<SchemaValueStream, Self::Error> {
        self.ctx.stream_from_handle(handle)
    }

    fn drop_stream_handle(&mut self, handle: Resource<SchemaValueStreamHandleRep>) {
        self.ctx.drop_stream_handle(handle)
    }
}

impl<Ctx: WorkerCtx> SchemaValueStreamResolver for DurableWorkerCtx<Ctx> {
    type Error = WorkerExecutorError;

    fn handle_from_stream(
        &mut self,
        stream: SchemaValueStream,
    ) -> Result<Resource<SchemaValueStreamHandleRep>, Self::Error> {
        self.table()
            .push_resource(SchemaValueStreamHandleRep::new(stream))
            .map_err(|error| {
                WorkerExecutorError::runtime(format!(
                    "failed to create schema-value-stream handle: {error}"
                ))
            })
    }

    fn stream_from_handle(
        &mut self,
        handle: Resource<SchemaValueStreamHandleRep>,
    ) -> Result<SchemaValueStream, Self::Error> {
        self.table()
            .delete(handle)
            .map(SchemaValueStreamHandleRep::into_stream)
            .map_err(|error| {
                WorkerExecutorError::runtime(format!("invalid schema-value-stream handle: {error}"))
            })
    }

    fn drop_stream_handle(&mut self, handle: Resource<SchemaValueStreamHandleRep>) {
        let drop_event_sink = self
            .state
            .dropped_call_event_sender()
            .expect("dropped-call event sender is always available");
        let runtime_teardown = self.stream_runtime_teardown_probe();
        let _ = dispose_stream_handle(self.table(), handle, drop_event_sink, runtime_teardown);
    }
}

/// Deletes `handle` from `table` and disposes of its stream as a guest drop of the resource does:
/// the endpoint of an unread durable input queues the cancellation of its source.
pub(crate) fn dispose_stream_handle(
    table: &mut wasmtime::component::ResourceTable,
    handle: Resource<SchemaValueStreamHandleRep>,
    drop_event_sink: mpsc::UnboundedSender<DropEvent>,
    runtime_teardown: Arc<dyn Fn() -> bool + Send + Sync>,
) -> Result<(), wasmtime::component::ResourceTableError> {
    let stream = table.delete(handle)?.into_stream();
    DurableInputProducer::drop_unread(stream, drop_event_sink, runtime_teardown);
    Ok(())
}

pub struct CoreTypesHost<Ctx: WorkerCtx>(PhantomData<Ctx>);

impl<Ctx: WorkerCtx> HasData for CoreTypesHost<Ctx> {
    type Data<'a> = &'a mut DurableWorkerCtx<Ctx>;
}

impl<Ctx: WorkerCtx> HostQuotaToken for DurableWorkerCtx<Ctx> {}
impl<Ctx: WorkerCtx> HostSecret for DurableWorkerCtx<Ctx> {}
impl<Ctx: WorkerCtx> HostSchemaValueStream for DurableWorkerCtx<Ctx> {}

impl<T: WorkerCtx, Ctx: WorkerCtx> HostSchemaValueStreamWithStore<T> for CoreTypesHost<Ctx> {
    async fn wrap(
        accessor: &Accessor<T, Self>,
        reader: StreamReader<SchemaValueTree>,
        mut outcome: FutureReader<Option<StreamOutcome>>,
    ) -> anyhow::Result<Resource<SchemaValueStreamHandleRep>> {
        accessor
            .with(|mut access| -> wasmtime::Result<_> {
                let mut reader = match reader.try_into::<ForwardedDurableInput>(&mut access) {
                    Ok(forwarded) => {
                        // The original durable handle already carries its exact terminal.
                        outcome.close(&mut access)?;
                        return access
                            .get()
                            .table()
                            .push_resource(SchemaValueStreamHandleRep::new(
                                SchemaValueStream::from_host_endpoint(forwarded),
                            ))
                            .map_err(|error| wasmtime::Error::msg(error.to_string()));
                    }
                    Err(reader) => reader,
                };
                let capacity = access.get().live_stream_event_capacity();
                let runtime_teardown = access.get().stream_runtime_teardown_probe();
                let interrupt = access.get().create_interrupt_signal();
                let runtime_source = access
                    .get()
                    .runtime_suspension
                    .as_ref()
                    .map(|runtime| runtime.source());
                let producer = access.get().register_schema_producer();
                let (consumer, stream) = accounted_output_stream_pair(
                    OutputStart::default(),
                    capacity,
                    runtime_teardown,
                    runtime_source,
                    interrupt,
                    Some(producer.clone()),
                )
                .map_err(wasmtime::Error::msg)?;
                if let Some(scope) = &access.get().tool_frontends {
                    consumer.retain_for_tool_return(scope);
                }
                let ends = &mut access.get().state.host_ends;
                let items_id = ends.output_stream(producer.output());
                let outcome_id = ends.output_outcome(producer.output());
                outcome.set_host_end_id(&mut access, outcome_id)?;
                reader.set_host_end_id(&mut access, items_id)?;
                outcome.pipe(&mut access, producer.consumer())?;
                reader.pipe(&mut access, consumer)?;
                access
                    .get()
                    .table()
                    .push_resource(SchemaValueStreamHandleRep::new(stream))
                    .map_err(|error| wasmtime::Error::msg(error.to_string()))
            })
            .map_err(|error| anyhow::anyhow!(error.to_string()))
    }

    async fn unwrap(
        accessor: &Accessor<T, Self>,
        value: Resource<SchemaValueStreamHandleRep>,
    ) -> anyhow::Result<(StreamReader<SchemaValueTree>, FutureReader<StreamOutcome>)> {
        accessor
            .with(|mut access| -> wasmtime::Result<_> {
                let stream = access
                    .get()
                    .table()
                    .delete(value)
                    .map_err(|error| wasmtime::Error::msg(error.to_string()))
                    .map(SchemaValueStreamHandleRep::into_stream)?;
                if stream
                    .with_host_endpoint::<DurableInputEndpoint, _>(|_| ())
                    .is_ok()
                {
                    let drop_event_sink = access
                        .get()
                        .state
                        .dropped_call_event_sender()
                        .expect("dropped-call event sender is always available");
                    let runtime_teardown = access.get().stream_runtime_teardown_probe();
                    let endpoint = stream
                        .take_host_endpoint::<DurableInputEndpoint>()
                        .map_err(wasmtime::Error::msg)?;
                    let (producer, outcome) = DurableInputProducer::new(endpoint)
                        .with_drop_cleanup(drop_event_sink, runtime_teardown)
                        .with_completion(&mut access.as_context_mut())?;
                    let id = producer
                        .open()
                        .cloned()
                        .map(|open| access.get().state.host_ends.input_stream(&open));
                    let producer = Attributed::new(access.get().attribution.clone(), producer);
                    let mut reader = StreamReader::new(&mut access, producer)?;
                    if let Some(id) = id {
                        reader.set_host_end_id(&mut access, id)?;
                    }
                    Ok((reader, outcome))
                } else {
                    let endpoint = stream
                        .take_host_endpoint::<LiveStreamEndpoint>()
                        .map_err(wasmtime::Error::msg)?;
                    let interrupt = access.get().create_interrupt_signal();
                    let disposable_tool = access.get().tool_frontends.is_some();
                    let (producer, outcome) =
                        LiveInputProducer::new(&mut access, endpoint, interrupt, disposable_tool)?;
                    Ok((StreamReader::new(&mut access, producer)?, outcome))
                }
            })
            .map_err(|error| anyhow::anyhow!(error.to_string()))
    }

    async fn drop(
        accessor: &Accessor<T, Self>,
        rep: Resource<SchemaValueStreamHandleRep>,
    ) -> anyhow::Result<()> {
        accessor.with(|mut access| -> anyhow::Result<()> {
            let ctx = access.get();
            let drop_event_sink = ctx
                .state
                .dropped_call_event_sender()
                .expect("dropped-call event sender is always available");
            let runtime_teardown = ctx.stream_runtime_teardown_probe();
            dispose_stream_handle(ctx.table(), rep, drop_event_sink, runtime_teardown)
                .map_err(|error| anyhow::anyhow!(error.to_string()))
        })?;
        Ok(())
    }
}

impl<Ctx: WorkerCtx> Host for DurableWorkerCtx<Ctx> {}

impl<T: WorkerCtx, Ctx: WorkerCtx> HostWithStore<T> for CoreTypesHost<Ctx> {
    async fn parse_uuid(
        _access: Access<'_, T, Self>,
        uuid: String,
    ) -> anyhow::Result<Result<Uuid, String>> {
        Ok(uuid::Uuid::parse_str(&uuid)
            .map(Into::into)
            .map_err(|error| error.to_string()))
    }

    async fn uuid_to_string(_access: Access<'_, T, Self>, uuid: Uuid) -> anyhow::Result<String> {
        let uuid: uuid::Uuid = uuid.into();
        Ok(uuid.to_string())
    }
}

/// The recipe of the schema value stream handles. A handle wraps the live host endpoint of a
/// stream inside a schema value, such as the stdin of an invocation or a projected tool output.
/// Replay rebuilds the endpoint only by delivering the value that carries the stream again, so a
/// held handle declines the capture.
pub(crate) fn add_recipes<Ctx: WorkerCtx>(
    recipes: &mut Vec<Box<dyn crate::durable_host::runtime_image::recipes::Recipe<Ctx>>>,
) {
    recipes.push(Box::new(
        crate::durable_host::runtime_image::recipes::Declining::<SchemaValueStreamHandleRep> {
            name: "golem:core/types.schema-value-stream",
            reason: "a schema value stream handle wraps a live host endpoint, which replay \
                     rebuilds only by delivering the value that carries the stream again",
            _type: PhantomData,
        },
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::durable_host::stream_bus::LiveStreamEventPayload;
    use golem_common::base_model::durable_stream::{
        StreamError, StreamTerminal, StreamTerminalAuthor,
    };
    use golem_schema::schema::metadata::MetadataEnvelope;
    use golem_schema::schema::schema_type::NamedFieldType;
    use golem_schema::schema::tool::compatibility::{ProjectionNode, RecordFieldProjection};
    use golem_schema::schema::{SchemaGraph, SchemaType, SchemaValue};
    use test_r::{test, timeout};

    fn reordered_record_plan() -> ProjectionPlan {
        let source = SchemaType::record(vec![
            NamedFieldType {
                name: "a".into(),
                body: SchemaType::u64(),
                metadata: MetadataEnvelope::default(),
            },
            NamedFieldType {
                name: "b".into(),
                body: SchemaType::string(),
                metadata: MetadataEnvelope::default(),
            },
        ]);
        let target = SchemaType::record(vec![
            NamedFieldType {
                name: "b".into(),
                body: SchemaType::string(),
                metadata: MetadataEnvelope::default(),
            },
            NamedFieldType {
                name: "a".into(),
                body: SchemaType::u64(),
                metadata: MetadataEnvelope::default(),
            },
        ]);
        ProjectionPlan {
            source_schema: SchemaGraph::anonymous(source),
            target_schema: SchemaGraph::anonymous(target),
            nodes: vec![
                ProjectionNode::Record {
                    fields: vec![
                        RecordFieldProjection {
                            target_name: "b".into(),
                            source_index: Some(1),
                            plan: Some(1),
                            default: None,
                        },
                        RecordFieldProjection {
                            target_name: "a".into(),
                            source_index: Some(0),
                            plan: Some(1),
                            default: None,
                        },
                    ],
                    discard: vec![],
                },
                ProjectionNode::Identity,
            ],
            root: 0,
        }
    }

    #[test]
    #[timeout("5s")]
    async fn projected_quiet_demand_observes_stop_without_relay_terminal() {
        let (publisher, endpoint) = relay_stream_pair(1).unwrap();
        let mut projection = ExecutorProjectionStreams::for_test(1);
        let target = projection
            .project_stream(
                SchemaValueStream::from_host_endpoint(endpoint),
                Some(reordered_record_plan()),
            )
            .unwrap()
            .take_host_endpoint::<LiveStreamEndpoint>()
            .unwrap();
        let lifecycle = target.lifecycle();
        let mut subscriber = target.activate();
        publisher
            .publish_item(SchemaValue::Record {
                fields: vec![SchemaValue::U64(7), SchemaValue::String("seven".into())],
            })
            .await
            .unwrap();
        assert!(
            matches!(subscriber.recv().await.unwrap().payload, LiveStreamEventPayload::Item(SchemaValue::Record { fields }) if fields == vec![SchemaValue::String("seven".into()), SchemaValue::U64(7)])
        );
        let (stop, signal) = tokio::sync::oneshot::channel();
        let kind =
            golem_common::model::InterruptKind::Suspend(golem_common::model::Timestamp::now_utc());
        let cancelled = {
            let lifecycle = lifecycle.clone();
            async move { lifecycle.cancelled().await }
        };
        // The relay keeps its own lifecycle; only the downstream live frontend demand stops.
        let mut receive = Box::pin(crate::durable_host::stream_transport::receive_input_event(
            subscriber,
            tokio_util::sync::CancellationToken::new(),
            Box::pin(async move { signal.await.unwrap() }),
        ));
        use std::future::Future;
        let mut cx = std::task::Context::from_waker(futures::task::noop_waker_ref());
        assert!(receive.as_mut().poll(&mut cx).is_pending());
        stop.send(kind).unwrap();
        let (mut subscriber, _signal, result) = receive.await;
        assert_eq!(result.unwrap_err(), kind);
        assert!(!lifecycle.is_aborted());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), subscriber.recv())
                .await
                .is_err()
        );
        drop(subscriber);
        tokio::time::timeout(std::time::Duration::from_secs(1), cancelled)
            .await
            .unwrap();
    }

    #[test]
    #[timeout("2s")]
    async fn relay_maps_items() {
        let (source_publisher, source_endpoint) = relay_stream_pair(2).unwrap();
        let source = SchemaValueStream::from_host_endpoint(source_endpoint);
        let mut streams = ExecutorProjectionStreams::for_test(2);
        let target = streams
            .project_stream(source, Some(reordered_record_plan()))
            .unwrap();
        let target = target.take_host_endpoint::<LiveStreamEndpoint>().unwrap();
        let mut target = target.activate();

        source_publisher
            .publish_item(SchemaValue::Record {
                fields: vec![SchemaValue::U64(7), SchemaValue::String("seven".into())],
            })
            .await
            .unwrap();
        source_publisher.publish_end().await.unwrap();

        assert!(
            matches!(target.recv().await.unwrap().payload, LiveStreamEventPayload::Item(
            SchemaValue::Record { fields }
        ) if fields == vec![SchemaValue::String("seven".into()), SchemaValue::U64(7)])
        );
        assert!(matches!(
            target.recv().await.unwrap().payload,
            LiveStreamEventPayload::Terminal {
                authored_by: StreamTerminalAuthor::Guest,
                terminal: StreamTerminal::Finished,
            }
        ));
    }

    #[test]
    #[timeout("5s")]
    async fn relay_preserves_typed_terminal_and_author() {
        for terminal in [
            StreamTerminal::Finished,
            StreamTerminal::Failed(StreamError::Interrupted("source stopped".into())),
            StreamTerminal::Failed(StreamError::Trapped("trap".into())),
            StreamTerminal::Failed(StreamError::Cancelled),
            StreamTerminal::Failed(StreamError::Abandoned),
            StreamTerminal::Failed(StreamError::ResourceExhausted("memory".into())),
            StreamTerminal::ConsumerCancelled {
                details: Some("reader stopped".into()),
            },
        ] {
            for authored_by in [
                StreamTerminalAuthor::Guest,
                StreamTerminalAuthor::Host,
                StreamTerminalAuthor::Protocol,
            ] {
                let (publisher, endpoint) = relay_stream_pair(1).unwrap();
                let mut streams = ExecutorProjectionStreams::for_test(1);
                let mut target = streams
                    .project_stream(
                        SchemaValueStream::from_host_endpoint(endpoint),
                        Some(reordered_record_plan()),
                    )
                    .unwrap()
                    .take_host_endpoint::<LiveStreamEndpoint>()
                    .unwrap()
                    .activate();
                publisher
                    .publish_terminal(authored_by, terminal.clone())
                    .await
                    .unwrap();
                assert_eq!(
                    target.recv().await.unwrap().payload,
                    LiveStreamEventPayload::Terminal {
                        authored_by,
                        terminal: terminal.clone(),
                    }
                );
            }
        }
    }

    #[test]
    #[timeout("2s")]
    async fn dropping_unread_projection_target_cancels_source() {
        let (source_publisher, source_endpoint) = relay_stream_pair(1).unwrap();
        let source_lifecycle = source_endpoint.lifecycle();
        let mut streams = ExecutorProjectionStreams::for_test(1);
        let target = streams
            .project_stream(
                SchemaValueStream::from_host_endpoint(source_endpoint),
                Some(reordered_record_plan()),
            )
            .unwrap();
        drop(target.take_host_endpoint::<LiveStreamEndpoint>().unwrap());
        source_lifecycle.cancelled().await;
        assert!(
            source_publisher
                .publish_item(SchemaValue::Bool(true))
                .await
                .is_err()
        );
    }

    #[test]
    #[timeout("5s")]
    async fn relay_backpressure_and_source_abort_reach_downstream() {
        for buffered in [false, true] {
            let (publisher, endpoint) = relay_stream_pair(1).unwrap();
            let lifecycle = endpoint.lifecycle();
            let mut streams = ExecutorProjectionStreams::for_test(1);
            let target = streams
                .project_stream(
                    SchemaValueStream::from_host_endpoint(endpoint),
                    Some(reordered_record_plan()),
                )
                .unwrap()
                .take_host_endpoint::<LiveStreamEndpoint>()
                .unwrap();
            let target_lifecycle = target.lifecycle();
            let mut target = target.activate();
            if buffered {
                for i in 0..3 {
                    publisher
                        .publish_item(SchemaValue::Record {
                            fields: vec![SchemaValue::U64(i), SchemaValue::String(i.to_string())],
                        })
                        .await
                        .unwrap();
                }
                // One target item, one relay item, and one source item fill capacity.
                assert!(
                    tokio::time::timeout(
                        std::time::Duration::from_millis(50),
                        publisher.publish_item(SchemaValue::Record {
                            fields: vec![SchemaValue::U64(3), SchemaValue::String("3".into())],
                        }),
                    )
                    .await
                    .is_err()
                );
                assert!(matches!(
                    target.recv().await.unwrap().payload,
                    LiveStreamEventPayload::Item(SchemaValue::Record { fields })
                        if fields == vec![SchemaValue::String("0".into()), SchemaValue::U64(0)]
                ));
            }
            lifecycle.abort();
            target_lifecycle.cancelled().await;
            assert!(target_lifecycle.is_aborted());
        }
    }

    #[test]
    #[timeout("5s")]
    async fn relay_abort_takes_priority_over_buffered_terminal() {
        let (publisher, endpoint) = relay_stream_pair(1).unwrap();
        publisher
            .publish_error("buffered failure".into())
            .await
            .unwrap();
        endpoint.lifecycle().abort();
        drop(publisher);
        let mut streams = ExecutorProjectionStreams::for_test(1);
        let target = streams
            .project_stream(
                SchemaValueStream::from_host_endpoint(endpoint),
                Some(reordered_record_plan()),
            )
            .unwrap()
            .take_host_endpoint::<LiveStreamEndpoint>()
            .unwrap();
        let lifecycle = target.lifecycle();
        let mut target = target.activate();
        lifecycle.cancelled().await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), target.recv(),)
                .await
                .is_err()
        );
    }

    #[test]
    #[timeout("5s")]
    async fn relay_errors_terminate_and_cancel_upstream() {
        for invalid_item in [false, true] {
            let (publisher, endpoint) = relay_stream_pair(1).unwrap();
            let lifecycle = endpoint.lifecycle();
            let mut streams = ExecutorProjectionStreams::for_test(1);
            let mut target = streams
                .project_stream(
                    SchemaValueStream::from_host_endpoint(endpoint),
                    Some(reordered_record_plan()),
                )
                .unwrap()
                .take_host_endpoint::<LiveStreamEndpoint>()
                .unwrap()
                .activate();
            if invalid_item {
                publisher
                    .publish_item(SchemaValue::Bool(true))
                    .await
                    .unwrap();
            } else {
                publisher
                    .publish_error("upstream failure".into())
                    .await
                    .unwrap();
            }
            let LiveStreamEventPayload::Terminal {
                authored_by,
                terminal: StreamTerminal::Failed(error),
            } = target.recv().await.unwrap().payload
            else {
                panic!("expected error terminal");
            };
            if invalid_item {
                assert_eq!(authored_by, StreamTerminalAuthor::Protocol);
                let StreamError::Interrupted(error) = error else {
                    panic!("projection rejection must be a protocol interruption");
                };
                assert!(error.contains("projection failed"));
                lifecycle.cancelled().await;
            } else {
                assert_eq!(authored_by, StreamTerminalAuthor::Host);
                assert_eq!(error, StreamError::Trapped("upstream failure".into()));
            }
        }
    }
}

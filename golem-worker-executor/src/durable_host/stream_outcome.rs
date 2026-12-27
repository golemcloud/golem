// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::durability::DurabilityHost;
use crate::durable_host::durable_session::OpenOutput;
use crate::durable_host::stream_bus::{LiveStreamPublishError, LiveStreamPublisher};
use crate::durable_host::stream_transport::SourceLifecycle;
use crate::worker::tasks::{
    JoinedChildren, NativeReconstructionMonitor, NativeReconstructionSpawner,
    NativeReconstructionTasks, WorkerTasks,
};
use crate::workerctx::WorkerCtx;
use futures::FutureExt;
use golem_common::model::durable_stream::{
    StreamError, StreamTerminal, StreamTerminalAuthor, StreamTerminalOrigin,
};
use golem_schema::schema::SchemaValue;
use golem_schema::schema::wit::{decode_typed, encode_typed, wire};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use wasmtime::StoreContextMut;
use wasmtime::component::{FutureConsumer, Source};

pub(crate) fn encode_outcome(terminal: &StreamTerminal) -> wasmtime::Result<wire::StreamOutcome> {
    Ok(match terminal {
        StreamTerminal::Finished => Ok(()),
        StreamTerminal::Failed(error) => Err(match error {
            StreamError::Failed(value) => wire::StreamError::Failed(
                encode_typed(value).map_err(|error| wasmtime::Error::msg(error.to_string()))?,
            ),
            StreamError::Trapped(details) => wire::StreamError::Trapped(details.clone()),
            StreamError::Cancelled => wire::StreamError::Cancelled,
            StreamError::Abandoned => wire::StreamError::Abandoned,
            StreamError::Interrupted(details) => wire::StreamError::Interrupted(details.clone()),
            StreamError::ResourceExhausted(details) => {
                wire::StreamError::ResourceExhausted(details.clone())
            }
        }),
        StreamTerminal::ConsumerCancelled { .. } => {
            return Err(wasmtime::Error::msg(
                "consumer cancellation is not a producer outcome",
            ));
        }
    })
}

pub(crate) fn supervise_schema_outputs<T: Send + 'static>(
    store: &mut impl wasmtime::AsContextMut<Data = T>,
    outputs: NativeReconstructionMonitor,
    runtime: Option<Arc<crate::worker::suspension::RuntimeStore>>,
    stop: CancellationToken,
) -> wasmtime::Result<()> {
    store.as_context_mut().spawn(async move |accessor| {
        // The supervisor only observes work already accounted by the native drains.
        if let (Some(runtime), Some(activity)) = (&runtime, accessor.runtime_activity()) {
            runtime.certify_root(activity);
        }
        tokio::select! {
            biased;
            _ = stop.cancelled() => Ok(()),
            error = outputs.wait_for_failure() => {
                Err(wasmtime::Error::from_anyhow(error.into()))
            }
        }
    })?;
    Ok(())
}

pub(crate) async fn drain_schema_outputs<Ctx: WorkerCtx>(
    accessor: &wasmtime::component::Accessor<Ctx>,
) -> Result<(), WorkerExecutorError> {
    let (outputs, interrupt, runtime) = accessor.with(|mut access| {
        let ctx = access.get().durable_ctx_mut();
        Ok::<_, WorkerExecutorError>((
            ctx.schema_output_drain_monitor()?,
            ctx.create_interrupt_signal(),
            ctx.runtime_suspension.clone(),
        ))
    })?;
    let (sender, result) = oneshot::channel();
    // Native drainage must be a scheduler-owned task. An external wait in the root
    // alone looks deadlocked once all guest and Store tasks have exited.
    accessor
        .spawn(async move |accessor| {
            if let (Some(runtime), Some(activity)) = (&runtime, accessor.runtime_activity()) {
                runtime.certify_root(activity);
            }
            let _ = sender.send(outputs.drain_interruptibly(interrupt).await);
            Ok(())
        })
        .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
    result.await.map_err(|_| {
        WorkerExecutorError::runtime("schema output drainage ended without a result")
    })?
}

/// Every schema producer a Store registered. Each invocation's producers settle with its own
/// work ([`InvocationProducers`]); a normal release preserves their local readers. Teardown
/// revokes the publications of all of them, also those of producers whose invocation already
/// settled and released them.
pub(crate) struct ProducerOutcomeScope {
    registered: Vec<Weak<ProducerOutcome>>,
    tasks: WorkerTasks,
}

/// The schema producers of one invocation's code. They settle when the invocation's own work
/// ended, and a later invocation neither waits for nor replaces their outcome.
#[derive(Clone)]
pub struct InvocationProducers {
    producers: Vec<Arc<ProducerOutcome>>,
    projection_trap: watch::Sender<Option<String>>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SelectedProducerOutcome {
    pub authored_by: StreamTerminalAuthor,
    pub origin: StreamTerminalOrigin,
    pub terminal: StreamTerminal,
}

pub struct ProducerOutcome {
    selected: watch::Sender<Option<SelectedProducerOutcome>>,
    settled: CancellationToken,
    publication: Mutex<Option<ProducerPublication>>,
    tasks: WorkerTasks,
    output: Arc<OpenOutput>,
}

struct ProducerPublication {
    publisher: LiveStreamPublisher<SchemaValue>,
    sender: mpsc::UnboundedSender<ProducerPublicationCommand>,
    closed: bool,
    tasks: JoinedChildren<Result<(), LiveStreamPublishError>>,
    lifecycle: Arc<SourceLifecycle>,
}

impl Drop for ProducerPublication {
    fn drop(&mut self) {
        if !self.tasks.is_empty() {
            self.lifecycle.abort();
        }
    }
}

enum ProducerPublicationCommand {
    Item(
        Pin<Box<dyn Future<Output = Result<u64, LiveStreamPublishError>> + Send>>,
        oneshot::Sender<Result<u64, LiveStreamPublishError>>,
    ),
    Close,
}

impl Drop for ProducerOutcomeScope {
    fn drop(&mut self) {
        self.revoke();
    }
}

impl Default for ProducerOutcomeScope {
    fn default() -> Self {
        Self::new(WorkerTasks::default())
    }
}

impl ProducerOutcomeScope {
    pub(crate) fn revoke(&self) {
        for producer in self.registered.iter().filter_map(Weak::upgrade) {
            if let Some(publication) = producer.publication.lock().unwrap().take() {
                drop(publication);
            }
        }
    }

    pub(crate) fn new(tasks: WorkerTasks) -> Self {
        Self {
            registered: Vec::new(),
            tasks,
        }
    }

    fn tasks(&self) -> &WorkerTasks {
        &self.tasks
    }

    /// Registers a producer of the invocation whose producers are `body`.
    pub fn register(&mut self, body: &mut InvocationProducers) -> Arc<ProducerOutcome> {
        let producer = Arc::new(ProducerOutcome {
            selected: watch::channel(None).0,
            settled: CancellationToken::new(),
            publication: Mutex::new(None),
            tasks: self.tasks.clone(),
            output: Arc::default(),
        });
        self.registered
            .retain(|producer| producer.strong_count() != 0);
        self.registered.push(Arc::downgrade(&producer));
        body.producers.push(producer.clone());
        producer
    }
}

/// The schema stream state of one invocation: the producers its code registered, and the owner
/// of the tasks that write the streams of its result to the oplog. The Store keeps that owner
/// until its tasks ended and no invocation refers to it, or until teardown stops them.
#[derive(Clone, Default)]
pub struct InvocationStreams {
    producers: InvocationProducers,
    outputs: Weak<NativeReconstructionTasks>,
}

impl InvocationStreams {
    pub fn outputs_idle(&self) -> bool {
        self.outputs.upgrade().is_none_or(|tasks| tasks.is_idle())
    }

    /// Keeps `agent_level`'s producers, those of agent-level work, when the state of a closed
    /// invocation becomes the agent-level state: they keep their projections' trap channel, and
    /// the closed invocation's producers that did not settle join them.
    pub fn keep_agent_level_producers(&mut self, agent_level: InvocationStreams) {
        let closed = std::mem::replace(&mut self.producers, agent_level.producers);
        self.producers.producers.extend(closed.producers);
    }

    /// Whether the invocation has no stream state.
    pub fn is_empty(&self) -> bool {
        self.producers.producers.is_empty() && self.outputs_idle()
    }

    pub fn producers(&self) -> &InvocationProducers {
        &self.producers
    }

    /// The streams that the code of an agent's invocation writes. Fails when the task that writes
    /// them to the oplog failed.
    ///
    /// The tasks of an invocation in the Store of an agent only write its own result: they start
    /// when its method returned (`prepare_materialization`) or when a restored result continues
    /// (`RestoredResult::start`). A tool runs in a Store of its own, so the tasks that write the
    /// streams of a tool's result belong to the context of that Store.
    pub(crate) fn result_outputs(&self) -> Result<Vec<Arc<OpenOutput>>, &'static str> {
        if let Some(outputs) = self.outputs.upgrade()
            && outputs
                .monitor()
                .wait_for_failure()
                .now_or_never()
                .is_some()
        {
            return Err("failed to write a stream of its result");
        }
        Ok(self
            .producers
            .producers
            .iter()
            .map(|producer| producer.output.clone())
            .collect())
    }

    pub fn producers_mut(&mut self) -> &mut InvocationProducers {
        &mut self.producers
    }
}

impl Default for InvocationProducers {
    fn default() -> Self {
        Self {
            producers: Vec::new(),
            projection_trap: watch::channel(None).0,
        }
    }
}

impl InvocationProducers {
    pub fn projection_trap(&self) -> watch::Receiver<Option<String>> {
        self.projection_trap.subscribe()
    }

    /// Called only after the producing body's guest tasks and local tail work settle.
    pub fn settle(&mut self, result: Result<(), String>) {
        if let Err(details) = &result {
            self.projection_trap.send_replace(Some(details.clone()));
        }
        // Projections retained by an earlier body cannot inherit a later body's trap.
        self.projection_trap = watch::channel(None).0;
        for producer in &self.producers {
            producer.select(SelectedProducerOutcome {
                authored_by: StreamTerminalAuthor::Host,
                origin: StreamTerminalOrigin::Control,
                terminal: StreamTerminal::Failed(match &result {
                    Ok(()) => StreamError::Abandoned,
                    Err(details) => StreamError::Trapped(details.clone()),
                }),
            });
            producer.close_items();
            producer.settled.cancel();
        }
    }

    /// Adds the producers that a runtime image continues.
    pub(crate) fn adopt(&mut self, restored: InvocationProducers) {
        self.producers.extend(restored.producers);
    }

    /// End the body without waiting for future local-reader demand.
    pub fn release(&mut self) {
        for producer in self.producers.drain(..) {
            assert!(
                producer.settled.is_cancelled(),
                "schema producer body has not settled"
            );
        }
    }

    #[cfg(test)]
    async fn finish_publications(&mut self) -> Result<(), String> {
        while let Some(producer) = self.producers.pop() {
            let publication = producer.publication.lock().unwrap().take();
            if let Some(mut publication) = publication {
                publication
                    .tasks
                    .join_next()
                    .await
                    .expect("schema publication task")
                    .map_err(|error| format!("schema stream publication task failed: {error}"))?
                    .map_err(|error| format!("schema stream publication failed: {error:?}"))?;
            }
        }
        Ok(())
    }
}

impl ProducerOutcome {
    /// The state of the stream for a runtime image.
    pub(crate) fn output(&self) -> &Arc<OpenOutput> {
        &self.output
    }

    pub(crate) fn bind_publication(
        &self,
        publisher: LiveStreamPublisher<SchemaValue>,
        lifecycle: Arc<SourceLifecycle>,
    ) {
        let mut publication = self.publication.lock().unwrap();
        assert!(publication.is_none(), "schema producer is already bound");
        let (sender, mut commands) = mpsc::unbounded_channel();
        let mut selected = self.selected.subscribe();
        let task_lifecycle = lifecycle.clone();
        let task_publisher = publisher.clone();
        let mut tasks = self.tasks.children();
        tasks.spawn(async move {
            let publish = async {
                while let Some(command) = commands.recv().await {
                    match command {
                        ProducerPublicationCommand::Item(publish, receipt) => {
                            let result = publish.await;
                            let _ = receipt.send(result);
                            match result {
                                Ok(_) => {}
                                Err(LiveStreamPublishError::Closed) => return Ok(()),
                                Err(error) => return Err(error),
                            }
                        }
                        ProducerPublicationCommand::Close => {
                            let outcome = loop {
                                if let Some(outcome) = selected.borrow_and_update().clone() {
                                    break outcome;
                                }
                                if selected.changed().await.is_err() {
                                    return Ok(());
                                }
                            };
                            match task_publisher
                                .publish_terminal_with_origin(
                                    outcome.authored_by,
                                    outcome.origin,
                                    outcome.terminal,
                                )
                                .await
                            {
                                Ok(_) | Err(LiveStreamPublishError::Closed) => return Ok(()),
                                Err(error) => return Err(error),
                            }
                        }
                    }
                }
                Ok(())
            };
            let result = tokio::select! {
                biased;
                _ = task_lifecycle.cancelled() => Ok(()),
                result = publish => result,
            };
            task_lifecycle.finish();
            result
        });
        *publication = Some(ProducerPublication {
            publisher,
            sender,
            closed: false,
            tasks,
            lifecycle,
        });
    }

    /// Ownership transfers before returning the receipt, independently of Store polling.
    /// The single bound consumer waits for each receipt before submitting another item.
    pub(crate) fn publish_item(
        &self,
        value: SchemaValue,
    ) -> oneshot::Receiver<Result<u64, LiveStreamPublishError>> {
        let (receipt, completion) = oneshot::channel();
        let publication = self.publication.lock().unwrap();
        let publication = publication.as_ref().expect("bound schema stream publisher");
        if !publication.closed {
            let publisher = publication.publisher.clone();
            let mut publish: Pin<
                Box<dyn Future<Output = Result<u64, LiveStreamPublishError>> + Send>,
            > = Box::pin(async move { publisher.publish_item(value).await });
            // Keep ready writes synchronous. A blocked write transfers to the native
            // owner before returning, so losing the Store cannot lose an accepted item.
            let publish = match publish
                .as_mut()
                .poll(&mut Context::from_waker(futures::task::noop_waker_ref()))
            {
                Poll::Ready(Ok(offset)) => {
                    let _ = receipt.send(Ok(offset));
                    return completion;
                }
                Poll::Ready(Err(error)) => Box::pin(std::future::ready(Err(error))),
                Poll::Pending => publish,
            };
            let _ = publication
                .sender
                .send(ProducerPublicationCommand::Item(publish, receipt));
        }
        completion
    }

    pub(crate) fn close_items(&self) {
        if let Some(publication) = self.publication.lock().unwrap().as_mut()
            && !publication.closed
        {
            publication.closed = true;
            let _ = publication.sender.send(ProducerPublicationCommand::Close);
        }
    }

    fn select(&self, outcome: SelectedProducerOutcome) {
        self.selected.send_if_modified(|selected| {
            if selected.is_some() {
                return false;
            }
            *selected = Some(outcome);
            true
        });
    }

    #[cfg(test)]
    async fn outcome(&self) -> SelectedProducerOutcome {
        let mut selected = self.selected.subscribe();
        loop {
            if let Some(outcome) = selected.borrow_and_update().clone() {
                return outcome;
            }
            // The sender is owned by self and cannot disappear during this borrow.
            selected.changed().await.expect("producer outcome sender");
        }
    }

    #[cfg(test)]
    fn settled(&self) -> CancellationToken {
        self.settled.clone()
    }

    pub(crate) fn consumer(self: &Arc<Self>) -> ProducerOutcomeConsumer {
        ProducerOutcomeConsumer(self.clone())
    }
}

pub(crate) struct ProducerOutcomeConsumer(Arc<ProducerOutcome>);

impl<D: Send + 'static> FutureConsumer<D> for ProducerOutcomeConsumer {
    type Item = Option<wire::StreamOutcome>;

    fn poll_consume(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        mut store: StoreContextMut<D>,
        mut source: Source<'_, Self::Item>,
        finish: bool,
    ) -> Poll<wasmtime::Result<()>> {
        if finish {
            return Poll::Ready(Ok(()));
        }
        let mut value = None;
        source.read(&mut store, &mut value)?;
        if let Some(Some(value)) = value {
            let terminal = match value {
                Ok(()) => StreamTerminal::Finished,
                Err(wire::StreamError::Failed(value)) => StreamTerminal::Failed(
                    StreamError::Failed(Box::new(decode_typed(&value).map_err(|error| {
                        wasmtime::Error::from(wasmtime::Trap::UnreachableCodeReached)
                            .context(format!("invalid producer stream error: {error}"))
                    })?)),
                ),
                Err(_) => {
                    return Poll::Ready(Err(wasmtime::Error::from(
                        wasmtime::Trap::UnreachableCodeReached,
                    )
                    .context("producer supplied a host-only stream outcome")));
                }
            };
            self.0.output.outcome_given();
            self.0.select(SelectedProducerOutcome {
                authored_by: StreamTerminalAuthor::Guest,
                origin: StreamTerminalOrigin::Source,
                terminal,
            });
        }
        // None is absence, not success or abandonment. The scope owns settlement.
        Poll::Ready(Ok(()))
    }
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    /// Registers a schema producer of the invocation the calling code belongs to.
    pub fn register_schema_producer(&mut self) -> Arc<ProducerOutcome> {
        let body = self
            .state
            .invocation_state_mut()
            .streams_mut()
            .producers_mut();
        self.schema_producers.register(body)
    }

    /// Settles the schema producers of the invocation the loop acts on.
    pub(crate) fn settle_schema_producers(&mut self, result: Result<(), String>) {
        self.state.invocations.settle_producers(result);
    }

    pub(crate) fn schema_output_spawner(
        &mut self,
    ) -> Result<NativeReconstructionSpawner, WorkerExecutorError> {
        Ok(self.schema_outputs()?.spawner())
    }

    pub(crate) fn schema_output_drain_monitor(
        &mut self,
    ) -> Result<NativeReconstructionMonitor, WorkerExecutorError> {
        Ok(self.schema_outputs()?.monitor())
    }

    /// The first failure of a schema output task of the invocation the calling code belongs to.
    pub fn schema_output_failure(
        &self,
    ) -> Result<Option<WorkerExecutorError>, WorkerExecutorError> {
        if self.schema_output_tasks.lock().unwrap().is_none() {
            return Err(WorkerExecutorError::runtime(
                "schema output task owner is closed",
            ));
        }
        Ok(self
            .state
            .invocation_state()
            .streams()
            .outputs
            .upgrade()
            .and_then(|outputs| outputs.monitor().wait_for_failure().now_or_never()))
    }

    /// The owner of the schema output tasks of the invocation the calling code belongs to,
    /// created at its first use.
    fn schema_outputs(&mut self) -> Result<Arc<NativeReconstructionTasks>, WorkerExecutorError> {
        let closed = || WorkerExecutorError::runtime("schema output task owner is closed");
        let streams = self.state.invocation_state_mut().streams_mut();
        let mut owners = self.schema_output_tasks.lock().unwrap();
        let owners = owners.as_mut().ok_or_else(closed)?;
        if let Some(outputs) = streams.outputs.upgrade() {
            return Ok(outputs);
        }
        owners.retain(|owner| Arc::weak_count(owner) != 0 || !owner.is_idle());
        let outputs = Arc::new(NativeReconstructionTasks::new(
            self.schema_producers.tasks(),
        )?);
        streams.outputs = Arc::downgrade(&outputs);
        owners.push(outputs.clone());
        Ok(outputs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::durable_host::attribution::InvocationKey;
    use crate::durable_host::execution_state::Invocations;
    use test_r::{test, timeout};
    use wasmtime::AsContextMut;
    use wasmtime::component::FutureReader;

    #[test]
    #[timeout("30s")]
    async fn released_local_stream_retains_its_body_outcome_without_vetoing_suspension() {
        use crate::durable_host::stream_bus::LiveStreamEventPayload;
        use crate::durable_host::stream_transport::{
            LiveStreamEndpoint, OutputStart, accounted_output_stream_pair,
        };
        use crate::worker::suspension::OwnerSuspension;
        use crate::worker::suspension::tests::{blocked_timer, eligible_now};

        for activate_first in [false, true] {
            let owner = OwnerSuspension::new();
            let (runtime, _, _timer) = blocked_timer(
                &owner,
                std::time::Instant::now() + std::time::Duration::from_secs(60),
            );
            let tasks = WorkerTasks::default();
            let mut scope = ProducerOutcomeScope::new(tasks.clone());
            let mut scope_body = InvocationProducers::default();
            let producer = scope.register(&mut scope_body);
            let weak = Arc::downgrade(&producer);
            let (consumer, stream) = accounted_output_stream_pair(
                OutputStart::default(),
                1,
                Arc::new(|| false),
                Some(runtime.source()),
                Box::pin(std::future::pending()),
                Some(producer.clone()),
            )
            .unwrap();
            let mut endpoint = Some(stream.take_host_endpoint::<LiveStreamEndpoint>().unwrap());
            let mut source = activate_first.then(|| endpoint.take().unwrap().activate());
            let first = producer.publish_item(SchemaValue::U8(7));
            let pending = if activate_first {
                first.await.unwrap().unwrap();
                producer.publish_item(SchemaValue::U8(19))
            } else {
                first
            };
            scope_body.settle(Ok(()));
            scope_body.release();
            drop(consumer);
            drop(producer);
            // A later body must neither wait for nor replace this local stream's outcome.
            scope.register(&mut scope_body);
            scope_body.settle(Err("later body trap".into()));
            scope_body.release();
            assert!(eligible_now(&owner), "native delivery is not durable work");
            assert!(weak.upgrade().is_some(), "the reader retains the producer");
            let mut source = source
                .take()
                .unwrap_or_else(|| endpoint.take().unwrap().activate());
            let event = source.recv().await.unwrap();
            assert_eq!(
                event.payload,
                LiveStreamEventPayload::Item(SchemaValue::U8(7))
            );
            if activate_first {
                let event = source.recv().await.unwrap();
                assert_eq!(
                    event.payload,
                    LiveStreamEventPayload::Item(SchemaValue::U8(19))
                );
            }
            pending.await.unwrap().unwrap();
            let event = source.recv().await.unwrap();
            assert_eq!(event.terminal_origin, Some(StreamTerminalOrigin::Control));
            assert_eq!(
                event.payload,
                LiveStreamEventPayload::Terminal {
                    authored_by: StreamTerminalAuthor::Host,
                    terminal: StreamTerminal::Failed(StreamError::Abandoned),
                }
            );
            drop(source);
            tasks.stop_roots_and_wait().await;
            assert!(
                weak.upgrade().is_none(),
                "reader ownership must not form a cycle"
            );
        }
    }

    #[test]
    #[timeout("30s")]
    async fn runtime_loss_revokes_released_local_publication_without_replacing_its_outcome() {
        use crate::durable_host::stream_bus::LiveStreamEventPayload;
        use crate::durable_host::stream_transport::{
            LiveStreamEndpoint, OutputStart, accounted_output_stream_pair,
        };

        let tasks = WorkerTasks::default();
        let mut scope = ProducerOutcomeScope::new(tasks.clone());
        let mut scope_body = InvocationProducers::default();
        let producer = scope.register(&mut scope_body);
        let (consumer, stream) = accounted_output_stream_pair(
            OutputStart::default(),
            1,
            Arc::new(|| false),
            None,
            Box::pin(std::future::pending()),
            Some(producer.clone()),
        )
        .unwrap();
        let endpoint = stream.take_host_endpoint::<LiveStreamEndpoint>().unwrap();
        let lifecycle = endpoint.lifecycle();
        let mut source = endpoint.activate();
        producer
            .publish_item(SchemaValue::U8(13))
            .await
            .unwrap()
            .unwrap();
        let pending = producer.publish_item(SchemaValue::U8(31));
        scope_body.settle(Ok(()));
        scope_body.release();
        let selected = producer.outcome().await;
        drop(scope);
        tasks.stop_roots_and_wait().await;
        assert!(pending.await.is_err());
        assert!(lifecycle.is_aborted());
        assert_eq!(producer.outcome().await, selected);
        assert_eq!(
            source.recv().await.unwrap().payload,
            LiveStreamEventPayload::Item(SchemaValue::U8(13))
        );
        assert!(
            futures::poll!(Box::pin(source.recv())).is_pending(),
            "runtime loss must not publish a terminal"
        );
        drop(consumer);
    }

    #[test]
    #[timeout("30s")]
    async fn publication_scope_loss_and_cancelled_join_abort_without_selecting_fallback() {
        use crate::durable_host::stream_transport::{
            LiveStreamEndpoint, OutputStart, accounted_output_stream_pair,
        };

        for cancel_join in [false, true] {
            let tasks = WorkerTasks::default();
            let mut scope = ProducerOutcomeScope::new(tasks.clone());
            let mut scope_body = InvocationProducers::default();
            let producer = scope.register(&mut scope_body);
            let (consumer, stream) = accounted_output_stream_pair(
                OutputStart::default(),
                1,
                Arc::new(|| false),
                None,
                Box::pin(std::future::pending()),
                Some(producer.clone()),
            )
            .unwrap();
            let endpoint = stream.take_host_endpoint::<LiveStreamEndpoint>().unwrap();
            let lifecycle = endpoint.lifecycle();
            let _source = endpoint.activate();
            producer
                .publish_item(SchemaValue::U8(13))
                .await
                .unwrap()
                .unwrap();
            let pending = producer.publish_item(SchemaValue::U8(31));
            if cancel_join {
                let mut finished = Box::pin(scope_body.finish_publications());
                assert!(futures::poll!(&mut finished).is_pending());
                drop(finished);
            } else {
                drop(scope);
            }
            tasks.stop_roots_and_wait().await;
            assert!(pending.await.is_err());
            assert!(lifecycle.is_aborted());
            assert!(futures::poll!(Box::pin(producer.outcome())).is_pending());
            assert!(!producer.settled().is_cancelled());
            drop(consumer);
        }
    }

    #[test]
    #[timeout("30s")]
    async fn closed_items_wait_for_outcome_and_reject_further_admission() {
        use crate::durable_host::stream_bus::LiveStreamEventPayload;
        use crate::durable_host::stream_transport::{
            LiveStreamEndpoint, OutputStart, accounted_output_stream_pair,
        };

        let mut scope = ProducerOutcomeScope::default();
        let mut scope_body = InvocationProducers::default();
        let producer = scope.register(&mut scope_body);
        let (_consumer, stream) = accounted_output_stream_pair(
            OutputStart::default(),
            1,
            Arc::new(|| false),
            None,
            Box::pin(std::future::pending()),
            Some(producer.clone()),
        )
        .unwrap();
        let endpoint = stream.take_host_endpoint::<LiveStreamEndpoint>().unwrap();
        let mut source = endpoint.activate();
        producer.close_items();
        assert!(producer.publish_item(SchemaValue::U8(43)).await.is_err());
        assert!(futures::poll!(Box::pin(source.recv())).is_pending());
        scope_body.settle(Ok(()));
        let event = source.recv().await.unwrap();
        assert_eq!(event.offset, 0);
        assert_eq!(event.terminal_origin, Some(StreamTerminalOrigin::Control));
        assert_eq!(
            event.payload,
            LiveStreamEventPayload::Terminal {
                authored_by: StreamTerminalAuthor::Host,
                terminal: StreamTerminal::Failed(StreamError::Abandoned),
            }
        );
        scope_body.finish_publications().await.unwrap();
    }

    #[test]
    #[timeout("30s")]
    async fn accepted_items_and_explicit_outcomes_survive_lost_store_receipts_and_later_trap() {
        use crate::durable_host::stream_bus::LiveStreamEventPayload;
        use crate::durable_host::stream_transport::{
            LiveStreamEndpoint, OutputStart, accounted_output_stream_pair,
        };
        use golem_schema::schema::{SchemaGraph, SchemaType, TypedSchemaValue};

        let failure = TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::string()),
            SchemaValue::String("declared failure".into()),
        );
        for explicit in 0..3 {
            let config = golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache();
            let engine = wasmtime::Engine::new(&config).unwrap();
            let mut store = wasmtime::Store::new(&engine, ());
            let mut scope = ProducerOutcomeScope::default();
            let mut scope_body = InvocationProducers::default();
            let producer = scope.register(&mut scope_body);
            let value = match explicit {
                0 => None,
                1 => Some(Ok(())),
                _ => Some(Err(wire::StreamError::Failed(
                    golem_schema::schema::wit::encode_typed(&failure).unwrap(),
                ))),
            };
            FutureReader::new(&mut store, async move { wasmtime::error::Ok(value) })
                .unwrap()
                .pipe(&mut store, producer.consumer())
                .unwrap();
            store
                .as_context_mut()
                .run_concurrent_and_settle(async |_| (), &mut |_| true)
                .await
                .unwrap();
            let (consumer, stream) = accounted_output_stream_pair(
                OutputStart::default(),
                1,
                Arc::new(|| false),
                None,
                Box::pin(std::future::pending()),
                Some(producer.clone()),
            )
            .unwrap();
            let endpoint = stream.take_host_endpoint::<LiveStreamEndpoint>().unwrap();
            let mut source = endpoint.activate();
            producer
                .publish_item(SchemaValue::U8(11))
                .await
                .unwrap()
                .unwrap();
            // Capacity is exhausted. The native lane must retain this accepted item even
            // when the Store-side observer and the source consumer disappear.
            drop(producer.publish_item(SchemaValue::U8(29)));
            drop(producer.publish_item(SchemaValue::U8(47)));
            drop(consumer);
            drop(store);
            scope_body.settle(Err("later trap".into()));
            let mut finished = Box::pin(scope_body.finish_publications());
            assert!(futures::poll!(&mut finished).is_pending());
            for (offset, value) in [(0, 11), (1, 29), (2, 47)] {
                let event = source.recv().await.unwrap();
                assert_eq!(event.offset, offset);
                assert_eq!(
                    event.payload,
                    LiveStreamEventPayload::Item(SchemaValue::U8(value))
                );
            }
            let event = source.recv().await.unwrap();
            assert_eq!(event.offset, 3);
            assert_eq!(
                event.payload,
                LiveStreamEventPayload::Terminal {
                    authored_by: if explicit == 0 {
                        StreamTerminalAuthor::Host
                    } else {
                        StreamTerminalAuthor::Guest
                    },
                    terminal: match explicit {
                        0 => StreamTerminal::Failed(StreamError::Trapped("later trap".into())),
                        1 => StreamTerminal::Finished,
                        _ => StreamTerminal::Failed(StreamError::Failed(Box::new(failure.clone()))),
                    },
                }
            );
            assert_eq!(
                event.terminal_origin,
                Some(if explicit == 0 {
                    StreamTerminalOrigin::Control
                } else {
                    StreamTerminalOrigin::Source
                })
            );
            finished.await.unwrap();
        }
    }

    #[test]
    #[timeout("30s")]
    async fn optional_producer_outcome_waits_for_settlement_and_preserves_explicit_outcomes() {
        use golem_schema::schema::{SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue};
        let failure = TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::string()),
            SchemaValue::String("typed producer failure".into()),
        );
        for explicit in 0..3 {
            for trapped in [false, true] {
                let config =
                    golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache();
                let engine = wasmtime::Engine::new(&config).unwrap();
                let mut store = wasmtime::Store::new(&engine, ());
                let mut scope = ProducerOutcomeScope::default();
                let mut scope_body = InvocationProducers::default();
                let producer = scope.register(&mut scope_body);
                let value = match explicit {
                    0 => None,
                    1 => Some(Ok(())),
                    _ => Some(Err(wire::StreamError::Failed(
                        golem_schema::schema::wit::encode_typed(&failure).unwrap(),
                    ))),
                };
                let future =
                    FutureReader::new(&mut store, async move { wasmtime::error::Ok(value) })
                        .unwrap();
                future.pipe(&mut store, producer.consumer()).unwrap();
                store
                    .as_context_mut()
                    .run_concurrent_and_settle(async |_accessor| (), &mut |_| true)
                    .await
                    .unwrap();
                let expected = match explicit {
                    1 => StreamTerminal::Finished,
                    2 => StreamTerminal::Failed(StreamError::Failed(Box::new(failure.clone()))),
                    _ if trapped => {
                        StreamTerminal::Failed(StreamError::Trapped("post-root trap".into()))
                    }
                    _ => StreamTerminal::Failed(StreamError::Abandoned),
                };
                if explicit != 0 {
                    assert_eq!(producer.outcome().await.terminal, expected);
                } else {
                    assert!(futures::poll!(Box::pin(producer.outcome())).is_pending());
                }
                assert!(!producer.settled().is_cancelled());
                scope_body.settle(if trapped {
                    Err("post-root trap".into())
                } else {
                    Ok(())
                });
                let selected = producer.outcome().await;
                assert_eq!(selected.terminal, expected);
                assert_eq!(
                    selected.origin,
                    if explicit != 0 {
                        StreamTerminalOrigin::Source
                    } else {
                        StreamTerminalOrigin::Control
                    }
                );
            }
        }
    }

    #[test]
    #[timeout("30s")]
    async fn producer_scope_drop_and_sibling_failure_do_not_select_an_outcome() {
        let mut failed = ProducerOutcomeScope::default();
        let mut failed_body = InvocationProducers::default();
        let mut sibling = ProducerOutcomeScope::default();
        let mut sibling_body = InvocationProducers::default();
        let failed_producer = failed.register(&mut failed_body);
        let sibling_producer = sibling.register(&mut sibling_body);
        failed_body.settle(Err("isolated trap".into()));
        assert_eq!(
            failed_producer.outcome().await.terminal,
            StreamTerminal::Failed(StreamError::Trapped("isolated trap".into()))
        );
        drop(sibling);
        assert!(futures::poll!(Box::pin(sibling_producer.outcome())).is_pending());
        assert!(!sibling_producer.settled().is_cancelled());
    }

    fn invocation_key() -> InvocationKey {
        InvocationKey::Invocation(golem_common::model::InvocationId(uuid::Uuid::new_v4()))
    }

    fn register_for(
        scope: &mut ProducerOutcomeScope,
        invocations: &mut Invocations,
        key: InvocationKey,
    ) -> Arc<ProducerOutcome> {
        scope.register(invocations.get_mut(Some(key)).streams_mut().producers_mut())
    }

    #[test]
    #[timeout("30s")]
    async fn a_trap_settles_the_producers_of_every_invocation_in_flight() {
        let mut scope = ProducerOutcomeScope::default();
        let mut invocations = Invocations::default();
        let sibling = invocation_key();
        let trapped = invocation_key();
        invocations.begin(sibling);
        invocations.set_in_flight(sibling, true);
        invocations.begin(trapped);
        invocations.set_in_flight(trapped, true);
        let sibling_producer = register_for(&mut scope, &mut invocations, sibling);
        let trapped_producer = register_for(&mut scope, &mut invocations, trapped);

        invocations.settle_producers(Err("agent trap".into()));

        for producer in [trapped_producer, sibling_producer] {
            assert!(producer.settled().is_cancelled());
            assert_eq!(
                producer.outcome().await.terminal,
                StreamTerminal::Failed(StreamError::Trapped("agent trap".into()))
            );
        }
    }

    #[test]
    #[timeout("30s")]
    async fn agent_level_producers_settle_with_the_next_settled_invocation() {
        let mut scope = ProducerOutcomeScope::default();
        let mut invocations = Invocations::default();
        let sibling = invocation_key();
        let first = invocation_key();
        let second = invocation_key();
        invocations.begin(sibling);
        invocations.set_in_flight(sibling, true);
        invocations.begin(first);
        let sibling_producer = register_for(&mut scope, &mut invocations, sibling);
        let during_first = register_for(&mut scope, &mut invocations, InvocationKey::AgentLevel);

        invocations.settle_producers(Ok(()));
        assert!(during_first.settled().is_cancelled());
        assert!(!sibling_producer.settled().is_cancelled());

        // The close of an invocation keeps the producers of agent-level work for the next one.
        let before_close = register_for(&mut scope, &mut invocations, InvocationKey::AgentLevel);
        invocations.close(first);
        invocations.begin(second);
        invocations.settle_producers(Ok(()));
        assert!(before_close.settled().is_cancelled());
        assert!(!sibling_producer.settled().is_cancelled());
    }

    #[test]
    #[timeout("30s")]
    async fn unresolved_producer_future_does_not_preempt_a_later_producer_trap() {
        let config = golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache();
        let engine = wasmtime::Engine::new(&config).unwrap();
        let mut store = wasmtime::Store::new(&engine, ());
        let mut scope = ProducerOutcomeScope::default();
        let mut scope_body = InvocationProducers::default();
        let producer = scope.register(&mut scope_body);
        FutureReader::new(
            &mut store,
            std::future::pending::<wasmtime::Result<Option<wire::StreamOutcome>>>(),
        )
        .unwrap()
        .pipe(&mut store, producer.consumer())
        .unwrap();
        store
            .as_context_mut()
            .run_concurrent_and_settle(async |_| (), &mut |_| true)
            .await
            .unwrap();
        assert!(futures::poll!(Box::pin(producer.outcome())).is_pending());
        scope_body.settle(Err("trap with unresolved outcome".into()));
        assert_eq!(
            producer.outcome().await.terminal,
            StreamTerminal::Failed(StreamError::Trapped("trap with unresolved outcome".into()))
        );
    }

    #[test]
    #[timeout("30s")]
    async fn host_only_producer_outcomes_trap_instead_of_selecting_a_terminal() {
        for error in [
            wire::StreamError::Cancelled,
            wire::StreamError::Abandoned,
            wire::StreamError::Trapped("forged trap".into()),
            wire::StreamError::Interrupted("forged interruption".into()),
            wire::StreamError::ResourceExhausted("forged quota failure".into()),
        ] {
            let config = golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache();
            let engine = wasmtime::Engine::new(&config).unwrap();
            let mut store = wasmtime::Store::new(&engine, ());
            let mut scope = ProducerOutcomeScope::default();
            let mut scope_body = InvocationProducers::default();
            let producer = scope.register(&mut scope_body);
            FutureReader::new(
                &mut store,
                async move { wasmtime::error::Ok(Some(Err(error))) },
            )
            .unwrap()
            .pipe(&mut store, producer.consumer())
            .unwrap();
            let error = store
                .as_context_mut()
                .run_concurrent_and_settle(async |_| (), &mut |_| true)
                .await
                .unwrap_err();
            assert_eq!(
                error.downcast_ref::<wasmtime::Trap>(),
                Some(&wasmtime::Trap::UnreachableCodeReached)
            );
            assert!(futures::poll!(Box::pin(producer.outcome())).is_pending());
        }
    }
}

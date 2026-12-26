// Copyright 2024-2025 Golem Cloud
//
// Licensed under the Golem Source License v1.0 (the "License");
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

use super::ToolAccess;
use super::{
    AcceptedToolCall, Accessor, Arc, AsContextMut, AtomicBool, AttachmentMemory, DurableWorkerCtx,
    EntityCallMode, EntityInvocationDescriptor, FutureToolInvokeGet, HasActiveAgents, HasSelf,
    HasWorker, InterruptKind, InvocationExecutionMode, Mutex, Notify, Ordering, OwnedToolEndpoints,
    Resource, SerializableToolRpcError, ToolBodyStdin, ToolCallStdin, ToolCaller, ToolExecution,
    ToolExecutionGetGuard, ToolExecutionState, ToolInvokeResponse, ToolOutputEntry,
    ToolOutputWriterEntry, WorkerCtx, WorkerExecutorError, anyhow, durability,
    materialize_output_writer, oneshot, operation, register_tool_admission,
};
use super::{Future, execute_accepted_tool_call};

impl ToolExecution {
    pub(super) fn new(
        operation: operation::OwnerToolOperation,
        cancel_scope: Option<golem_common::model::InvocationCancelScope>,
        cancellable: bool,
        producer: Option<std::sync::Weak<crate::worker::suspension::ExternalActivity>>,
    ) -> Arc<Self> {
        let invocation = operation
            .invocation_id()
            .expect("tool execution must have a durable invocation");
        Arc::new(Self {
            parent: operation.context().parent.clone(),
            start: invocation.start_index(),
            invocation,
            cancel_scope,
            operation,
            cancellable,
            state: Mutex::new(ToolExecutionState {
                result: None,
                failure: None,
            }),
            changed: Notify::new(),
            get_active: AtomicBool::new(false),
            cancel: tokio_util::sync::CancellationToken::new(),
            producer,
        })
    }

    pub(super) fn complete(&self, result: anyhow::Result<ToolInvokeResponse>) {
        let mut state = self.state.lock().unwrap();
        if state.result.is_some() || state.failure.is_some() {
            return;
        }
        match result {
            Ok(result) => state.result = Some(result),
            Err(error) => state.failure = Some(error.to_string()),
        }
        drop(state);
        self.changed.notify_waiters();
    }

    pub(super) fn result_snapshot(&self) -> Option<anyhow::Result<ToolInvokeResponse>> {
        let state = self.state.lock().unwrap();
        state
            .result
            .as_ref()
            .map(|result| Ok(result.clone()))
            .or_else(|| {
                state
                    .failure
                    .as_ref()
                    .map(|error| Err(anyhow!(error.clone())))
            })
    }

    pub(super) fn get_plan(self: &Arc<Self>) -> FutureToolInvokeGet {
        FutureToolInvokeGet::Active(self.clone())
    }

    pub(super) async fn result(&self) -> anyhow::Result<ToolInvokeResponse> {
        loop {
            let changed = self.changed.notified();
            if let Some(result) = self.result_snapshot() {
                return result;
            }
            changed.await;
        }
    }

    pub async fn request_cancel<Ctx: WorkerCtx>(
        &self,
        ctx: &mut DurableWorkerCtx<Ctx>,
    ) -> anyhow::Result<()> {
        use golem_common::model::oplog::{
            HostRequestGolemToolCancel, HostResponseGolemToolCancel,
            host_functions::GolemToolCancel,
        };
        let Some(scope) = self.cancel_scope else {
            return Ok(());
        };
        let handle = super::DurableCallSession::<GolemToolCancel, super::NotCancellable>::start(
            ctx,
            HostRequestGolemToolCancel {
                invocation: self.start,
            },
            super::DurableFunctionType::WriteLocal,
        )
        .await?;
        handle
            .run(ctx, async |ctx| -> wasmtime::Result<_> {
                ctx.owner_execution
                    .request_entity_cancel(
                        scope,
                        ctx.public_state.worker().cancel_requests().clone(),
                    )
                    .await
                    .map_err(|error| wasmtime::Error::from_anyhow(error.into()))?;
                Ok(HostResponseGolemToolCancel {})
            })
            .await?;
        Ok(())
    }

    pub(super) fn cancel(&self) {
        if self.cancel_body() {
            self.operation.cancel_children();
        }
    }

    pub(super) fn cancel_body(&self) -> bool {
        if !self.cancellable {
            // Reproduce the transient stdin closure of a structural cancellation without
            // selecting a new outcome or interrupting a completed historical body. Its recorded
            // calls after that closure still have to replay before the terminal can resolve.
            self.operation.cancel_unrecorded_stdin();
            return false;
        }
        if self.operation.begin_cancel() {
            self.cancel.cancel();
            true
        } else {
            false
        }
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.cancellable && self.cancel.is_cancelled()
    }
}

impl Drop for ToolExecutionGetGuard {
    fn drop(&mut self) {
        self.0.get_active.store(false, Ordering::Release);
    }
}

pub(crate) async fn settle_tool_children_owned(
    execution: &crate::worker::instance::OwnerExecution,
    parent: crate::worker::owner_lane::OwnerInvocationId,
) -> Result<(), WorkerExecutorError> {
    execution
        .tool_operations()
        .wait_parent_settled(&parent)
        .await;
    Ok(())
}

pub(super) type ToolResultCall = crate::durable_host::concurrent::DurableCallSession<
    golem_common::model::oplog::host_functions::GolemToolAwaitInvokeResults,
    crate::durable_host::concurrent::Cancellable,
>;

/// Owns the observer while its host future waits for tool results. Guest cancellation must
/// resolve a replaying observer asynchronously; abandoning the whole Store must not cancel it.
struct ToolResultWait<'a, U: Send + 'static, Ctx: WorkerCtx> {
    call: Option<ToolResultCall>,
    accessor: &'a Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    attribution: crate::durable_host::attribution::CapturedAttribution,
    teardown: crate::durable_host::concurrent::TeardownProbe,
    tool_trap_disposal: Arc<AtomicBool>,
}

impl<U: Send + 'static, Ctx: WorkerCtx> Drop for ToolResultWait<'_, U, Ctx> {
    fn drop(&mut self) {
        let Some(call) = self.call.take() else {
            return;
        };
        if call.is_live()
            || self.teardown.is_tearing_down()
            || self.tool_trap_disposal.load(Ordering::Acquire)
            || std::thread::panicking()
        {
            return;
        }
        let attribution = self.attribution.clone();
        let teardown = self.teardown.clone();
        let tool_trap_disposal = self.tool_trap_disposal.clone();
        self.accessor
            .spawn(async move |accessor| {
                attribution
                    .run(async move {
                        if teardown.is_tearing_down() || tool_trap_disposal.load(Ordering::Acquire)
                        {
                            return Ok(());
                        }
                        drop(call.start_tool_observer_replay_owned(accessor, accessor.getter())?);
                        Ok(())
                    })
                    .await
            })
            .expect("tool result observer cancellation must spawn in its host scope");
    }
}

/// Awaits accepted tool results as one guest-facing durable call and finishes them with
/// `finish` before delivery. The entity `Start` records how a body ended, not when the guest
/// received that result: a body terminal is selected by host tasks whose timing replay does not
/// reproduce. This call records the guest's receipt as its own `CompletionDelivered` marker, so
/// live and replay release the result at the same guest boundary. `finish` may make durable
/// calls under the supplied host-internal owner; they must not register their own guest
/// delivery observer. The outer delivery stays the tail operation.
pub(super) async fn observe_tool_invoke_plans<U, Ctx, R>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    plans: Vec<FutureToolInvokeGet>,
    finish: impl AsyncFnOnce(
        Vec<ToolInvokeResponse>,
        Option<(&ToolResultCall, bool)>,
    ) -> anyhow::Result<R>,
) -> anyhow::Result<R>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
{
    let observer = open_tool_result_observer(
        accessor,
        &plans,
        crate::durable_host::concurrent::InvocationIdSource::GuestImport,
        None,
    )
    .await?;
    observe_opened_tool_invoke_plans(accessor, plans, observer, finish).await
}

/// The guest-facing durable call that observes accepted tool results, opened but not yet
/// awaited. Whoever holds it must either pass it to [`observe_opened_tool_invoke_plans`] or
/// [`Self::abandon`] it, as a guest import that drops its wait does.
pub struct ToolResultObserver {
    call: ToolResultCall,
    expected: golem_common::model::oplog::HostRequest,
    attribution: crate::durable_host::attribution::CapturedAttribution,
    tool_trap_disposal: Arc<AtomicBool>,
}

impl ToolResultObserver {
    fn into_wait<U: Send + 'static, Ctx: WorkerCtx>(
        self,
        accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    ) -> (
        ToolResultWait<'_, U, Ctx>,
        golem_common::model::oplog::HostRequest,
    ) {
        (
            ToolResultWait {
                teardown: self.call.teardown_probe(),
                call: Some(self.call),
                accessor,
                attribution: self.attribution,
                tool_trap_disposal: self.tool_trap_disposal,
            },
            self.expected,
        )
    }

    /// Drops the observer as the guest's drop of its wait does: live, it ends the call;
    /// in replay, it resolves the call from its recorded terminal.
    pub fn abandon<U: Send + 'static, Ctx: WorkerCtx>(
        self,
        accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    ) {
        drop(self.into_wait(accessor));
    }
}

/// Opens the observer of `plans`: records its `Start` live, or claims it in replay. Gives `None`
/// when no plan is active or durability is suppressed, which records no observer.
///
/// A task that opens it for a guest import passes the import's reserved `invocation_id` and the
/// `attribution` it captured from the import; the import itself passes neither.
pub async fn open_tool_result_observer<U, Ctx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    plans: &[FutureToolInvokeGet],
    invocation_id: crate::durable_host::concurrent::InvocationIdSource,
    attribution: Option<crate::durable_host::attribution::CapturedAttribution>,
) -> anyhow::Result<Option<ToolResultObserver>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
{
    use crate::durable_host::concurrent::{AccessClaimOptions, Cancellable, DurableCallSession};
    use crate::durable_host::replay_state::HostInternalCalls;
    use golem_common::model::oplog::host_functions::GolemToolAwaitInvokeResults;
    use golem_common::model::oplog::{
        DurableFunctionType, HostRequest, HostRequestGolemToolAwaitInvokeResults,
    };

    let invocations = plans
        .iter()
        .filter_map(|plan| match plan {
            FutureToolInvokeGet::Active(execution) => Some(execution.start),
            _ => None,
        })
        .collect::<Vec<_>>();
    if invocations.is_empty()
        || accessor.with(|mut access| access.get().state.durability_is_suppressed())
    {
        return Ok(None);
    }
    let request = HostRequestGolemToolAwaitInvokeResults { invocations };
    let expected: HostRequest = request.clone().into();
    let call =
        DurableCallSession::<GolemToolAwaitInvokeResults, Cancellable>::start_access_with_options(
            accessor,
            accessor.getter(),
            DurableFunctionType::ReadLocal,
            AccessClaimOptions {
                host_internal_calls: HostInternalCalls::ClaimedBeforeResolution,
                invocation_id,
                ..Default::default()
            },
            request,
        )
        .await?;
    let (attribution, tool_trap_disposal) = match attribution {
        Some(attribution) => (
            attribution,
            accessor.with(|mut access| access.get().tool_trap_disposal.clone()),
        ),
        None => crate::durable_host::attribution::with_import_access(accessor, |mut access| {
            let ctx = access.get();
            (ctx.attribution.capture(), ctx.tool_trap_disposal.clone())
        }),
    };
    Ok(Some(ToolResultObserver {
        call,
        expected,
        attribution,
        tool_trap_disposal,
    }))
}

/// Awaits `plans` with an observer that [`open_tool_result_observer`] opened for them.
pub async fn observe_opened_tool_invoke_plans<U, Ctx, R>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    plans: Vec<FutureToolInvokeGet>,
    observer: Option<ToolResultObserver>,
    finish: impl AsyncFnOnce(
        Vec<ToolInvokeResponse>,
        Option<(&ToolResultCall, bool)>,
    ) -> anyhow::Result<R>,
) -> anyhow::Result<R>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
{
    use crate::durable_host::concurrent::DeferredCallReplayOutcome;
    use crate::services::oplog::OplogOps;
    use golem_common::model::oplog::{HostResponseGolemToolAwaitInvokeResults, OplogEntry};

    let Some(observer) = observer else {
        let responses = await_tool_invoke_plans(accessor, plans).await?;
        return finish(responses, None).await;
    };
    let (mut wait, expected) = observer.into_wait(accessor);
    let completed: anyhow::Result<bool> = async {
        let call = wait.call.as_ref().unwrap();
        if call.is_live() {
            return Ok(false);
        }
        let start = call.start_index();
        let oplog = accessor.with(|mut access| access.get().state.oplog.clone());
        let OplogEntry::Start {
            request: Some(recorded),
            ..
        } = oplog.read(start).await.map_err(WorkerExecutorError::from)?
        else {
            return Err(anyhow!("tool result await has no recorded request"));
        };
        let recorded = oplog
            .download_payload(recorded)
            .await
            .map_err(anyhow::Error::msg)?;
        if recorded != expected {
            return Err(anyhow!(
                "tool result await awaits different invocations at {start}"
            ));
        }
        let replay = accessor.with(|mut access| access.get().state.replay_state.clone());
        Ok(replay.has_visible_terminal(start).await?)
    }
    .await;
    let completed = match completed {
        Ok(completed) => completed,
        Err(error) => return Err(wait.call.take().unwrap().trap(error)),
    };
    let output = match await_tool_invoke_plans(accessor, plans).await {
        Ok(responses) => finish(responses, Some((wait.call.as_ref().unwrap(), completed))).await,
        Err(error) => Err(error),
    };
    let mut call = wait.call.take().unwrap();
    let output = match output {
        Ok(output) => output,
        Err(error) => return Err(call.trap(error)),
    };
    let delivery = 'delivery: {
        if !call.is_live() {
            match call
                .start_tool_observer_replay_owned(accessor, accessor.getter())?
                .wait()
                .await?
            {
                DeferredCallReplayOutcome::Replayed(_, delivery) => break 'delivery delivery,
                DeferredCallReplayOutcome::Incomplete(live) => call = live,
            }
        }
        call.complete_access_deferred(
            accessor,
            accessor.getter(),
            HostResponseGolemToolAwaitInvokeResults {},
        )
        .await?
        .1
    };
    delivery.deliver_at_accessor_terminal(accessor).await?;
    Ok(output)
}

pub async fn await_tool_invoke_plans<Ctx: WorkerCtx>(
    accessor: &impl ToolAccess<Ctx>,
    mut plans: Vec<FutureToolInvokeGet>,
) -> anyhow::Result<Vec<ToolInvokeResponse>> {
    let current_parent = accessor.with_tool(|mut access| access.get().owner_invocation_id())?;
    let mut observed = Vec::new();
    let mut guards = Vec::new();
    for plan in &mut plans {
        let FutureToolInvokeGet::Active(execution) = plan else {
            continue;
        };
        if let Some(result) = execution.result_snapshot() {
            observed.push(execution.clone());
            *plan = match result {
                Ok(response) => FutureToolInvokeGet::Ready(Box::new(response)),
                Err(error) => FutureToolInvokeGet::Failed(error.to_string()),
            };
            continue;
        }
        if execution
            .get_active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            *plan =
                FutureToolInvokeGet::Ready(Box::new(Err(SerializableToolRpcError::ProtocolError(
                    "tool invocation future already has an outstanding get".to_string(),
                ))));
        } else {
            observed.push(execution.clone());
            guards.push(ToolExecutionGetGuard(execution.clone()));
        }
    }

    let lane_await = accessor.with_tool(|mut access| {
        access.get().owner_execution.lane().await_invocations(
            &current_parent,
            observed
                .iter()
                .filter(|&execution| execution.parent == current_parent)
                .map(|execution| {
                    crate::worker::owner_lane::OwnerInvocationId::Entity(
                        execution.invocation.clone(),
                    )
                }),
        )
    })?;

    for plan in &mut plans {
        let FutureToolInvokeGet::Active(execution) = plan else {
            continue;
        };
        if let Some(result) = execution.result_snapshot() {
            *plan = match result {
                Ok(response) => FutureToolInvokeGet::Ready(Box::new(response)),
                Err(error) => FutureToolInvokeGet::Failed(error.to_string()),
            };
        }
    }

    let runtime = accessor.with_tool(|mut access| access.get().runtime_suspension.clone());
    let executions = plans
        .iter()
        .filter_map(|plan| match plan {
            FutureToolInvokeGet::Active(execution) => Some(execution.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    let responses = futures::future::join_all(plans.into_iter().map(|plan| async move {
        match plan {
            FutureToolInvokeGet::Ready(response) => Ok(response),
            FutureToolInvokeGet::Failed(error) => Err(anyhow!(error)),
            FutureToolInvokeGet::Active(execution) => execution.result().await.map(Box::new),
        }
    }));
    tokio::pin!(responses);
    let mut neutral = None;
    let responses = futures::future::poll_fn(|cx| {
        neutral = runtime.as_ref().and_then(|runtime| {
            let dependencies = executions
                .iter()
                .filter(|execution| {
                    let state = execution.state.lock().unwrap();
                    state.result.is_none() && state.failure.is_none()
                })
                .map(|execution| execution.producer.as_ref()?.upgrade())
                .collect::<Option<Vec<_>>>()?;
            runtime.neutral_externals(
                accessor.runtime_activity()?,
                dependencies.iter().map(Arc::as_ref),
            )
        });
        responses.as_mut().poll(cx)
    })
    .await;
    drop(neutral);
    drop(lane_await);

    drop(guards);
    responses
        .into_iter()
        .map(|response| response.map(|response| *response))
        .collect()
}

pub async fn fence_tool_operations_for_jump<Ctx: WorkerCtx>(
    store: &mut wasmtime::StoreContextMut<'_, Ctx>,
) -> Result<(), WorkerExecutorError> {
    let operations = store.data().durable_ctx().owner_execution.tool_operations();
    let worker = store.data().durable_ctx().public_state.worker();
    let mut shard_lost = false;
    operations.fence_for_jump(store, |error| {
        let failure = error.root_cause().downcast_ref::<WorkerExecutorError>().cloned()
            .or_else(|| error.root_cause().downcast_ref::<crate::services::oplog::OplogError>()
                .cloned().map(WorkerExecutorError::from));
        if let Some(failure) = failure {
            shard_lost |= worker.retire_if_shard_lost(&failure);
        }
        tracing::debug!(error = %error, "Abandoned Store task failed while draining Jump fence");
    }).await;
    if shard_lost {
        Err(WorkerExecutorError::Interrupted {
            kind: InterruptKind::ShardLost,
        })
    } else {
        Ok(())
    }
}

/// Joins the publication of the Store's dropped call acknowledgements before a tool parent ends,
/// and classifies the failures of that drain.
pub(crate) async fn prepare_tool_parent_end<Ctx: WorkerCtx>(
    store: &mut wasmtime::StoreContextMut<'_, Ctx>,
) -> Vec<anyhow::Error> {
    let mut errors = Vec::new();
    let drained = store
        .as_context_mut()
        .run_concurrent(async move |accessor| {
            // Dropped acknowledgments leave accepted effects owned by the cleanup queue.
            // Join their publication before classifying output failures or closing the parent.
            crate::durable_host::concurrent::drain_dropped_call_events_access(accessor, |ctx| {
                ctx.durable_ctx_mut()
            })
            .await
            .map_err(anyhow::Error::from)
        })
        .await;
    match drained {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => errors.push(error),
        Err(error) => {
            stop_guest(store.data());
            errors.push(error.into());
        }
    }

    drive_tool_finalization(
        store,
        async { Ok(()) },
        errors,
        classify_driver_failure::<Ctx>,
        stop_guest::<Ctx>,
    )
    .await
}

/// Waits, while the parent stays open, for the tool children of `parent`, and drives the Store
/// meanwhile, so that their failures reach the parent before its result.
pub(crate) async fn settle_tool_children_at_return<Ctx: WorkerCtx>(
    store: &mut wasmtime::StoreContextMut<'_, Ctx>,
    parent: crate::worker::owner_lane::OwnerInvocationId,
) -> Vec<anyhow::Error> {
    let mut errors = Vec::new();
    let drained = store
        .as_context_mut()
        .run_concurrent(async move |accessor| {
            crate::durable_host::concurrent::drain_dropped_call_events_access(accessor, |ctx| {
                ctx.durable_ctx_mut()
            })
            .await
            .map_err(anyhow::Error::from)
        })
        .await;
    match drained {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => errors.push(error),
        Err(error) => {
            stop_guest(store.data());
            errors.push(error.into());
        }
    }

    let execution = store.data().durable_ctx().owner_execution.clone();
    drive_tool_finalization(
        store,
        async move {
            execution
                .tool_operations()
                .wait_parent_settled(&parent)
                .await;
            Ok(())
        },
        errors,
        classify_driver_failure::<Ctx>,
        stop_guest::<Ctx>,
    )
    .await
}

pub(crate) async fn settle_tool_children<Ctx: WorkerCtx>(
    store: &mut wasmtime::StoreContextMut<'_, Ctx>,
    parent: crate::worker::owner_lane::OwnerInvocationId,
) -> Vec<anyhow::Error> {
    let execution = store.data().durable_ctx().owner_execution.clone();
    let primary = store
        .data()
        .durable_ctx()
        .entity_invocation_scope()
        .is_none();
    let settlement = async move {
        let result = settle_tool_children_owned(&execution, parent).await;
        if primary {
            execution
                .tool_operations()
                .join_owner_failure_cleanup()
                .await?;
        }
        result
    };
    drive_tool_finalization(
        store,
        settlement,
        Vec::new(),
        classify_driver_failure::<Ctx>,
        stop_guest::<Ctx>,
    )
    .await
}

/// Records that a run of the Store's event loop failed (see
/// [`crate::worker::suspension::RuntimeStore::guest_stopped`]).
pub(super) fn stop_guest<Ctx: WorkerCtx>(ctx: &Ctx) {
    if let Some(runtime) = &ctx.durable_ctx().runtime_suspension {
        runtime.stop_guest();
    }
}

fn classify_driver_failure<Ctx: WorkerCtx>(
    ctx: &Ctx,
    error: &anyhow::Error,
) -> futures::future::BoxFuture<'static, ()> {
    let failure = durability::native_host_failure_ref(ctx.durable_ctx(), error);
    Box::pin(async move {
        failure.await;
    })
}

async fn drive_tool_finalization<T: Send + 'static>(
    store: &mut wasmtime::StoreContextMut<'_, T>,
    finalization: impl Future<Output = Result<(), WorkerExecutorError>> + Send + 'static,
    mut errors: Vec<anyhow::Error>,
    mut classify: impl FnMut(&T, &anyhow::Error) -> futures::future::BoxFuture<'static, ()> + Send,
    run_failed: impl Fn(&T) + Send,
) -> Vec<anyhow::Error> {
    use futures::FutureExt;

    let mut classifications = errors
        .iter()
        .map(|error| classify(store.data(), error).shared())
        .collect::<Vec<_>>();
    let settlement = finalization.boxed().shared();
    loop {
        let pending = settlement.clone();
        let pending_classifications = classifications.clone();
        match store
            .as_context_mut()
            .run_concurrent(async move |_accessor| {
                // Election can wait for a terminal whose continuation needs this Store.
                // Retain each classification across Store errors, and do not let settlement
                // close the operation before all observed failures have been classified.
                for classification in pending_classifications {
                    classification.await;
                }
                pending.await
            })
            .await
        {
            Ok(result) => {
                if let Err(error) = result {
                    errors.push(error.into());
                }
                return errors;
            }
            // A secondary task error must not strand a registered failure continuation,
            // even while election still waits for another terminal selection to settle.
            // Cancelling an entity interrupts its guest; its accepted children still have to
            // resolve their own cancellation inside this Store before the parent settles.
            Err(error) => {
                run_failed(store.data());
                let error = error.into();
                classifications.push(classify(store.data(), &error).shared());
                errors.push(error);
            }
        }
    }
}

pub async fn spawn_tool_execution<Ctx: WorkerCtx>(
    accessor: &impl ToolAccess<Ctx>,
    accepted: AcceptedToolCall,
    stdout: Option<Resource<ToolOutputEntry>>,
    stderr: Option<Resource<ToolOutputEntry>>,
) -> anyhow::Result<Arc<ToolExecution>> {
    spawn_tool_execution_with_transfer(accessor, accepted, stdout, stderr, |_| {}).await
}

/// The synchronous import owns cancellation until its result is returned. Future-resource
/// gets are only observers and must not acquire this ownership.
///
/// Dropping the import requests cancellation of the running body; it never stops the body
/// (1.2 Rule 10). The owner's state actor checks that the body is still open, deduplicates the
/// request and publishes it, so a replayed drop delivers it once. Completed replay delivers the
/// recorded request at its marker, so its drop changes nothing: the live drop did not close the
/// body's stdin either. A body without a cancellation scope keeps the host cancellation.
pub(super) struct SynchronousToolExecution {
    execution: Option<Arc<ToolExecution>>,
    teardown: Arc<dyn Fn() -> bool + Send + Sync>,
    request_cancel: Box<dyn Fn(golem_common::model::InvocationCancelScope) + Send + Sync>,
}

impl SynchronousToolExecution {
    pub(super) fn disarm(mut self) {
        self.execution.take();
    }
}

impl Drop for SynchronousToolExecution {
    fn drop(&mut self) {
        if (self.teardown)() {
            return;
        }
        let Some(execution) = self.execution.take() else {
            return;
        };
        match execution.cancel_scope {
            Some(scope) if execution.cancellable => (self.request_cancel)(scope),
            Some(_) => {}
            None => execution.cancel(),
        }
    }
}

pub(super) async fn spawn_synchronous_tool_execution<Ctx: WorkerCtx>(
    accessor: &impl ToolAccess<Ctx>,
    accepted: AcceptedToolCall,
    stdout: Option<Resource<ToolOutputEntry>>,
    stderr: Option<Resource<ToolOutputEntry>>,
) -> anyhow::Result<(Arc<ToolExecution>, SynchronousToolExecution)> {
    let (teardown, worker) = accessor.with_tool(|mut access| {
        let ctx = access.get();
        (
            ctx.stream_runtime_teardown_probe(),
            Arc::downgrade(&ctx.public_state.worker()),
        )
    });
    let request_cancel = Box::new(move |scope| {
        let Some(worker) = worker.upgrade() else {
            return;
        };
        let owner = worker.owner_execution();
        let requests = worker.cancel_requests().clone();
        worker.spawn_rpc_cleanup(async move {
            if let Err(error) = owner.request_entity_cancel(scope, requests).await {
                tracing::info!(%error, "Cancellation request of a dropped tool call failed");
            }
        });
    });
    let mut cancellation = None;
    let execution =
        spawn_tool_execution_with_transfer(accessor, accepted, stdout, stderr, |execution| {
            cancellation = Some(SynchronousToolExecution {
                execution: Some(execution.clone()),
                teardown,
                request_cancel,
            });
        })
        .await?;
    Ok((
        execution,
        cancellation.expect("execution ownership transferred"),
    ))
}

async fn spawn_tool_execution_with_transfer<Ctx: WorkerCtx>(
    accessor: &impl ToolAccess<Ctx>,
    mut accepted: AcceptedToolCall,
    stdout: Option<Resource<ToolOutputEntry>>,
    stderr: Option<Resource<ToolOutputEntry>>,
    transferred: impl FnOnce(&Arc<ToolExecution>),
) -> anyhow::Result<Arc<ToolExecution>> {
    register_tool_admission(accessor, &mut accepted)?;
    let caller = ToolCaller::capture(accessor)?;
    let execution = ToolExecution::new(
        accepted.operation.clone(),
        accepted
            .durability
            .scope()
            .enclosing_invocation_id()
            .map(|id| golem_common::model::InvocationCancelScope {
                invocation_id: id.id(),
                entity_parent_start_index: Some(
                    accepted.durability.scope().invocation_id().start_index(),
                ),
            }),
        accepted.durability.scope().mode() != InvocationExecutionMode::ReplayingCompleted,
        caller
            .settlement
            .settlement_activity
            .as_ref()
            .map(Arc::downgrade),
    );
    accepted
        .operation
        .register_execution(Arc::downgrade(&execution))?;
    if accessor.with_tool(|mut access| {
        access
            .get()
            .entity_cancellation()
            .is_some_and(|cancellation| cancellation.is_cancelled())
    }) {
        execution.cancel();
    }
    let replaying_incomplete = accepted.durability.scope().mode()
        == golem_common::model::entity::InvocationExecutionMode::ReplayingIncomplete;
    let reconstruction_supervisor = (accepted.durability.scope().mode()
        == golem_common::model::entity::InvocationExecutionMode::ReplayingCompleted
        || replaying_incomplete)
        .then(oneshot::channel);
    let (completed_supervisor_started, completed_supervisor_ready) = match reconstruction_supervisor
    {
        Some((started, ready)) => (Some(started), Some(ready)),
        None => (None, None),
    };
    let endpoints = accessor.with_tool(|mut access| -> anyhow::Result<_> {
        let ctx = access.get();
        let stdin = accepted
            .stdin
            .take()
            .map(|stdin| -> anyhow::Result<_> {
                Ok(match stdin {
                    ToolCallStdin::Attachment(stdin) => {
                        ToolBodyStdin::Attachment(ctx.table().delete(stdin)?)
                    }
                    ToolCallStdin::Durable(endpoint) => ToolBodyStdin::Durable(endpoint),
                })
            })
            .transpose()?;
        let discard = accepted.durability.call_mode() == EntityCallMode::FireAndForget;
        let EntityInvocationDescriptor::Tool(descriptor) = accepted.durability.operation();
        let mut take_output = |output: Option<Resource<ToolOutputEntry>>,
                               slot|
         -> anyhow::Result<_> {
            let output = output
                .map(|output| ctx.table().delete(output))
                .transpose()?;
            if let Some(output) = &output {
                let writer = output
                    .producer
                    .as_ref()
                    .expect("owned tool output")
                    .writer();
                if writer.identity().is_none() {
                    let identity = golem_common::model::oplog::attachment::ToolAttachmentId {
                        creation_start: accepted.durability.scope().invocation_id().start_index(),
                        slot,
                    };
                    writer.set_identity(identity);
                    ctx.state
                        .replay_state
                        .register_tool_attachment(identity, &writer.controller())?;
                }
            }
            Ok(output)
        };
        use golem_common::model::oplog::attachment::ToolAttachmentSlot;
        let stdout = take_output(stdout, ToolAttachmentSlot::Stdout)?;
        let stderr = take_output(stderr, ToolAttachmentSlot::Stderr)?;
        let memory = || {
            AttachmentMemory::for_store(
                ctx.public_state.worker().active_agents(),
                accepted.durability.scope().mode() == InvocationExecutionMode::Live,
            )
        };
        let endpoints = OwnedToolEndpoints {
            stdin,
            stdout: materialize_output_writer(
                stdout,
                discard && descriptor.declares_stdout,
                memory,
            ),
            stderr: materialize_output_writer(
                stderr,
                discard && descriptor.declares_stderr,
                memory,
            ),
        };
        if !accepted.operation.attach(
            endpoints.stdin.as_ref().and_then(ToolBodyStdin::controller),
            endpoints
                .stdout
                .as_ref()
                .map(ToolOutputWriterEntry::controller),
            endpoints
                .stderr
                .as_ref()
                .map(ToolOutputWriterEntry::controller),
        ) {
            return Err(anyhow!("owner generation fenced tool invocation"));
        }
        Ok(endpoints)
    })?;
    let tasks = caller.primary.active_agents().invocation_loops();
    let owned_execution = execution.clone();
    let input_recordings = {
        let context = accepted.operation.context();
        crate::durable_host::durable_session::StreamSession::retain_input_recording(
            context.input.value(),
            context.input.graph(),
            &context.input.graph().root,
        )
        .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?
    };
    accepted.durability.accept_execution_ownership();
    let supervisor = tasks.spawn_entity(async move {
        let result = execute_accepted_tool_call(
            &caller,
            accepted,
            endpoints,
            input_recordings,
            Some(&owned_execution),
            completed_supervisor_started,
        )
        .await;
        owned_execution.complete(result);
    });
    accessor.retain_supervisor_join(supervisor);
    transferred(&execution);
    if let Some(ready) = completed_supervisor_ready
        && ready.await.is_err()
    {
        match execution.result().await {
            Err(error) => return Err(error),
            Ok(_) if replaying_incomplete => return Ok(execution),
            Ok(_) => {
                return Err(anyhow!(
                    "completed reconstruction finished without starting its entity body"
                ));
            }
        }
    }
    Ok(execution)
}

#[cfg(test)]
mod finalization_tests {
    use super::*;
    use crate::durable_host::durability::{
        DurableCallTrapContext, TerminalCallError, find_durable_call_trap_context,
    };
    use crate::workerctx::default::Context;
    use golem_common::model::OplogIndex;
    use golem_common::model::agent::AgentMode;
    use test_r::{test, timeout};

    #[test]
    #[timeout("10s")]
    async fn finalization_of_committed_terminal_preserves_result_and_shard_loss() {
        use golem_common::model::oplog::payload::types::{
            SerializableEntityBodyExecution, SerializableToolOperationTerminal,
            SerializableToolRpcError,
        };

        for cancelled in [false, true] {
            let operation = operation::tests::replay_operation(2);
            let terminal = Arc::new(SerializableToolOperationTerminal {
                admission_refusal: None,
                body_execution: SerializableEntityBodyExecution::Executed,
                result: Err(SerializableToolRpcError::RemoteInternalError(
                    "chosen result".into(),
                ))
                .into(),
            });
            if cancelled {
                assert!(operation.begin_cancel());
            } else {
                assert!(operation.begin_ordinary());
            }
            let mut config = wasmtime::Config::new();
            config.concurrency_support(true);
            let engine = wasmtime::Engine::new(&config).unwrap();
            let mut store = wasmtime::Store::new(&engine, operation.clone());
            let cleanup = async {
                let errors = drive_tool_finalization(
                    &mut store.as_context_mut(),
                    async { Ok(()) },
                    vec![
                        anyhow!("cleanup failure"),
                        anyhow::Error::new(WorkerExecutorError::oplog_fenced(
                            golem_common::model::AgentId::from_parts(7, 1),
                            1,
                            Some(2),
                        ))
                        .context("fenced cleanup"),
                        anyhow::Error::new(InterruptKind::EntityCancellation),
                    ],
                    |operation, error| {
                        let classified = durability::native_host_failure_for_operation::<Context>(
                            Some(operation.clone()),
                            error,
                            OplogIndex::INITIAL,
                            AgentMode::Durable,
                        );
                        Box::pin(async move {
                            classified.await;
                        })
                    },
                    |_| {},
                )
                .await;
                assert_eq!(errors.len(), 3);
                assert_eq!(errors[0].to_string(), "cleanup failure");
                assert_eq!(errors[1].to_string(), "fenced cleanup");
                // The retained HostedInstance classifies the collected errors again at
                // its boundary. Neither pass may wait for the terminal's own caller.
                durability::native_finalization_failures_for_operation::<Context>(
                    Some(operation.clone()),
                    errors,
                    OplogIndex::INITIAL,
                    AgentMode::Durable,
                )
                .await
            };
            let result = if cancelled {
                operation.resolve_cancel_with_cleanup(cleanup).await
            } else {
                operation
                    .resolve_ordinary_with_cleanup(terminal.clone(), cleanup)
                    .await
            };
            assert!(matches!(
                result,
                Err(WorkerExecutorError::Interrupted {
                    kind: InterruptKind::ShardLost,
                })
            ));
            match operation.winner_if_active().unwrap() {
                operation::ToolOperationWinner::Cancelled => assert!(cancelled),
                operation::ToolOperationWinner::Ordinary { _terminal } => {
                    assert!(!cancelled);
                    assert!(Arc::ptr_eq(&_terminal, &terminal));
                }
                _ => panic!("cleanup replaced the committed terminal"),
            }
            operation.settle().await.unwrap();
        }
    }

    #[test]
    #[timeout("10s")]
    async fn finalization_drives_pending_election_across_store_errors() {
        use golem_common::model::oplog::payload::types::{
            SerializableEntityBodyExecution, SerializableToolOperationTerminal,
            SerializableToolRpcError,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        type Operation = operation::OwnerToolOperation;
        struct FailTask(Arc<Notify>, anyhow::Error);
        impl FailTask {
            async fn run(
                self,
                _: &Accessor<Operation, HasSelf<Operation>>,
            ) -> wasmtime::Result<()> {
                self.0.notified().await;
                Err(wasmtime::Error::from_anyhow(self.1))
            }
        }
        struct ResolveTask(Operation, Arc<Notify>);
        impl ResolveTask {
            async fn run(
                self,
                _: &Accessor<Operation, HasSelf<Operation>>,
            ) -> wasmtime::Result<()> {
                self.1.notified().await;
                self.0
                    .resolve_ordinary(
                        Arc::new(SerializableToolOperationTerminal {
                            admission_refusal: None,
                            body_execution: SerializableEntityBodyExecution::Executed,
                            result: Err(SerializableToolRpcError::Cancelled).into(),
                        }),
                        operation::TerminalResolution::Committed,
                    )
                    .await
                    .unwrap();
                Ok(())
            }
        }

        for initial_error in [true, false] {
            let owner = operation::OwnerToolOperations::new();
            let make_operation = |start| {
                let template = operation::tests::replay_operation(start);
                owner
                    .create(template.context().clone())
                    .accept(template.invocation_id().unwrap())
                    .unwrap()
            };
            let operation = make_operation(2);
            let sibling = make_operation(3);
            assert!(sibling.begin_ordinary());
            let pending = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let completed = Arc::new(Notify::new());
            let classifications = Arc::new(AtomicUsize::new(0));
            let starts = Arc::new(AtomicUsize::new(0));
            let mut config = wasmtime::Config::new();
            config.concurrency_support(true);
            let engine = wasmtime::Engine::new(&config).unwrap();
            let mut store = wasmtime::Store::new(&engine, operation.clone());
            let retry_from = OplogIndex::from_u64(7);
            let failure = TerminalCallError::new(
                WorkerExecutorError::runtime("first Store failure"),
                DurableCallTrapContext { retry_from },
            )
            .into_marked_anyhow()
            .context("original failure context");
            let mut errors = Vec::new();
            store
                .run_concurrent(async |accessor| {
                    let task = ResolveTask(sibling.clone(), release.clone());
                    accessor
                        .spawn(async move |accessor| task.run(accessor).await)
                        .unwrap();
                    let task = FailTask(
                        pending.clone(),
                        anyhow::Error::new(WorkerExecutorError::unexpected_oplog_entry(
                            OplogIndex::from_u64(1),
                            "secondary",
                            "failure",
                        )),
                    );
                    accessor
                        .spawn(async move |accessor| task.run(accessor).await)
                        .unwrap();
                    if initial_error {
                        errors.push(failure);
                    } else {
                        let ready = Arc::new(Notify::new());
                        ready.notify_one();
                        let task = FailTask(ready, failure);
                        accessor
                            .spawn(async move |accessor| task.run(accessor).await)
                            .unwrap();
                    }
                })
                .await
                .unwrap();
            let finalization_completed = completed.clone();
            let finalization_classifications = classifications.clone();
            let errors = drive_tool_finalization(
                &mut store.as_context_mut(),
                async move {
                    if !initial_error {
                        finalization_completed.notified().await;
                    }
                    assert_eq!(finalization_classifications.load(Ordering::SeqCst), 2);
                    assert!(matches!(
                        operation.winner_if_active(),
                        Some(operation::ToolOperationWinner::Trap)
                    ));
                    operation.settle().await.unwrap();
                    Ok(())
                },
                errors,
                |operation, error| {
                    let secondary = error
                        .root_cause()
                        .downcast_ref::<WorkerExecutorError>()
                        .is_some_and(|error| {
                            matches!(error, WorkerExecutorError::UnexpectedOplogEntry { .. })
                        });
                    if secondary {
                        // Only the Store failure observed while election is pending may
                        // release the Store task which resolves the selecting terminal.
                        release.notify_one();
                    }
                    let classification = durability::native_host_failure_for_operation::<Context>(
                        Some(operation.clone()),
                        error,
                        OplogIndex::INITIAL,
                        AgentMode::Durable,
                    );
                    let pending = pending.clone();
                    let completed = completed.clone();
                    let classifications = classifications.clone();
                    let starts = starts.clone();
                    Box::pin(async move {
                        starts.fetch_add(1, Ordering::SeqCst);
                        tokio::pin!(classification);
                        std::future::poll_fn(|cx| {
                            let result = classification.as_mut().poll(cx);
                            if !secondary && result.is_pending() {
                                pending.notify_one();
                            }
                            result
                        })
                        .await;
                        if classifications.fetch_add(1, Ordering::SeqCst) == 1 {
                            completed.notify_one();
                        }
                    })
                },
                |_| {},
            )
            .await;
            assert_eq!(
                starts.load(Ordering::SeqCst),
                2,
                "classification must not restart"
            );
            assert_eq!(errors.len(), 2);
            assert_eq!(errors[0].to_string(), "original failure context");
            assert_eq!(
                find_durable_call_trap_context(&errors[0])
                    .unwrap()
                    .retry_from,
                retry_from
            );
            assert!(matches!(
                sibling.winner_if_active(),
                Some(operation::ToolOperationWinner::Ordinary { .. })
            ));
            sibling.settle().await.unwrap();
        }
    }

    #[test]
    #[timeout("10s")]
    async fn finalization_elects_store_failure_before_waiting_for_child_settlement() {
        let child = OplogIndex::from_u64(2);
        let operation = operation::tests::replay_operation(2);
        let started = Arc::new(Notify::new());
        type Operation = operation::OwnerToolOperation;
        struct FailTask(Arc<Notify>);
        impl FailTask {
            async fn run(
                self,
                _: &Accessor<Operation, HasSelf<Operation>>,
            ) -> wasmtime::Result<()> {
                self.0.notified().await;
                Err(wasmtime::Error::from_anyhow(anyhow!(
                    "secondary Store task"
                )))
            }
        }

        let mut config = wasmtime::Config::new();
        config.concurrency_support(true);
        let engine = wasmtime::Engine::new(&config).unwrap();
        let mut store = wasmtime::Store::new(&engine, operation.clone());
        let task = FailTask(started.clone());
        store
            .run_concurrent(async move |accessor| {
                accessor.spawn(async move |accessor| task.run(accessor).await)
            })
            .await
            .unwrap()
            .unwrap();
        let failure = TerminalCallError::new(
            WorkerExecutorError::unexpected_oplog_entry(
                OplogIndex::from_u64(1),
                "observation",
                "disposal",
            ),
            DurableCallTrapContext { retry_from: child },
        );
        let failed_runs = std::sync::atomic::AtomicUsize::new(0);
        let errors = drive_tool_finalization(
            &mut store.as_context_mut(),
            async move {
                // The speculative drain error must not have elected an owner failure.
                assert!(matches!(
                    operation.winner_if_active(),
                    Some(operation::ToolOperationWinner::Open)
                ));
                let mut winner = operation.subscribe();
                started.notify_one();
                winner
                    .wait_for(|winner| matches!(winner, operation::ToolOperationWinner::Trap))
                    .await
                    .unwrap();
                operation.settle().await.unwrap();
                Ok(())
            },
            vec![failure.into()],
            |operation, error| {
                let classified = durability::native_host_failure_for_operation::<Context>(
                    Some(operation.clone()),
                    error,
                    OplogIndex::INITIAL,
                    AgentMode::Durable,
                );
                Box::pin(async move {
                    classified.await;
                })
            },
            |_| {
                failed_runs.fetch_add(1, Ordering::Relaxed);
            },
        )
        .await;
        assert_eq!(errors.len(), 2);
        assert_eq!(
            failed_runs.load(Ordering::Relaxed),
            1,
            "only the Store task failed a run; the drain error came from before"
        );
        assert!(matches!(
            errors[0].root_cause().downcast_ref::<WorkerExecutorError>(),
            Some(WorkerExecutorError::UnexpectedOplogEntry { .. })
        ));
        assert_eq!(
            find_durable_call_trap_context(&errors[0])
                .unwrap()
                .retry_from,
            child
        );
        assert!(store.data().winner_if_active().is_none());
    }

    #[test]
    #[timeout("10s")]
    async fn finalization_entity_boundary_keeps_shard_loss_after_closed_admission() {
        let operation = operation::tests::replay_operation(2);
        assert!(operation.select_trap(crate::model::TrapType::Exit).await);
        let result = durability::native_finalization_failures_for_operation::<Context>(
            Some(operation.clone()),
            vec![
                anyhow::Error::new(WorkerExecutorError::oplog_fenced(
                    golem_common::model::AgentId::from_parts(7, 2),
                    1,
                    Some(2),
                ))
                .context("fenced cleanup"),
                anyhow::Error::new(InterruptKind::EntityCancellation),
            ],
            OplogIndex::INITIAL,
            AgentMode::Durable,
        )
        .await;
        assert!(matches!(
            result,
            Err(WorkerExecutorError::Interrupted {
                kind: InterruptKind::ShardLost
            })
        ));
        operation.settle().await.unwrap();
    }

    #[test]
    #[timeout("10s")]
    async fn finalization_infrastructure_failures_do_not_elect_owner_failure() {
        for error in [
            WorkerExecutorError::unexpected_oplog_entry(
                OplogIndex::from_u64(1),
                "observation",
                "disposal",
            ),
            WorkerExecutorError::recovery_required("retry read"),
        ] {
            let operation = operation::tests::replay_operation(2);
            let result = durability::native_finalization_failures_for_operation::<Context>(
                Some(operation.clone()),
                vec![anyhow::Error::new(error)],
                OplogIndex::INITIAL,
                AgentMode::Durable,
            )
            .await;
            assert!(matches!(
                result,
                Err(WorkerExecutorError::UnexpectedOplogEntry { .. }
                    | WorkerExecutorError::RecoveryRequired { .. })
            ));
            assert!(matches!(
                operation.winner_if_active(),
                Some(operation::ToolOperationWinner::Open)
            ));
            assert!(operation.select_trap(crate::model::TrapType::Exit).await);
            operation.settle().await.unwrap();
        }
    }
}

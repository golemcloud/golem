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

//! Runs one RDBMS operation as an asynchronous guest import in the lane of its resource.
//!
//! The guest import takes its [`LaneTicket`] before its first await, starts its durable call and,
//! for a live call, waits for its turn. A guest that drops the operation while it waits queues
//! its `Cancelled` and gives its place up; the operation never reaches the database, and the next
//! holder of the lane makes the `Cancelled` durable before it takes effect (see
//! [`record_queued_drops`]). At its turn the operation moves
//! into a store task that owns the database call, its in-function retries and its `End`: a guest
//! that drops the operation after that point does not stop it, and the completion is recorded as
//! discarded. The task gives the turn up only after the `End` is appended, so the operations of
//! one lane reach the database in the order of their terminals.
//!
//! In replay, an operation with a recorded terminal gives up its place as soon as its terminal is
//! known; only an operation that its recorded run did not finish waits for its turn.

use super::classify_rdbms_error;
use super::lane::{LaneLease, LaneTicket};
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::attribution::with_import_access;
use crate::durable_host::concurrent::{
    AccessClaimOptions, AccessPermissionCheck, Cancellable, CompletionDelivery,
    DeferredCallReplayOutcome, DurableCallSession, drain_dropped_call_events_access,
};
use crate::durable_host::durability::InternalRetryResult;
use crate::services::HasWorker;
use crate::services::oplog::CommitLevel;
use crate::services::rdbms::RdbmsError;
use crate::workerctx::WorkerCtx;
use futures::future::BoxFuture;
use golem_common::model::OplogIndex;
use golem_common::model::card::PermissionTarget;
use golem_common::model::oplog::{DurableFunctionType, HostPayloadPair};
use golem_common::model::retry_policy::RetryProperties;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::sync::Arc;
use tokio::sync::oneshot;
use wasmtime::component::{Accessor, HasData, HasSelf};

pub(super) type RdbmsAccessor<U, Ctx> = Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>;

/// The permission check of a new operation: its targets, or the worded denial when they cannot
/// be determined, and the wording of a denial that the check makes.
pub(super) struct Admission {
    pub targets: Result<Vec<PermissionTarget>, String>,
    pub describe_denial: Box<dyn FnOnce(String) -> String + Send + Sync>,
}

/// How replay completes an operation that its recorded run started but did not finish.
pub(super) enum Repair<Resp> {
    /// Runs the operation again.
    RunAgain,
    /// Completes it with this typed loss: the resource it ran on is gone after reconstruction.
    Lost(Resp),
}

/// One operation of a resource's lane.
pub(super) struct LaneCall<Pair: HostPayloadPair> {
    pub ticket: LaneTicket,
    pub request: Pair::Req,
    pub function_type: DurableFunctionType,
    pub options: AccessClaimOptions,
    pub admission: Option<Admission>,
    pub denied: fn(&Pair::Req, &str) -> Pair::Resp,
    pub repair: Repair<Pair::Resp>,
    pub companion: Option<Companion>,
    /// Returns the turn with the response instead of giving it up after the `End`, for an
    /// operation whose continuation must still run in the lane.
    pub keep_turn: bool,
}

/// The database call of a live operation; it may run several times when the retry policy retries
/// it in the function.
pub(super) type Runner<Resp> =
    Box<dyn Fn() -> BoxFuture<'static, Result<Resp, RdbmsError>> + Send + Sync>;

/// The turn of a transaction that a stream operation holds besides the stream's own turn, while
/// the driver keeps the transaction's connection for the open stream.
pub(super) type HeldLease = Arc<std::sync::Mutex<Option<LaneLease>>>;

/// A second lane an operation waits in after its own turn.
pub(super) enum Companion {
    /// Waits for the turn and keeps it in `slot` after the operation, while `needed` holds at the
    /// operation's turn; otherwise gives the place up.
    Hold {
        ticket: LaneTicket,
        slot: HeldLease,
        needed: Box<dyn Fn() -> bool + Send>,
    },
    /// Holds the turn for this operation only.
    ForCall(LaneTicket),
}

/// The database side of a live operation. `connect` runs once; its failure is the operation's
/// result, without in-function retry. `prepare` runs on the Store at the operation's turn, so it
/// sees the resource as the earlier operations of the lane left it, and returns the database
/// call; its failure is the result too. `retry` is `None` for an operation that must not run
/// twice.
pub(super) struct LiveOperation<Ctx: WorkerCtx, Resp> {
    pub connect: Option<BoxFuture<'static, Result<(), RdbmsError>>>,
    pub prepare: Prepare<Ctx, Resp>,
    pub fail: fn(RdbmsError) -> Resp,
    pub retry: Option<RetryProperties>,
    /// Commits the `Start` before the database call, for an operation whose later children
    /// name it as their parent.
    pub commit_start: bool,
    /// Runs after the `End` is appended and before the lane moves on.
    pub finish: Option<Finish<Resp>>,
}

/// Builds the database call of a live operation on the Store; see [`LiveOperation::prepare`].
pub(super) type Prepare<Ctx, Resp> =
    Box<dyn FnOnce(&mut DurableWorkerCtx<Ctx>) -> Result<Runner<Resp>, RdbmsError> + Send>;

/// Observes the response of a live operation; see [`LiveOperation::finish`].
pub(super) type Finish<Resp> = Box<dyn FnOnce(&Resp) + Send>;

/// The response of an operation, with the token that delivers it to the guest. The caller runs
/// the deterministic continuation of the response (new resources, value conversions) and then
/// delivers it with [`CompletionDelivery::deliver_at_accessor_terminal`].
pub(super) struct Completed<Resp> {
    pub response: Resp,
    pub delivery: CompletionDelivery,
    pub start_index: OplogIndex,
    /// The operation's `Start` was recorded before this run: its resources are reconstructed.
    pub replayed: bool,
    /// The lane turn of a live operation that keeps it (see [`LaneCall::keep_turn`]).
    pub turn: Option<LaneLease>,
}

impl<Pair> LaneCall<Pair>
where
    Pair: HostPayloadPair + Send + Sync + 'static,
    Pair::Req: Clone + Send + 'static,
    Pair::Resp: Send + Sync + 'static,
{
    pub(super) async fn run<U, Ctx>(
        self,
        accessor: &RdbmsAccessor<U, Ctx>,
        operation: LiveOperation<Ctx, Pair::Resp>,
    ) -> anyhow::Result<Completed<Pair::Resp>>
    where
        U: Send + 'static,
        Ctx: WorkerCtx,
    {
        let LaneCall {
            ticket,
            request,
            function_type,
            mut options,
            admission,
            denied,
            repair,
            companion,
            keep_turn,
        } = self;
        let decision = admission.map(|admission| {
            let (check, decision) = AccessPermissionCheck::new(admission.targets);
            options.permission_check = Some(check.describing_denial(admission.describe_denial));
            decision
        });
        let mut call = DurableCallSession::<Pair, Cancellable>::start_access_with_options(
            accessor,
            accessor.getter(),
            function_type,
            options,
            request.clone(),
        )
        .await?;
        let denial = match decision {
            Some(decision) => decision
                .await
                .map_err(|_| {
                    WorkerExecutorError::runtime(
                        "durable call start lost its authorization decision",
                    )
                })?
                .and_then(|decision| decision.err()),
            None => None,
        };

        let start_index = call.start_index();
        let replayed = !call.is_live();
        let completed = move |(response, delivery)| Completed {
            response,
            delivery,
            start_index,
            replayed,
            turn: None,
        };
        if call.is_live()
            && let Some(denial) = denial
        {
            drop((ticket, companion));
            return Ok(completed(
                call.complete_access_deferred(
                    accessor,
                    accessor.getter(),
                    denied(&request, &denial),
                )
                .await?,
            ));
        }

        if !call.is_live() {
            // A call recorded `Cancelled` parks inside the replay with its place in the lane
            // until the guest drops it again. That is the order the recorded run had: it was
            // cancelled while it waited, so every later operation of the lane waited behind it
            // until the same drop.
            match call
                .replay_access_deferred(accessor, accessor.getter())
                .await?
            {
                DeferredCallReplayOutcome::Replayed(response, delivery) => {
                    drop(companion);
                    // An operation whose continuation runs in the lane keeps its place for the
                    // continuation, in replay as live.
                    let turn = if keep_turn {
                        Some(ticket.ready().await)
                    } else {
                        drop(ticket);
                        None
                    };
                    return Ok(Completed {
                        turn,
                        ..completed((response, delivery))
                    });
                }
                DeferredCallReplayOutcome::Incomplete(live) => match repair {
                    Repair::Lost(loss) => {
                        drop((ticket, companion));
                        return Ok(completed(
                            live.complete_access_deferred(accessor, accessor.getter(), loss)
                                .await?,
                        ));
                    }
                    Repair::RunAgain => call = live,
                },
            }
        }

        // The session is declared before the turns. A guest drop while the operation waits
        // queues its `Cancelled` and gives up its place in the lane. The next operation of the
        // lane drains the queued drops, and commits what it drained, before it reaches the
        // database. So a cancelled operation is recorded before any later operation of its
        // resource takes effect.
        struct Waiting<S, R> {
            call: Option<S>,
            ready: std::pin::Pin<Box<R>>,
        }
        let mut waiting = Waiting {
            call: Some(call),
            ready: Box::pin(async move {
                let lease = ticket.ready().await;
                let for_call = match companion {
                    None => None,
                    Some(Companion::ForCall(ticket)) => Some(ticket.ready().await),
                    Some(Companion::Hold {
                        ticket,
                        slot,
                        needed,
                    }) => {
                        if needed() {
                            let held = ticket.ready().await;
                            *slot.lock().unwrap() = Some(held);
                        }
                        None
                    }
                };
                (lease, for_call)
            }),
        };
        let lease = (&mut waiting.ready).await;
        let call = waiting.call.take().expect("the session waits for its turn");

        let (sender, receiver) = oneshot::channel();
        let (activity, captured) = with_import_access(accessor, |mut access| {
            let ctx = access.get();
            (
                ctx.tail_work_tracker().activity(),
                ctx.attribution.capture(),
            )
        });
        accessor
            .spawn(async move |store: &RdbmsAccessor<U, Ctx>| {
                let _activity = activity;
                let result = captured.run(dispatch(store, call, operation)).await;
                let result = match result {
                    Ok((response, delivery)) => {
                        let (turn, for_call) = lease;
                        // The next operation of the lane runs only after this one's `End`
                        // is appended.
                        drop(for_call);
                        Ok((response, delivery, keep_turn.then_some(turn)))
                    }
                    Err(error) => {
                        // A failed operation traps the Store before its `End` is appended.
                        // The lane stays closed, so no later operation of the resource
                        // appends its `End` before this one is repaired.
                        std::mem::forget(lease);
                        Err(error)
                    }
                }
                .map(|(response, delivery, turn)| Completed {
                    turn,
                    ..completed((response, delivery))
                });
                match sender.send(result) {
                    Ok(()) => Ok(()),
                    // The guest dropped the operation; a failure that would have reached it
                    // traps the Store instead.
                    Err(Err(error)) => Err(wasmtime::Error::from_anyhow(error)),
                    Err(Ok(_dropped_completion)) => Ok(()),
                }
            })
            .map_err(anyhow::Error::from)?;
        let completed: anyhow::Result<Completed<Pair::Resp>> = receiver.await.map_err(|_| {
            anyhow::Error::from(WorkerExecutorError::runtime(
                "RDBMS operation task ended without a result",
            ))
        })?;
        completed
    }
}

async fn dispatch<U, Ctx, Pair>(
    store: &RdbmsAccessor<U, Ctx>,
    mut call: DurableCallSession<Pair, Cancellable>,
    operation: LiveOperation<Ctx, Pair::Resp>,
) -> anyhow::Result<(Pair::Resp, CompletionDelivery)>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    Pair: HostPayloadPair,
{
    let LiveOperation {
        connect,
        prepare,
        fail,
        retry,
        commit_start,
        finish,
    } = operation;
    if let Err(error) =
        record_queued_drops(store, store.getter(), commit_start && call.is_persisted()).await
    {
        call.abandon_for_trap();
        return Err(error);
    }
    let connected = match connect {
        Some(connect) => connect.await,
        None => Ok(()),
    };
    let result = match connected
        .and_then(|()| with_import_access(store, |mut access| prepare(access.get())))
    {
        Err(error) => Err(error),
        Ok(run) => run_with_retry(store, &mut call, &run, retry.as_ref()).await?,
    };
    let response = result.unwrap_or_else(fail);
    let completed = call
        .complete_access_deferred(store, store.getter(), response)
        .await;
    if let (Ok((response, _)), Some(finish)) = (&completed, finish) {
        finish(response);
    }
    Ok(completed?)
}

/// Makes the `Cancelled` of every operation the guest dropped while it waited durable, and
/// commits the oplog when it recorded one or when `commit` asks for it. Every holder of a lane
/// calls it at its turn, before its database effect: a drop gives its place in the lane up at
/// once but only queues its `Cancelled`, so without this a later operation of the same resource
/// could take effect before the `Cancelled` is durable, and a crash in between would leave the
/// dropped operation incomplete, to be repaired after that later effect.
pub(super) async fn record_queued_drops<U, D, Ctx>(
    store: &Accessor<U, D>,
    get_ctx: fn(&mut U) -> &mut DurableWorkerCtx<Ctx>,
    commit: bool,
) -> anyhow::Result<()>
where
    U: 'static,
    D: HasData + ?Sized,
    Ctx: WorkerCtx,
{
    let drained = drain_dropped_call_events_access(store, get_ctx).await?;
    if commit || drained > 0 {
        let worker = store.with(|mut access| get_ctx(access.data_mut()).public_state.worker());
        worker
            .commit_oplog_and_update_state(CommitLevel::Always)
            .await?;
    }
    Ok(())
}

async fn run_with_retry<U, Ctx, Pair>(
    store: &RdbmsAccessor<U, Ctx>,
    call: &mut DurableCallSession<Pair, Cancellable>,
    run: &Runner<Pair::Resp>,
    retry: Option<&RetryProperties>,
) -> anyhow::Result<Result<Pair::Resp, RdbmsError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    Pair: HostPayloadPair,
{
    Ok(loop {
        let result = run().await;
        let Some(properties) = retry else {
            break result;
        };
        match call
            .try_trigger_retry_or_loop_context(
                store,
                store.getter(),
                &result,
                classify_rdbms_error,
                properties.clone(),
            )
            .await?
        {
            InternalRetryResult::Persist => break result,
            InternalRetryResult::RetryInternally => continue,
        }
    })
}

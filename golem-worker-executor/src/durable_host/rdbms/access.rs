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

//! Runs RDBMS imports through shared concurrent durability. A Store task owns dispatched
//! database work through its durable completion, even when the guest discards the result.

use super::classify_rdbms_error;
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::attribution::with_import_access;
use crate::durable_host::concurrent::{
    AccessClaimOptions, AccessPermissionCheck, Cancellable, CompletionDelivery,
    DeferredCallReplayOutcome, DurableCallSession, PermissionTargets,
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
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;
use wasmtime::component::{Accessor, HasSelf};

pub type RdbmsAccessor<U, Ctx> = Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>;

/// The permission check of a new operation: its targets, or the worded denial when they cannot
/// be determined, and the wording of a denial that the check makes.
pub struct Admission {
    pub targets: Result<Vec<PermissionTarget>, String>,
    pub describe_denial: Box<dyn FnOnce(String) -> String + Send + Sync>,
}

/// How replay completes an operation that its recorded run started but did not finish.
pub enum Repair<Resp> {
    /// Runs the operation again.
    RunAgain,
    /// Completes it with this typed loss: the resource it ran on is gone after reconstruction.
    Lost(Resp),
}

/// One durable database operation.
pub struct RdbmsCall<Pair: HostPayloadPair> {
    pub request: Pair::Req,
    pub function_type: DurableFunctionType,
    pub options: AccessClaimOptions,
    /// Runs in the operation's start, and only for a new operation. The start belongs to a task
    /// that the guest cannot cancel, so the oplog records an operation that the guest drops while
    /// its admission waits, and replay finds it.
    pub admission: Option<BoxFuture<'static, Admission>>,
    pub denied: fn(&Pair::Req, &str) -> Pair::Resp,
    pub repair: Repair<Pair::Resp>,
}

/// The database call of a live operation; it may run several times when the retry policy retries
/// it in the function.
pub type Runner<Resp> = Box<dyn Fn() -> BoxFuture<'static, Result<Resp, RdbmsError>> + Send + Sync>;

/// The database side of a live operation. `connect` runs once; its failure is the operation's
/// result, without in-function retry. `prepare` runs on the Store and returns the database
/// call; its failure is the result too. `retry` is `None` for an operation that must not run
/// twice.
pub struct LiveOperation<Ctx: WorkerCtx, Resp> {
    pub connect: Option<BoxFuture<'static, Result<(), RdbmsError>>>,
    pub prepare: Prepare<Ctx, Resp>,
    pub fail: fn(RdbmsError) -> Resp,
    pub retry: Option<RetryProperties>,
    /// Commits the `Start` before the database call, for an operation whose later children
    /// name it as their parent.
    pub commit_start: bool,
}

/// Builds the database call of a live operation on the Store; see [`LiveOperation::prepare`].
pub type Prepare<Ctx, Resp> =
    Box<dyn FnOnce(&mut DurableWorkerCtx<Ctx>) -> Result<Runner<Resp>, RdbmsError> + Send>;

/// The response of an operation, with the token that delivers it to the guest. The caller runs
/// the deterministic continuation of the response (new resources, value conversions) and then
/// delivers it with [`CompletionDelivery::deliver_at_accessor_terminal`].
pub struct Completed<Resp> {
    pub response: Resp,
    pub delivery: CompletionDelivery,
    pub start_index: OplogIndex,
    /// The operation's `Start` was recorded before this run: its resources are reconstructed.
    pub replayed: bool,
}

impl<Pair> RdbmsCall<Pair>
where
    Pair: HostPayloadPair + Send + Sync + 'static,
    Pair::Req: Clone + Send + 'static,
    Pair::Resp: Send + Sync + 'static,
{
    pub async fn run<U, Ctx>(
        self,
        accessor: &RdbmsAccessor<U, Ctx>,
        operation: LiveOperation<Ctx, Pair::Resp>,
    ) -> anyhow::Result<Completed<Pair::Resp>>
    where
        U: Send + 'static,
        Ctx: WorkerCtx,
    {
        let RdbmsCall {
            request,
            function_type,
            mut options,
            admission,
            denied,
            repair,
        } = self;
        let decision = admission.map(|admission| {
            let describe_denial = Arc::new(Mutex::new(None));
            let described = describe_denial.clone();
            let targets = PermissionTargets::deferred(async move {
                let admission = admission.await;
                *describe_denial.lock().unwrap() = Some(admission.describe_denial);
                Ok(admission.targets)
            });
            let (check, decision) = AccessPermissionCheck::with_targets(targets);
            options.permission_check =
                Some(
                    check.map_denial(move |denial| match described.lock().unwrap().take() {
                        Some(describe) => describe(denial),
                        None => denial,
                    }),
                );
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
        };
        if call.is_live()
            && let Some(denial) = denial
        {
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
            match call
                .replay_access_deferred(accessor, accessor.getter())
                .await?
            {
                DeferredCallReplayOutcome::Replayed(response, delivery) => {
                    return Ok(completed((response, delivery)));
                }
                DeferredCallReplayOutcome::Incomplete(live) => match repair {
                    Repair::Lost(loss) => {
                        return Ok(completed(
                            live.complete_access_deferred(accessor, accessor.getter(), loss)
                                .await?,
                        ));
                    }
                    Repair::RunAgain => call = live,
                },
            }
        }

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
                let result = result.map(completed);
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
    } = operation;
    if commit_start && call.is_persisted() {
        let worker = store.with(|mut access| access.get().public_state.worker());
        if let Err(error) = worker
            .commit_oplog_and_update_state(CommitLevel::Always)
            .await
        {
            call.abandon_for_trap();
            return Err(error.into());
        }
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
    Ok(call
        .complete_access_deferred(store, store.getter(), response)
        .await?)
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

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

//! The worker-state actor: owns the worker state that escapes the wasm store's exclusive
//! `&mut WorkerCtx` discipline and is therefore shared with `'static` host futures.
//!
//! Host code reaches this state from three execution contexts that must never block each other
//! through shared lock ownership:
//!
//! * futures polled by wasmtime's store event loop (concurrent p3 durable host calls),
//! * host code running on wasm fibers that suspend while *keeping the store* (async libcalls
//!   such as the `memory.grow` resource limiter), and
//! * independent tokio tasks (the invocation loop, gRPC handlers, background services).
//!
//! While a store-keeping fiber is suspended, the event loop cannot poll any store-polled future
//! (wasmtime's documented store-blocking limitation, wasmtime#11869/#11870). Tokio's fair locks
//! hand ownership to a queued waiter at wake time, *before it is polled*, so a store-polled
//! future that merely queues on a shared lock can become its unpollable owner and wedge the
//! whole store. The actor shape eliminates this class by construction: callers only send jobs
//! over a channel and await oneshot replies, which never make an unpolled caller the owner of
//! anything, and the actor tasks (polled directly by tokio) always make progress.
//!
//! The actor runs **two independent job queues** because their deadlock disciplines differ:
//!
//! * The **status queue** serializes the oplog-commit + status-fold transaction (previously
//!   guarded by the `update_state_lock` mutex). Its task must never await anything completed by
//!   a store event loop and must never take the worker lifecycle lock: callers holding that lock
//!   await status jobs (e.g. `Worker::add_and_commit_oplog_internal`), so taking it here would
//!   deadlock. It only performs oplog-actor roundtrips, storage/network IO, and lock-free status
//!   publication.
//! * The **lifecycle queue** runs notification and memory-accounting jobs. Jobs that take the
//!   worker lifecycle-state lock are fire-and-forget. Ordered oplog entries are awaitable but
//!   never take that lock, so a lifecycle-state-lock holder never waits on a lifecycle operation
//!   that needs the same lock. A cancellation-safe status transaction may own guards acquired by
//!   its caller, but the status task never acquires those locks itself.
//!
//! The status task is also the **only writer** of the worker's published status
//! (`last_known_status`, an `ArcSwap`) and its `detached` flag; every other component reads them
//! lock-free.

use super::acceptance::accept_pending_invocation;
use super::lifecycle::UpdateRefusal;
use super::owner_wallet::{CardEventBoundary, OwnerWallet, WalletCommit, WalletPublicationFailure};
use super::snapshot_selection::{kept_rejections, persisted_rejections};
use super::status::{
    StatusError, StatusOplogReader, calculate_status_with_reader, fold_committed_status,
};
use super::status_flusher::{AgentStatusFlusher, FlushReason};
use super::{
    PendingMemoryGrowth, RetirementReason, UnloadReason, Worker, WorkerCommand, WorkerInstance,
    WorkerLifecycle, WorkerStatusMetric,
};
use crate::services::agent_filesystem_snapshots::ConfirmOutcome;
use crate::services::linear_memory::LinearMemoryTracker;
use crate::services::oplog::{
    CommitLevel, Oplog, OplogError, OplogFence, OplogOps, OplogRefusal, UnreadableOplog,
};
use crate::services::rpc::awaited_rpc::{VerifiedAwaitedRpc, VerifiedDroppedRpc, read_observation};
use crate::services::worker::DefaultWorkerService;
use crate::services::{
    All, HasActiveAgents, HasConfig, HasSchedulerService, HasShardService, HasWorkerService,
};
use crate::workerctx::WorkerCtx;
use arc_swap::ArcSwap;

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use golem_common::model::InterruptKind;
use golem_common::model::InvocationId;
use golem_common::model::account::AccountId;
use golem_common::model::agent::{AgentMode, FinishedTarget, WebhookState};
use golem_common::model::caller::Caller;
use golem_common::model::oplog::{
    AwaitedRpcBinding, AwaitedRpcRecord, DroppedRpcCancelDisposition, DurableStreamEventSummary,
    FilesystemSnapshotName, OplogEntry, OplogIndex,
};
use golem_common::model::{
    AgentFingerprint, AgentInvocation, AgentInvocationOutput, AgentStatus, AgentStatusRecord,
    OwnedAgentId, ScheduledAction, Timestamp,
};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::any::Any;
use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::{Mutex, OwnedMutexGuard, mpsc, oneshot};
use tracing::{debug, warn};
use uuid::Uuid;

mod dropped_rpc;
pub use dropped_rpc::PendingRpcCancellation;

/// The last owner releases actor accounting, including when a detached admission task ends.
/// Its sender addresses only the actor generation that issued the grant.
pub struct InvocationAdmission {
    token: Uuid,
    invocation_id: InvocationId,
    release: mpsc::UnboundedSender<StatusJob>,
}

impl Drop for InvocationAdmission {
    fn drop(&mut self) {
        let _ = self
            .release
            .send(StatusJob::ReleaseInvocationAdmission { token: self.token });
    }
}

struct ActiveInvocationAdmission {
    invocation_id: InvocationId,
    /// The reservation whose binding the admission's awaited RPC proof matched. An entry never
    /// changes, so an equal index later means the same binding.
    reservation_index: Option<OplogIndex>,
}

#[derive(Debug, PartialEq)]
pub enum InvocationObservation {
    Observed(Box<AgentInvocationOutput>),
    UseOwnInvocation,
}

/// Handle to the worker-state actor's two job queues. Dropping it requests ordered shutdown.
pub(super) struct WorkerStateActor<Ctx: WorkerCtx> {
    commit: Arc<OwnerCommitController>,
    lifecycle_jobs: mpsc::UnboundedSender<LifecycleJob<Ctx>>,
    stop: Arc<WorkerStateActorStop>,
    owned_agent_id: OwnedAgentId,
}

/// Resolves with the result of both actor tasks once they have exited. It holds neither the
/// actors nor their oplog.
pub(crate) type WorkerStateActorCompletion = Shared<BoxFuture<'static, Result<(), String>>>;

/// Cold shutdown control retained until both actors have actually exited. Oplog generations
/// may register a Weak handle without owning the actors or their oplog through pending jobs.
pub(crate) struct WorkerStateActorStop {
    request: Box<dyn Fn() + Send + Sync>,
    completion: WorkerStateActorCompletion,
}

impl WorkerStateActorStop {
    fn new(
        request: impl Fn() + Send + Sync + 'static,
        lifecycle_task: tokio::task::JoinHandle<()>,
        status_jobs: mpsc::UnboundedSender<StatusJob>,
        status_task: tokio::task::JoinHandle<()>,
        finish_status: impl Future<Output = ()> + Send + 'static,
    ) -> Arc<Self> {
        let (done, completion) = oneshot::channel();
        let stop = Arc::new(Self {
            request: Box::new(request),
            completion: async move {
                completion.await.unwrap_or_else(|_| {
                    Err("Worker state actor completion driver ended without a result".into())
                })
            }
            .boxed()
            .shared(),
        });
        tokio::spawn({
            let stop = stop.clone();
            async move {
                let lifecycle_result = lifecycle_task.await;
                // Lifecycle work can submit status jobs. Even a lifecycle panic must let
                // previously accepted status work finish before the status actor exits.
                let _ = status_jobs.send(StatusJob::Stop);
                let status_result = status_task.await;
                finish_status.await;
                let result = match (lifecycle_result, status_result) {
                    (Ok(()), Ok(())) => Ok(()),
                    (Err(error), Ok(())) => Err(format!("Worker lifecycle actor failed: {error}")),
                    (Ok(()), Err(error)) => Err(format!("Worker status actor failed: {error}")),
                    (Err(lifecycle), Err(status)) => Err(format!(
                        "Worker lifecycle actor failed: {lifecycle}; worker status actor failed: {status}"
                    )),
                };
                let _ = done.send(result);
                drop(stop);
            }
        });
        stop
    }

    /// The caller must stop external producers before requesting the FIFO drain.
    pub fn request_stop(&self) {
        (self.request)();
    }

    /// Observes actual completion without initiating shutdown. Errors still mean both tasks exited.
    pub async fn wait(&self) -> Result<(), String> {
        self.completion.clone().await
    }

    /// The completion, which stays observable after this handle is dropped.
    pub(crate) fn completion(&self) -> WorkerStateActorCompletion {
        self.completion.clone()
    }

    /// The caller must not hold the WorkerInstance mutex while joining. A cold oplog lifecycle
    /// guard may remain held. Cancellation does not abandon the shared shutdown driver.
    pub async fn stop_and_wait(&self) -> Result<(), String> {
        self.request_stop();
        self.wait().await
    }
}

/// Owner-scoped handle for serializing oplog commits with status publication.
///
/// The controller communicates with the independently-polled status actor and never acquires the
/// primary Store or the worker lifecycle-state lock. Primary and entity Stores can therefore
/// commit the shared owner oplog while another Store is suspended in a guest call.
pub(crate) struct OwnerCommitController {
    status_jobs: mpsc::UnboundedSender<StatusJob>,
    owned_agent_id: OwnedAgentId,
}

/// The storage or ordered-handoff milestone, answered before the status fold.
pub enum CommitReceipt {
    /// Signalled when storage or handoff succeeds, also when report collection fails.
    /// Dropped when storage refuses the commit.
    Plain(oneshot::Sender<()>),
    /// Answers storage or handoff success, or its typed refusal. A report or rebuild failure
    /// is returned by the full transaction instead.
    Refusable(oneshot::Sender<Result<(), OplogRefusal>>),
}

impl CommitReceipt {
    fn committed(self) {
        match self {
            Self::Plain(receipt) => {
                let _ = receipt.send(());
            }
            Self::Refusable(receipt) => {
                let _ = receipt.send(Ok(()));
            }
        }
    }

    fn refused(self, refusal: &OplogRefusal) {
        if let Self::Refusable(receipt) = self {
            let _ = receipt.send(Err(refusal.clone()));
        }
    }
}

/// What the commit of an appended entry stored.
pub enum StoredAppend {
    /// The commit stored the entry at this index, and the status after the commit was read.
    Reported(OplogIndex),
    /// The commit stored the entry, but the status after the commit did not read.
    Unreported(UnreadableOplog),
}

impl StoredAppend {
    /// The rule for the storage stage of an append at `index`. An `Unreadable` refusal comes
    /// after a commit that stored the entry, so only its report failed. Every other refusal
    /// stored nothing, and this returns it.
    pub(super) fn of_commit<T>(
        index: OplogIndex,
        commit: Result<T, OplogRefusal>,
    ) -> Result<Self, OplogRefusal> {
        match commit {
            Ok(_) => Ok(Self::Reported(index)),
            Err(OplogRefusal::Unreadable(unreadable)) => Ok(Self::Unreported(unreadable)),
            Err(refusal) => Err(refusal),
        }
    }
}

pub(super) enum InvocationAppendOutcome {
    /// The status changed after the caller read it; the caller looks up its key again.
    Retry,
    Appended(StoredAppend),
}

pub(super) enum DeliveryAppendOutcome {
    /// The invocation results changed, or another send stored the delivery, after the caller
    /// looked it up; the caller looks it up again.
    Retry,
    Decided(SendOutcome),
}

/// A send job that failed.
#[derive(Debug)]
pub(super) enum SendAppendError {
    /// The job failed before the append, so no entry holds the send and its upload can go.
    NotStored(WorkerExecutorError),
    /// The append or its commit failed. The commit can still have stored the send, so its
    /// upload stays.
    MaybeStored(WorkerExecutorError),
}

/// The invocation result generations of the status in which a caller looked up a delivery.
#[derive(Clone, Copy, Debug)]
pub(super) struct ResultGenerations {
    pub change: u64,
    pub revert: u64,
}

impl ResultGenerations {
    pub(super) fn of(status: &AgentStatusRecord) -> Self {
        Self {
            change: status.invocation_results.change_generation(),
            revert: status.invocation_results.revert_generation(),
        }
    }
}

/// The webhook or the promise of the owner that a send goes to.
#[derive(Clone, Copy, Debug)]
pub(crate) enum SendTarget {
    /// A delivery to the webhook `number`, as the pending invocation `invocation_id`.
    Webhook {
        number: u64,
        invocation_id: InvocationId,
    },
    Promise {
        number: u64,
    },
}

/// Why the owner did not accept a send.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendRefusal {
    UnknownWebhook,
    /// The webhook is closed, or it is a one-shot webhook that accepted its request.
    WebhookNotOpen(WebhookState),
    UnknownPromise,
    /// The promise holds the value of an earlier send.
    PromiseAlreadySent,
    /// The value does not match the schema of the promise.
    ValueDoesNotMatchSchema(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendOutcome {
    /// A commit stored the send in the owner's oplog.
    Accepted,
    /// The owner already holds this webhook delivery; nothing was appended.
    AlreadyAccepted,
    Refused(SendRefusal),
}

/// The outcome of a send to `target` that the owner's `status` decides without an append, or
/// `None` when the send is appended. A webhook delivery is checked for its invocation first, so
/// the repeated delivery of a one-shot webhook's request is not refused as a second request.
pub(super) fn send_decision(
    status: &AgentStatusRecord,
    target: &SendTarget,
) -> Option<SendOutcome> {
    match target {
        SendTarget::Webhook {
            number,
            invocation_id,
        } => {
            if status.invocation_results.contains_key(invocation_id)
                || status.is_executing(invocation_id)
                || status
                    .pending_invocations
                    .iter()
                    .any(|invocation| invocation.has_idempotency_key(invocation_id))
            {
                return Some(SendOutcome::AlreadyAccepted);
            }
            let state = match status.webhooks.get(number) {
                Some(webhook) => webhook.state,
                None => match status
                    .finished_targets
                    .get(*number)
                    .map(|record| &record.target)
                {
                    Some(FinishedTarget::Webhook(webhook)) => webhook.state,
                    _ => return Some(SendOutcome::Refused(SendRefusal::UnknownWebhook)),
                },
            };
            (state != WebhookState::Open)
                .then_some(SendOutcome::Refused(SendRefusal::WebhookNotOpen(state)))
        }
        SendTarget::Promise { number } => {
            if status.promises.contains_key(number) {
                return None;
            }
            match status
                .finished_targets
                .get(*number)
                .map(|record| &record.target)
            {
                Some(FinishedTarget::Promise(_)) => {
                    Some(SendOutcome::Refused(SendRefusal::PromiseAlreadySent))
                }
                _ => Some(SendOutcome::Refused(SendRefusal::UnknownPromise)),
            }
        }
    }
}

/// Whether a send to `target` that `send_decision` admits makes the recovery index track the
/// owner, when its `status` does not. The send keeps the folded status of the owner. A delivery
/// adds pending work that is due at once, and a promise value counts only after a `Suspend`
/// entry. A failed or exited owner is not started for either, and a never-live owner is started
/// only for a pending update.
pub(super) fn send_starts_tracking(status: &AgentStatusRecord, target: &SendTarget) -> bool {
    if status.never_live
        || matches!(
            status.status,
            golem_common::model::AgentStatus::Failed | golem_common::model::AgentStatus::Exited
        )
        || DefaultWorkerService::should_track_for_assignment_recovery(status)
    {
        return false;
    }
    match target {
        SendTarget::Webhook { .. } => true,
        SendTarget::Promise { .. } => status.suspend_index.is_some(),
    }
}

/// Whether a cancel request makes the recovery index track the owner, when its `status` does not.
/// A request counts as work to recover only after a `Suspend` entry.
pub fn cancel_request_starts_tracking(status: &AgentStatusRecord) -> bool {
    status.suspend_index.is_some()
        && !status.never_live
        && !DefaultWorkerService::should_track_for_assignment_recovery(status)
}

/// A request processed by the status task, which exclusively owns the commit + status-fold
/// transaction. Jobs are processed strictly in enqueue order, giving the same serialization the
/// former `update_state_lock` mutex provided — without lock-ownership handoff to potentially
/// unpollable callers.
enum StatusJob {
    Stop,
    BeginInvocationAdmission {
        invocation: Box<AgentInvocation>,
        evidence: Option<VerifiedAwaitedRpc>,
        release: mpsc::UnboundedSender<StatusJob>,
        done: oneshot::Sender<Result<Arc<InvocationAdmission>, WorkerExecutorError>>,
    },
    ReleaseInvocationAdmission {
        token: Uuid,
    },
    ValidateInvocationAdmission {
        admission: Arc<InvocationAdmission>,
        done: oneshot::Sender<Result<(), WorkerExecutorError>>,
    },
    ReserveAwaitedRpc {
        binding: Box<AwaitedRpcBinding>,
        _instance_guard: OwnedMutexGuard<WorkerLifecycle>,
        done: oneshot::Sender<Result<OplogIndex, WorkerExecutorError>>,
    },
    BindAwaitedRpc {
        binding: Box<AwaitedRpcBinding>,
        request: Box<golem_common::model::oplog::HostRequest>,
        done: oneshot::Sender<Result<OplogIndex, WorkerExecutorError>>,
    },
    RecordDroppedRpc {
        entry: Box<OplogEntry>,
        expected_binding: Option<OplogIndex>,
        _worker_keepalive: Arc<dyn Any + Send + Sync>,
        done: oneshot::Sender<Result<(), WorkerExecutorError>>,
    },
    ReconcileDroppedRpcs {
        epoch: golem_common::model::ShardEpoch,
        done: oneshot::Sender<Result<Vec<PendingRpcCancellation>, WorkerExecutorError>>,
    },
    AcknowledgeDroppedRpc {
        pending: PendingRpcCancellation,
        disposition: DroppedRpcCancelDisposition,
        done: oneshot::Sender<Result<(), WorkerExecutorError>>,
    },
    Revert {
        expected_tail: OplogIndex,
        entries: Vec<crate::services::oplog::DurableStreamOplogRecord>,
        pending_cancellation: bool,
        done: oneshot::Sender<Result<(), WorkerExecutorError>>,
    },
    CancelAwaitedRpc {
        evidence: VerifiedDroppedRpc,
        _instance_guard: OwnedMutexGuard<WorkerLifecycle>,
        done: oneshot::Sender<
            Result<(DroppedRpcCancelDisposition, Vec<InvocationId>), WorkerExecutorError>,
        >,
    },
    ObserveInvocation {
        admission: Arc<InvocationAdmission>,
        output: Box<AgentInvocationOutput>,
        done: oneshot::Sender<Result<InvocationObservation, WorkerExecutorError>>,
    },
    /// Commits the oplog and folds the newly committed entries into the published status.
    /// Replies with the current oplog index after the commit, or with the refusal when the oplog
    /// refused the commit.
    /// The actor queues lifecycle notification without awaiting the lifecycle lock, even if the
    /// caller has cancelled its receipt or full-transaction waiter.
    CommitAndUpdateState {
        level: CommitLevel,
        committed: Option<CommitReceipt>,
        done: oneshot::Sender<Result<OplogIndex, OplogRefusal>>,
    },
    /// Appends an entry and completes its commit + fold transaction even if the caller is
    /// cancelled. The caller-acquired guards remain owned by this job until the transaction ends.
    /// Replies with the refusal when the oplog has a new owner, so the caller never reports an
    /// entry as delivered that was not written.
    AppendAndCommitAttached {
        entry: Box<OplogEntry>,
        _worker_keepalive: Arc<dyn Any + Send + Sync>,
        _instance_guard: Option<OwnedMutexGuard<WorkerLifecycle>>,
        _card_event_boundary_guard: Option<OwnedMutexGuard<()>>,
        wallet_commit: Option<Box<WalletCommit>>,
        wallet_recovery: Option<Box<dyn FnOnce() + Send>>,
        done: oneshot::Sender<Result<(), WorkerExecutorError>>,
    },
    AppendInvocationIfVersion {
        entry: Box<OplogEntry>,
        /// Who started the invocation, for the acceptance hook.
        caller: Option<Box<Caller>>,
        admission: Option<Arc<InvocationAdmission>>,
        attachment: Option<Box<golem_common::model::durable_stream::StreamSessionAttachedRecord>>,
        idempotency_key: InvocationId,
        expected_result_generation: u64,
        expected_revert_generation: u64,
        append_admission: Option<Box<AppendAdmission>>,
        instance_guard: OwnedMutexGuard<WorkerLifecycle>,
        done: oneshot::Sender<Result<InvocationAppendOutcome, WorkerExecutorError>>,
    },
    /// Appends a send to a webhook or a promise and commits it, after `send_decision` admits it.
    /// The check and the append run in this one job, so of two sends to one promise only the
    /// first is appended. A failed owner keeps the send; it is not started for it. With
    /// `expected_results`, the job appends nothing and asks for a retry when the invocation
    /// results changed, or another send stored the delivery, after the caller looked it up.
    AppendSend {
        entry: Box<OplogEntry>,
        target: SendTarget,
        expected_results: Option<ResultGenerations>,
        instance_guard: OwnedMutexGuard<WorkerLifecycle>,
        done: oneshot::Sender<Result<DeliveryAppendOutcome, SendAppendError>>,
    },
    AppendManualUpdate {
        entry: Box<OplogEntry>,
        instance_guard: OwnedMutexGuard<WorkerLifecycle>,
        done: oneshot::Sender<Result<StoredAppend, WorkerExecutorError>>,
    },
    AppendFailure {
        entry: Box<OplogEntry>,
        done: oneshot::Sender<Result<OplogIndex, OplogError>>,
    },
    /// Folds the entries that the oplog committed by itself, on its commit threshold, into the
    /// published status. Commits nothing. The oplog queues it through its auto-commit listener.
    FoldAutoCommits,
    /// Observes completed projection work in FIFO order without committing buffered entries.
    Status {
        done: oneshot::Sender<Arc<AgentStatusRecord>>,
    },
    /// Observes completed projection work in FIFO order like `Status`, but first rebuilds a status
    /// that an earlier rebuild left detached. Replies with the refusal when the rebuild fails
    /// again, so no decision is taken from a status that is not a fold of the oplog.
    RepairedStatus {
        done: oneshot::Sender<Result<Arc<AgentStatusRecord>, OplogRefusal>>,
    },
    RecordPeriodicSnapshotRejections {
        rejected: HashSet<OplogIndex>,
        done: oneshot::Sender<Result<(), WorkerExecutorError>>,
    },
    RequestEntityCancel {
        scope: golem_common::model::InvocationCancelScope,
        requests: Arc<super::cancel_requests::CancelRequests>,
        done: oneshot::Sender<Result<(), WorkerExecutorError>>,
    },
    /// Writes the confirmation record of a filesystem snapshot when the last automatic snapshot
    /// record still has the name. The check and the append run in this one job, so no other
    /// status job runs between them. The job holds the instance guard of its caller until it
    /// ends, so the instance cannot stop while it runs, and it calls `on_confirmed` with the
    /// instance under that guard when it answers `Confirmed`.
    ConfirmFilesystemSnapshot {
        name: FilesystemSnapshotName,
        instance_guard: OwnedMutexGuard<WorkerLifecycle>,
        on_confirmed: OnConfirmed,
        done: oneshot::Sender<ConfirmOutcome>,
    },
}

/// What a confirmation does with the instance when it gives `Confirmed`, before the instance
/// guard is released.
pub(crate) type OnConfirmed = Box<dyn FnOnce(&WorkerInstance) + Send>;

/// A request processed by the lifecycle task. Notifications and ordinary growth persistence are
/// fire-and-forget. Ordered oplog entries await a reply but never take the worker's `instance`
/// lock, so it remains safe for store-polled callers.
enum LifecycleJob<Ctx: WorkerCtx> {
    Stop,
    Drain {
        done: oneshot::Sender<()>,
    },
    /// Wakes the invocation loop after a commit changed the published status.
    NotifyStatusChanged,
    RecoverWalletPublication {
        worker: Arc<Worker<Ctx>>,
    },
    /// Records a `GrowMemory` oplog hint after a guest growth has committed.
    GrowMemory {
        worker: Arc<Worker<Ctx>>,
        growth: Arc<PendingMemoryGrowth>,
    },
    ReconcileMemory {
        worker: Arc<Worker<Ctx>>,
        bytes: u64,
        done: oneshot::Sender<Result<(), WorkerExecutorError>>,
    },
    FinalizeInstantiationMemory {
        worker: Arc<Worker<Ctx>>,
        bytes: u64,
        delta: u64,
        done: oneshot::Sender<Result<(), WorkerExecutorError>>,
    },
    OrderedOplogEntry {
        worker: Arc<Worker<Ctx>>,
        entry: Box<OplogEntry>,
        wallet: Arc<OwnerWallet>,
        boundary: BoxFuture<'static, Result<Arc<CardEventBoundary>, WorkerExecutorError>>,
        done: oneshot::Sender<Result<(), WorkerExecutorError>>,
    },
    MemoryLimitExceeded {
        worker: Arc<Worker<Ctx>>,
        memory: LinearMemoryTracker,
    },
    MonthlyCapacityExhausted {
        worker: Arc<Worker<Ctx>>,
        target: Arc<super::monthly_limits::MonthlyWindowTarget>,
        capacity: crate::services::resource_limits::MonthlyCapacity,
    },
}

/// The state exclusively owned by the status task.
struct StatusState<Ctx: WorkerCtx> {
    deps: All<Ctx>,
    owned_agent_id: OwnedAgentId,
    fingerprint: AgentFingerprint,
    agent_mode: AgentMode,
    created_by: AccountId,
    standalone_invocation_id: Option<InvocationId>,
    oplog: Arc<dyn Oplog>,
    /// The published worker status. Written only by this task (and during worker construction,
    /// before the actor exists); read lock-free everywhere else.
    last_known_status: Arc<ArcSwap<AgentStatusRecord>>,
    /// Last committed prefix preceding the current invocation. Retained in memory only; repair
    /// validates it through the same Revert checks as persisted checkpoint baselines.
    invocation_start_status: arc_swap::ArcSwapOption<AgentStatusRecord>,
    /// Whether the published status is detached from the oplog (no longer incrementally
    /// foldable). Written only by this task; read lock-free elsewhere.
    detached: Arc<AtomicBool>,
    metrics_status: Arc<WorkerStatusMetric>,
    status_flusher: Arc<AgentStatusFlusher>,
    /// Monotonically publishes committed authority changes after the matching
    /// status fold. Live host-call authorization uses this as its lock-free
    /// invalidation signal.
    published_authority_generation: Arc<AtomicU64>,
    /// The auto-commit listener of the oplog, which holds it weakly. Owned here so that it lives
    /// exactly as long as this task.
    _auto_commit_listener: Arc<dyn Fn() + Send + Sync>,
}

impl<Ctx: WorkerCtx> Drop for WorkerStateActor<Ctx> {
    fn drop(&mut self) {
        self.stop.request_stop();
    }
}

/// The error a refused append or commit replies with. A fence has already spawned the retirement
/// inside the actor, and a failed archive write refuses every later write of the agent, so the
/// caller only needs an error it will not mistake for a delivered entry.
fn refused_error(refusal: &OplogRefusal) -> WorkerExecutorError {
    WorkerExecutorError::from(refusal.clone())
}

impl<Ctx: WorkerCtx> WorkerStateActor<Ctx> {
    pub(super) fn monthly_capacity_exhausted(
        &self,
        worker: Arc<Worker<Ctx>>,
        target: Arc<super::monthly_limits::MonthlyWindowTarget>,
        capacity: crate::services::resource_limits::MonthlyCapacity,
    ) -> Result<(), WorkerExecutorError> {
        self.lifecycle_jobs
            .send(LifecycleJob::MonthlyCapacityExhausted {
                worker,
                target,
                capacity,
            })
            .map_err(|_| WorkerExecutorError::runtime("Monthly monitor lost the lifecycle actor"))
    }

    pub(super) fn lifecycle_is_closed(&self) -> bool {
        self.lifecycle_jobs.is_closed()
    }

    pub(super) async fn monthly_delivery_closed(&self) {
        self.lifecycle_jobs.closed().await;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        deps: All<Ctx>,
        owned_agent_id: OwnedAgentId,
        fingerprint: AgentFingerprint,
        agent_mode: AgentMode,
        created_by: AccountId,
        standalone_invocation_id: Option<InvocationId>,
        oplog: Arc<dyn Oplog>,
        last_known_status: Arc<ArcSwap<AgentStatusRecord>>,
        detached: Arc<AtomicBool>,
        metrics_status: Arc<WorkerStatusMetric>,
        status_flusher: Arc<AgentStatusFlusher>,
        published_authority_generation: Arc<AtomicU64>,
        lifecycle: Arc<Mutex<WorkerLifecycle>>,
    ) -> Self {
        let task_owner = oplog.task_owner().cloned();
        let (status_jobs, mut status_rx) = mpsc::unbounded_channel::<StatusJob>();
        // Coalesces the auto commits that happen while a fold job is queued into that one job.
        let auto_commit_queued = Arc::new(AtomicBool::new(false));
        let auto_commit_listener: Arc<dyn Fn() + Send + Sync> = {
            let status_jobs = status_jobs.clone();
            let auto_commit_queued = auto_commit_queued.clone();
            Arc::new(move || {
                if !auto_commit_queued.swap(true, Ordering::AcqRel)
                    && status_jobs.send(StatusJob::FoldAutoCommits).is_err()
                {
                    auto_commit_queued.store(false, Ordering::Release);
                }
            })
        };
        oplog.set_auto_commit_listener(Arc::downgrade(&auto_commit_listener));
        let state = StatusState {
            deps,
            owned_agent_id: owned_agent_id.clone(),
            fingerprint,
            agent_mode,
            created_by,
            standalone_invocation_id,
            oplog,
            last_known_status,
            invocation_start_status: arc_swap::ArcSwapOption::empty(),
            detached,
            metrics_status,
            status_flusher: status_flusher.clone(),
            published_authority_generation,
            _auto_commit_listener: auto_commit_listener,
        };

        let notification_queued = Arc::new(AtomicBool::new(false));
        let notification_queued_task = notification_queued.clone();
        let (lifecycle_jobs, mut lifecycle_rx) = mpsc::unbounded_channel::<LifecycleJob<Ctx>>();
        let status_lifecycle_jobs = lifecycle_jobs.clone();
        let status_notification_queued = notification_queued.clone();
        let status_task = tokio::spawn(async move {
            let notify_status =
                || queue_status_notification(&status_lifecycle_jobs, &status_notification_queued);
            let mut admissions = BTreeMap::<Uuid, ActiveInvocationAdmission>::new();
            while let Some(job) = status_rx.recv().await {
                match job {
                    StatusJob::Stop => break,
                    StatusJob::ReleaseInvocationAdmission { token } => {
                        admissions.remove(&token);
                    }
                    StatusJob::ValidateInvocationAdmission { admission, done } => {
                        let result = async {
                            if state.detached.load(Ordering::Acquire) {
                                state
                                    .commit_and_update_state(CommitLevel::Always, None)
                                    .await?;
                            }
                            state
                                .deps
                                .shard_service()
                                .check_admission(&state.owned_agent_id.agent_id)?;
                            validate_admission(
                                &state.last_known_status.load(),
                                &admissions,
                                &admission.invocation_id,
                                Some(&admission),
                            )
                        }
                        .await;
                        let _ = done.send(result);
                    }
                    StatusJob::BeginInvocationAdmission {
                        invocation,
                        evidence,
                        release,
                        done,
                    } => {
                        let result = async {
                            if state.detached.load(Ordering::Acquire) {
                                state.commit_and_update_state(CommitLevel::Always, None).await?;
                            }
                            state.deps.shard_service().check_admission(&state.owned_agent_id.agent_id)?;
                            let id = invocation.idempotency_key().copied().ok_or_else(|| {
                                WorkerExecutorError::invalid_request("Invocation has no idempotency key")
                            })?;
                            let digest = evidence
                                .as_ref()
                                .map(|proof| proof.binding.digest())
                                .transpose()
                                .map_err(WorkerExecutorError::runtime)?;
                            let status = state.last_known_status.load();
                            match (&evidence, status.awaited_rpc.reservations.get(&id)) {
                                (None, None) => {}
                                (Some(proof), Some(reservation))
                                    if proof.binding.target == state.owned_agent_id
                                        && proof.binding.target_fingerprint == state.fingerprint
                                        && proof.binding.invocation_id() == id
                                        && Some(reservation.binding_digest) == digest
                                        && (reservation.disposition.is_none() || reservation.observation.is_some()) => {
                                    let payload = invocation.clone().into_parts().1;
                                    let (operation, stored) = payload.into_stored();
                                    if !matches!(&operation, golem_common::model::InvocationRequestOperation::AgentMethod { method_name } if *method_name == proof.binding.method_name)
                                        || stored != proof.binding.payload {
                                        return Err(WorkerExecutorError::invalid_request("Awaited RPC dispatch differs from its reservation"));
                                    }
                                }
                                // A revert of this agent removed the reservation after the
                                // source made it. The source's retry reserves again.
                                (Some(_), None) => return Err(WorkerExecutorError::AwaitedRpcReservationLost {
                                    agent_id: state.owned_agent_id.agent_id,
                                }),
                                // The source dropped this exact call. It dispatches the call again
                                // when a revert of the source removed the record of that drop.
                                (Some(proof), Some(reservation))
                                    if proof.binding.target == state.owned_agent_id
                                        && proof.binding.target_fingerprint == state.fingerprint
                                        && proof.binding.invocation_id() == id
                                        && Some(reservation.binding_digest) == digest => {
                                    return Err(WorkerExecutorError::InvocationCancelled);
                                }
                                _ => return Err(WorkerExecutorError::invalid_request("Invocation identity is protected by an awaited RPC reservation")),
                            }
                            let reservation_index = status.awaited_rpc.reservations.get(&id).map(|reservation| reservation.index);
                            let token = Uuid::new_v4();
                            admissions.insert(token, ActiveInvocationAdmission { invocation_id: id, reservation_index });
                            Ok(Arc::new(InvocationAdmission { token, invocation_id: id, release }))
                        }.await;
                        let _ = done.send(result);
                    }
                    StatusJob::ReserveAwaitedRpc {
                        binding,
                        _instance_guard,
                        done,
                    } => {
                        let result = async {
                            state
                                .commit_and_update_state(CommitLevel::Always, None)
                                .await?;
                            state
                                .deps
                                .shard_service()
                                .check_admission(&state.owned_agent_id.agent_id)?;
                            if binding.target != state.owned_agent_id
                                || binding.target_fingerprint != state.fingerprint
                            {
                                return Err(WorkerExecutorError::invalid_request(
                                    "Awaited RPC reservation targets another incarnation",
                                ));
                            }
                            let id = binding.invocation_id();
                            let digest = binding.digest().map_err(WorkerExecutorError::runtime)?;
                            let status = state.last_known_status.load();
                            if let Some(reservation) = status.awaited_rpc.reservations.get(&id) {
                                return if reservation.binding_digest == digest {
                                    Ok(reservation.index)
                                } else {
                                    Err(WorkerExecutorError::invalid_request(
                                        "Conflicting awaited RPC reservation",
                                    ))
                                };
                            }
                            if admissions
                                .values()
                                .any(|admission| admission.invocation_id == id)
                                || state.has_recorded_result(&status, &id).await?
                                || status.is_executing(&id)
                                || status
                                    .pending_invocations
                                    .iter()
                                    .any(|pending| pending.has_idempotency_key(&id))
                            {
                                return Err(WorkerExecutorError::invalid_request(
                                    "Cannot reserve an invocation that was already admitted",
                                ));
                            }
                            drop(status);
                            let record = state
                                .oplog
                                .upload_payload_owned(AwaitedRpcRecord::Reserved {
                                    binding,
                                    fenced: false,
                                })
                                .await
                                .map_err(WorkerExecutorError::runtime)?;
                            let index = state
                                .oplog
                                .add(OplogEntry::awaited_rpc(record))
                                .await
                                .inspect_err(|error| state.retire_if_fenced(error))?;
                            state
                                .commit_and_update_state(CommitLevel::Always, None)
                                .await?;
                            Ok(index)
                        }
                        .await;
                        let _ = done.send(result);
                    }
                    StatusJob::CancelAwaitedRpc {
                        evidence,
                        _instance_guard,
                        done,
                    } => {
                        let result = async {
                            state
                                .commit_and_update_state(CommitLevel::Always, None)
                                .await?;
                            state
                                .deps
                                .shard_service()
                                .check_admission(&state.owned_agent_id.agent_id)?;
                            let id = evidence.binding.invocation_id();
                            if evidence.binding.target != state.owned_agent_id
                                || evidence.binding.target_fingerprint != state.fingerprint
                            {
                                return Err(WorkerExecutorError::invalid_request(
                                    "Awaited RPC cancellation targets another incarnation",
                                ));
                            }
                            let digest = evidence
                                .binding
                                .digest()
                                .map_err(WorkerExecutorError::runtime)?;
                            let status = state.last_known_status.load();
                            let reservation = match status.awaited_rpc.reservations.get(&id) {
                                Some(reservation) if reservation.binding_digest == digest => {
                                    reservation
                                }
                                Some(_) => {
                                    return Err(WorkerExecutorError::invalid_request(
                                        "Awaited RPC cancellation conflicts with its reservation",
                                    ));
                                }
                                None => {
                                    if admissions
                                        .values()
                                        .any(|admission| admission.invocation_id == id)
                                        || state.has_recorded_result(&status, &id).await?
                                        || status.is_executing(&id)
                                        || status
                                            .pending_invocations
                                            .iter()
                                            .any(|pending| pending.has_idempotency_key(&id))
                                    {
                                        return Err(WorkerExecutorError::invalid_request(
                                            "Cannot cancel an unrelated admitted invocation",
                                        ));
                                    }
                                    drop(status);
                                    let record = state
                                        .oplog
                                        .upload_payload_owned(AwaitedRpcRecord::Reserved {
                                            binding: evidence.binding,
                                            fenced: true,
                                        })
                                        .await
                                        .map_err(WorkerExecutorError::runtime)?;
                                    state
                                        .oplog
                                        .add(OplogEntry::awaited_rpc(record))
                                        .await
                                        .inspect_err(|error| state.retire_if_fenced(error))?;
                                    state
                                        .commit_and_update_state(CommitLevel::Always, None)
                                        .await?;
                                    return Ok((DroppedRpcCancelDisposition::Fenced, Vec::new()));
                                }
                            };
                            if let Some(disposition) = reservation.disposition {
                                return Ok((disposition, Vec::new()));
                            }
                            let cancellation = if reservation.observation.is_some() {
                                None
                            } else {
                                cancel_unfinished_invocation(
                                    &status,
                                    state.agent_mode,
                                    state.fingerprint,
                                    id,
                                )
                            };
                            let disposition = if let Some(cancellation) = &cancellation {
                                cancellation.disposition
                            } else if reservation.observation.is_some() {
                                DroppedRpcCancelDisposition::ObserverDetached
                            } else if state.has_recorded_result(&status, &id).await? {
                                DroppedRpcCancelDisposition::Finished
                            } else if status.is_executing(&id) {
                                return Err(WorkerExecutorError::recovery_required(
                                    "Cannot establish the final state of the awaited RPC",
                                ));
                            } else {
                                DroppedRpcCancelDisposition::Fenced
                            };
                            let reservation_index = reservation.index;
                            drop(status);
                            let record = state
                                .oplog
                                .upload_payload_owned(AwaitedRpcRecord::Disposition {
                                    invocation_id: id,
                                    reservation_index,
                                    disposition,
                                })
                                .await
                                .map_err(WorkerExecutorError::runtime)?;
                            let receipt = OplogEntry::awaited_rpc(record);
                            let (withdrawn, mut entries) = cancellation
                                .map(|cancellation| (cancellation.withdrawn, cancellation.entries))
                                .unwrap_or_default();
                            entries.push(receipt);
                            state
                                .oplog
                                .add_atomic_batch(entries)
                                .await
                                .inspect_err(|error| state.retire_if_fenced(error))?;
                            state
                                .commit_and_update_state(CommitLevel::Always, None)
                                .await?;
                            Ok((disposition, withdrawn))
                        }
                        .await;
                        let _ = done.send(result);
                    }
                    StatusJob::RecordDroppedRpc {
                        entry,
                        expected_binding,
                        _worker_keepalive,
                        done,
                    } => {
                        let result = state.record_dropped_rpc(*entry, expected_binding).await;
                        let _ = done.send(result);
                    }
                    StatusJob::ReconcileDroppedRpcs { epoch, done } => {
                        let _ = done.send(state.reconcile_dropped_rpcs(epoch).await);
                    }
                    StatusJob::AcknowledgeDroppedRpc {
                        pending,
                        disposition,
                        done,
                    } => {
                        let _ =
                            done.send(state.acknowledge_dropped_rpc(pending, disposition).await);
                    }
                    StatusJob::Revert {
                        expected_tail,
                        entries,
                        pending_cancellation,
                        done,
                    } => {
                        let result = state
                            .revert(expected_tail, entries, pending_cancellation)
                            .await;
                        queue_status_notification(
                            &status_lifecycle_jobs,
                            &status_notification_queued,
                        );
                        let _ = done.send(result);
                    }
                    StatusJob::BindAwaitedRpc {
                        binding,
                        request,
                        done,
                    } => {
                        let result = async {
                            state
                                .commit_and_update_state(CommitLevel::Always, None)
                                .await?;
                            state
                                .deps
                                .shard_service()
                                .check_admission(&state.owned_agent_id.agent_id)?;
                            if binding.source.owner != state.owned_agent_id
                                || binding.source.fingerprint != state.fingerprint
                            {
                                return Err(WorkerExecutorError::invalid_request(
                                    "Awaited RPC binding belongs to another source incarnation",
                                ));
                            }
                            crate::services::rpc::awaited_rpc::check_binding_request(
                                &binding, &request,
                            )?;
                            let digest = binding.digest().map_err(WorkerExecutorError::runtime)?;
                            let status = state.last_known_status.load();
                            if let Some(existing) =
                                status.awaited_rpc.bindings.get(&binding.source.start_index)
                            {
                                return if existing.digest == digest {
                                    Ok(existing.index)
                                } else {
                                    Err(WorkerExecutorError::invalid_request(
                                        "Conflicting awaited RPC binding",
                                    ))
                                };
                            }
                            drop(status);
                            let record = state
                                .oplog
                                .upload_payload_owned(AwaitedRpcRecord::Bound { binding })
                                .await
                                .map_err(WorkerExecutorError::runtime)?;
                            let index = state
                                .oplog
                                .add(OplogEntry::awaited_rpc(record))
                                .await
                                .inspect_err(|error| state.retire_if_fenced(error))?;
                            state
                                .commit_and_update_state(CommitLevel::Always, None)
                                .await?;
                            Ok(index)
                        }
                        .await;
                        let _ = done.send(result);
                    }
                    StatusJob::ObserveInvocation {
                        admission,
                        output,
                        done,
                    } => {
                        let result = async {
                            if state.detached.load(Ordering::Acquire) {
                                state
                                    .commit_and_update_state(CommitLevel::Always, None)
                                    .await?;
                            }
                            state
                                .deps
                                .shard_service()
                                .check_admission(&state.owned_agent_id.agent_id)?;
                            let status = state.last_known_status.load();
                            let grant = admissions.get(&admission.token).ok_or_else(|| {
                                WorkerExecutorError::invalid_request(
                                    "Invocation admission has retired",
                                )
                            })?;
                            let id = admission.invocation_id;
                            if let Some(reserved_at) = grant.reservation_index {
                                let reservation = status
                                    .awaited_rpc
                                    .reservations
                                    .get(&id)
                                    .filter(|reservation| reservation.index == reserved_at)
                                    .ok_or_else(|| {
                                        WorkerExecutorError::invalid_request(
                                            "Awaited RPC reservation has changed",
                                        )
                                    })?;
                                if let Some(observed_at) = reservation.observation {
                                    return Ok(InvocationObservation::Observed(
                                        read_observation(state.oplog.as_ref(), observed_at).await?,
                                    ));
                                }
                            }
                            validate_admission(&status, &admissions, &id, Some(&admission))?;
                            let has_own_record = state.has_recorded_result(&status, &id).await?
                                || status.is_executing(&id)
                                || status
                                    .pending_invocations
                                    .iter()
                                    .any(|pending| pending.has_idempotency_key(&id));
                            if has_own_record {
                                return Ok(InvocationObservation::UseOwnInvocation);
                            }
                            let reservation_index = grant.reservation_index;
                            drop(status);
                            if let Some(reservation_index) = reservation_index {
                                let record = state
                                    .oplog
                                    .upload_payload_owned(AwaitedRpcRecord::Observed {
                                        invocation_id: id,
                                        reservation_index,
                                        output: output.clone(),
                                    })
                                    .await
                                    .map_err(WorkerExecutorError::runtime)?;
                                state
                                    .oplog
                                    .add(OplogEntry::awaited_rpc(record))
                                    .await
                                    .inspect_err(|error| state.retire_if_fenced(error))?;
                                state
                                    .commit_and_update_state(CommitLevel::Always, None)
                                    .await?;
                            }
                            Ok(InvocationObservation::Observed(output))
                        }
                        .await;
                        let _ = done.send(result);
                    }
                    StatusJob::CommitAndUpdateState {
                        level,
                        committed,
                        done,
                    } => {
                        complete_status_job(
                            async {
                                state
                                    .commit_and_notify(level, committed, notify_status)
                                    .await?;
                                Ok(state.oplog.current_oplog_index().await)
                            },
                            done,
                        )
                        .await;
                    }
                    StatusJob::AppendAndCommitAttached {
                        entry,
                        _worker_keepalive,
                        _instance_guard,
                        _card_event_boundary_guard,
                        wallet_commit,
                        wallet_recovery,
                        done,
                    } => {
                        let mut publication_failed = false;
                        let result = async {
                            if let Some(wallet) = &wallet_commit {
                                wallet.validate_before_append()?;
                            }
                            match state.oplog.add(*entry).await {
                                Ok(_) => {
                                    let outcome = state
                                        .commit_and_update_state_with_wallet(
                                            CommitLevel::Always,
                                            None,
                                            wallet_commit.as_deref(),
                                        )
                                        .await
                                        .map_err(|refusal| refused_error(&refusal))?;
                                    if let Err(failure) = outcome.wallet_publication {
                                        publication_failed = true;
                                        return Err(WorkerExecutorError::recovery_required(format!(
                                            "Committed owner wallet publication failed: {failure:?}"
                                        )));
                                    }
                                    Ok(())
                                }
                                Err(error) => match error.into_refusal() {
                                    Ok(refusal) => Err(refused_error(&state.refused(refusal))),
                                    Err(error) => panic!("oplog write: {error}"),
                                },
                            }
                        }
                        .await;
                        drop(wallet_commit);
                        drop(_card_event_boundary_guard);
                        drop(_instance_guard);
                        drop(_worker_keepalive);
                        if publication_failed {
                            wallet_recovery.expect("wallet commit owns its recovery action")();
                        }
                        let _ = done.send(result);
                    }
                    StatusJob::AppendInvocationIfVersion {
                        mut entry,
                        caller,
                        admission,
                        attachment,
                        idempotency_key,
                        expected_result_generation,
                        expected_revert_generation,
                        append_admission,
                        instance_guard,
                        done,
                    } => {
                        complete_status_job(
                            async {
                                // The key is checked only against a repaired status.
                                state.repair_detached_status().await?;
                                let status = state.last_known_status.load();
                                validate_admission(&status, &admissions, &idempotency_key, admission.as_deref())?;
                                if !can_append_invocation(
                                    &status,
                                    &idempotency_key,
                                    expected_result_generation,
                                    expected_revert_generation,
                                ) {
                                    return Ok(InvocationAppendOutcome::Retry);
                                }
                                // Acquiring the worker does not reserve admission: its constructor
                                // may have failed since acquisition. Check health in this serialized
                                // append job, after deduplication and before accepting new work.
                                Worker::<Ctx>::ensure_not_failed(
                                    &state.deps,
                                    &state.owned_agent_id,
                                    state.agent_mode,
                                    &status,
                                )
                                .await?;
                                if let Some(append_admission) = append_admission {
                                    // The policy belongs to the revision it was resolved for.
                                    if append_admission.policy.as_ref().is_some_and(|(_, revision)| {
                                        *revision != status.component_revision
                                    }) {
                                        return Ok(InvocationAppendOutcome::Retry);
                                    }
                                    append_admission.check(&status, &state.owned_agent_id.agent_id)?;
                                }
                                drop(status);
                                if let Err(refused) = accept_pending_invocation(
                                    &state.deps,
                                    &state.owned_agent_id,
                                    state.fingerprint,
                                    caller.as_deref(),
                                    &mut entry,
                                ) {
                                    state
                                        .oplog
                                        .delete_unappended_payload(
                                            &state.owned_agent_id.agent_id,
                                            *entry,
                                        )
                                        .await;
                                    return Err(refused);
                                }
                                let appended = if let Some(mut attachment) = attachment {
                                    state.oplog.add_pair(*entry, Box::new(move |index| {
                                        attachment.pending_invocation_oplog_index = index;
                                        let record = golem_common::model::durable_stream::StreamSessionRecord::Attached(*attachment);
                                        let summary = DurableStreamEventSummary::session(&record);
                                        OplogEntry::stream_session(None, golem_common::model::oplog::OplogPayload::Inline(Box::new(record)), summary)
                                    })).await.map(|(pending_index, _)| pending_index)
                                } else {
                                    state.oplog.add(*entry).await
                                };
                                let index =
                                    appended.inspect_err(|error| state.retire_if_fenced(error))?;
                                // This commit establishes storage even if its report or fold fails.
                                let stored = StoredAppend::of_commit(
                                    index,
                                    state
                                        .commit_and_update_state(CommitLevel::Always, None)
                                        .await,
                                )?;
                                if let WorkerInstance::Running(running) = instance_guard.state() {
                                    running.sender.send(WorkerCommand::WorkAvailable).unwrap();
                                }
                                Ok(InvocationAppendOutcome::Appended(stored))
                            },
                            done,
                        )
                        .await;
                    }
                    StatusJob::AppendSend {
                        entry,
                        target,
                        expected_results,
                        instance_guard,
                        done,
                    } => {
                        complete_status_job(
                            async {
                                // Nothing before the append can store the send.
                                let decided = async {
                                    state.repair_detached_status().await?;
                                    let status = state.last_known_status.load();
                                    if let Some(expected) = expected_results {
                                        let current = ResultGenerations::of(&status);
                                        if current.change != expected.change
                                            || current.revert != expected.revert
                                        {
                                            return Ok(Some(DeliveryAppendOutcome::Retry));
                                        }
                                    }
                                    if let Some(outcome) = send_decision(&status, &target) {
                                        // Another send stored this delivery after the caller's
                                        // lookup. The caller looks it up again, so that it
                                        // compares its request with the stored one.
                                        if expected_results.is_some()
                                            && outcome == SendOutcome::AlreadyAccepted
                                        {
                                            return Ok(Some(DeliveryAppendOutcome::Retry));
                                        }
                                        return Ok(Some(DeliveryAppendOutcome::Decided(outcome)));
                                    }
                                    // The index takes the owner before the send is stored, so a
                                    // crash before the commit publishes its status does not hide
                                    // the send from recovery. A failed write stores nothing.
                                    let track = send_starts_tracking(&status, &target);
                                    drop(status);
                                    if track {
                                        state
                                            .status_flusher
                                            .track_before_commit()
                                            .await
                                            .map_err(WorkerExecutorError::runtime)?;
                                    }
                                    Ok::<_, WorkerExecutorError>(None)
                                }
                                .await
                                .map_err(SendAppendError::NotStored)?;
                                if let Some(outcome) = decided {
                                    return Ok(outcome);
                                }
                                async {
                                    let index = state
                                        .oplog
                                        .add(*entry)
                                        .await
                                        .inspect_err(|error| state.retire_if_fenced(error))?;
                                    // An unreported commit stored the send, so it is accepted.
                                    StoredAppend::of_commit(
                                        index,
                                        state
                                            .commit_and_update_state(CommitLevel::Always, None)
                                            .await,
                                    )?;
                                    if let WorkerInstance::Running(running) = instance_guard.state()
                                    {
                                        running.sender.send(WorkerCommand::WorkAvailable).unwrap();
                                    }
                                    Ok(DeliveryAppendOutcome::Decided(SendOutcome::Accepted))
                                }
                                .await
                                .map_err(SendAppendError::MaybeStored)
                            },
                            done,
                        )
                        .await;
                    }
                    StatusJob::AppendManualUpdate {
                        entry,
                        instance_guard,
                        done,
                    } => {
                        complete_status_job(
                            async {
                                // A failure stored before this job refuses the update, also
                                // when the request decided on the status before the failure.
                                state.repair_detached_status().await?;
                                if let Some(refusal) = UpdateRefusal::of_manual_update(
                                    state.last_known_status.load().status,
                                ) {
                                    return Err(refusal.error());
                                }
                                let index = state
                                    .oplog
                                    .add(*entry)
                                    .await
                                    .inspect_err(|error| state.retire_if_fenced(error))?;
                                let stored = StoredAppend::of_commit(
                                    index,
                                    state
                                        .commit_and_notify(CommitLevel::Always, None, notify_status)
                                        .await,
                                )?;
                                if let WorkerInstance::Running(running) = instance_guard.state() {
                                    running.sender.send(WorkerCommand::WorkAvailable).unwrap();
                                }
                                Ok(stored)
                            },
                            done,
                        )
                        .await;
                    }
                    StatusJob::AppendFailure { entry, done } => {
                        complete_status_job(
                            async {
                                let index = state
                                    .oplog
                                    .add(*entry)
                                    .await
                                    .inspect_err(|error| state.retire_if_fenced(error))?;
                                state
                                    .commit_and_notify(CommitLevel::Always, None, notify_status)
                                    .await?;
                                Ok(index)
                            },
                            done,
                        )
                        .await;
                    }
                    StatusJob::FoldAutoCommits => {
                        auto_commit_queued.store(false, Ordering::Release);
                        let notify = match state
                            .commit_and_update_state_with_wallet(
                                CommitLevel::ReportOnly,
                                None,
                                None,
                            )
                            .await
                        {
                            // An index that moved past entries without effect wakes nobody:
                            // nothing the invocation loop chooses work from has changed.
                            Ok(outcome) => outcome.fields_changed,
                            // The owner repairs the detached status before it chooses more work.
                            Err(refusal) => matches!(refusal, OplogRefusal::Unreadable(_)),
                        };
                        if notify {
                            notify_status();
                        }
                    }
                    StatusJob::Status { done } => {
                        let _ = done.send(state.last_known_status.load_full());
                    }
                    StatusJob::RequestEntityCancel {
                        scope,
                        requests,
                        done,
                    } => {
                        complete_status_job(
                            async {
                                state
                                    .commit_and_update_state(CommitLevel::Always, None)
                                    .await?;
                                let start = scope.entity_parent_start_index.ok_or_else(|| {
                                    WorkerExecutorError::invalid_request(
                                        "Entity cancellation has no entity Start",
                                    )
                                })?;
                                let status = state.last_known_status.load();
                                // The bodies of a never-live agent only replay, so none of them
                                // can receive a new request.
                                if status.never_live
                                    || !status.entity_replay_progress.open.contains_key(&start)
                                    || status.cancel_requests.contains_key(&scope)
                                {
                                    return Ok(());
                                }
                                drop(status);
                                state
                                    .oplog
                                    .add(OplogEntry::invocation_cancel_requested(
                                        scope.invocation_id,
                                        Some(start),
                                    ))
                                    .await
                                    .inspect_err(|error| state.retire_if_fenced(error))?;
                                state
                                    .commit_and_update_state(CommitLevel::Always, None)
                                    .await?;
                                // Only a committed, still-open request can reach the body. A body
                                // terminal can have joined the same commit while it was in flight.
                                let status = state.last_known_status.load();
                                if status.cancel_requests.contains_key(&scope) {
                                    requests.request(scope);
                                }
                                requests.retain(|key| status.cancel_requests.contains_key(key));
                                Ok(())
                            },
                            done,
                        )
                        .await;
                    }
                    StatusJob::RepairedStatus { done } => {
                        complete_status_job(
                            async {
                                if state.detached.load(Ordering::Acquire)
                                    && state
                                        .commit_and_update_state(CommitLevel::Always, None)
                                        .await?
                                {
                                    notify_status();
                                }
                                Ok(state.last_known_status.load_full())
                            },
                            done,
                        )
                        .await;
                    }
                    StatusJob::RecordPeriodicSnapshotRejections { rejected, done } => {
                        complete_status_job(
                            state.record_periodic_snapshot_rejections(rejected),
                            done,
                        )
                        .await;
                    }
                    StatusJob::ConfirmFilesystemSnapshot {
                        name,
                        instance_guard,
                        on_confirmed,
                        done,
                    } => {
                        let outcome = state.confirm_filesystem_snapshot(name).await;
                        if outcome == ConfirmOutcome::Confirmed {
                            on_confirmed(instance_guard.state());
                        }
                        let _ = done.send(outcome);
                        drop(instance_guard);
                    }
                }
            }
        });

        let lifecycle_task = tokio::spawn(async move {
            let mut drains = Vec::new();
            while let Some(job) = lifecycle_rx.recv().await {
                match job {
                    LifecycleJob::Stop => break,
                    LifecycleJob::Drain { done } => {
                        drains.push(done);
                    }
                    LifecycleJob::NotifyStatusChanged => {
                        let lifecycle_guard = lifecycle.lock().await;
                        notification_queued_task.store(false, Ordering::Release);
                        if let WorkerInstance::Running(running) = lifecycle_guard.state() {
                            let _ = running.sender.send(WorkerCommand::InternalStatusChanged);
                        }
                    }
                    LifecycleJob::RecoverWalletPublication { worker } => {
                        // Establish interruption, but never join teardown from its lifecycle queue.
                        if let Err(error) = worker.set_interrupting(InterruptKind::Restart).await {
                            tracing::error!(
                                agent_id = %worker.owned_agent_id,
                                %error,
                                "Failed to establish committed wallet recovery"
                            );
                        }
                    }
                    LifecycleJob::GrowMemory { worker, growth } => {
                        worker.persist_pending_memory_growth(growth).await;
                    }
                    LifecycleJob::ReconcileMemory {
                        worker,
                        bytes,
                        done,
                    } => {
                        let result = worker
                            .add_and_commit_oplog(OplogEntry::memory_size_reconciled(bytes))
                            .await
                            .map(|_| ())
                            .map_err(WorkerExecutorError::from);
                        let _ = done.send(result);
                    }
                    LifecycleJob::FinalizeInstantiationMemory {
                        worker,
                        bytes,
                        delta,
                        done,
                    } => {
                        let result = worker
                            .add_and_commit_oplog(OplogEntry::grow_memory(delta))
                            .await
                            .map(|_| {
                                worker
                                    .startup_linear_memory_bytes
                                    .store(bytes, Ordering::Release);
                            })
                            .map_err(WorkerExecutorError::from);
                        let _ = done.send(result);
                    }
                    LifecycleJob::OrderedOplogEntry {
                        worker,
                        entry,
                        wallet,
                        boundary,
                        done,
                    } => {
                        let result = async {
                            let boundary = boundary.await?;
                            wallet.commit(&worker, boundary, *entry).await
                        }
                        .await;
                        let _ = done.send(result);
                    }
                    LifecycleJob::MonthlyCapacityExhausted {
                        worker,
                        target,
                        capacity,
                    } => {
                        worker.accept_monthly_capacity(target, capacity).await;
                    }
                    LifecycleJob::MemoryLimitExceeded { worker, memory } => {
                        worker
                            .memory_limit_interrupt_queued
                            .store(false, Ordering::Release);
                        if memory.exceeds_current_limit()
                            && let Err(error) = worker
                                .set_interrupting_for(
                                    InterruptKind::Suspend(Timestamp::now_utc()),
                                    UnloadReason::MemoryLimit,
                                )
                                .await
                        {
                            tracing::error!(%error, "Failed to establish memory-limit suspension");
                        }
                    }
                }
                // Earlier growth jobs can enqueue another pass behind a drain request.
                if lifecycle_rx.is_empty() {
                    for done in drains.drain(..) {
                        let _ = done.send(());
                    }
                }
            }
        });

        let stop = WorkerStateActorStop::new(
            {
                let lifecycle_jobs = lifecycle_jobs.clone();
                move || {
                    let _ = lifecycle_jobs.send(LifecycleJob::Stop);
                }
            },
            lifecycle_task,
            status_jobs.clone(),
            status_task,
            async move { status_flusher.begin_delete().await },
        );
        let actor = Self {
            commit: Arc::new(OwnerCommitController {
                status_jobs,
                owned_agent_id: owned_agent_id.clone(),
            }),
            lifecycle_jobs,
            stop,
            owned_agent_id,
        };
        if let Some(task_owner) = task_owner {
            task_owner.register_actor(&actor.stop_handle());
        }
        actor
    }

    pub fn stop_handle(&self) -> Arc<WorkerStateActorStop> {
        self.stop.clone()
    }

    /// Commits the oplog and folds the new entries into the published status. Returns the
    /// current oplog index after the commit, or the refusal when the oplog refused the commit; a
    /// fence has already started the agent's retirement.
    ///
    /// If the caller's future is dropped while awaiting the reply, the commit still runs to
    /// completion on the status task (the same semantics as the oplog actor's own jobs).
    pub async fn commit_and_update_state(
        &self,
        level: CommitLevel,
    ) -> Result<OplogIndex, OplogRefusal> {
        self.commit
            .run_status_job(|done| StatusJob::CommitAndUpdateState {
                level,
                committed: None,
                done,
            })
            .await
    }

    pub async fn commit_and_update_state_notifying(
        &self,
        level: CommitLevel,
        committed: CommitReceipt,
    ) -> Result<OplogIndex, OplogRefusal> {
        self.commit
            .run_status_job(|done| StatusJob::CommitAndUpdateState {
                level,
                committed: Some(committed),
                done,
            })
            .await
    }

    /// Enqueues the complete commit + fold transaction, returning a receipt fulfilled directly
    /// after the commit. The actor retains the fold and queues lifecycle notification afterwards.
    pub fn enqueue_commit_and_update_state_notifying(
        &self,
        level: CommitLevel,
    ) -> oneshot::Receiver<Result<(), OplogRefusal>> {
        let (committed, committed_rx) = oneshot::channel();
        let (done, _done_rx) = oneshot::channel();
        if self
            .commit
            .status_jobs
            .send(StatusJob::CommitAndUpdateState {
                level,
                committed: Some(CommitReceipt::Refusable(committed)),
                done,
            })
            .is_err()
        {
            panic!(
                "Worker state actor for {} terminated unexpectedly",
                self.owned_agent_id
            );
        }
        committed_rx
    }

    pub async fn append_and_commit_attached(
        &self,
        entry: OplogEntry,
        worker: Arc<Worker<Ctx>>,
        instance_guard: OwnedMutexGuard<WorkerLifecycle>,
        card_event_boundary_guard: Option<OwnedMutexGuard<()>>,
    ) -> Result<(), WorkerExecutorError> {
        let worker_keepalive: Arc<dyn Any + Send + Sync> = worker;
        self.commit
            .run_status_job(|done| StatusJob::AppendAndCommitAttached {
                entry: Box::new(entry),
                _worker_keepalive: worker_keepalive,
                _instance_guard: Some(instance_guard),
                _card_event_boundary_guard: card_event_boundary_guard,
                wallet_commit: None,
                wallet_recovery: None,
                done,
            })
            .await
    }

    pub(crate) async fn append_and_commit_wallet(
        &self,
        worker: Arc<Worker<Ctx>>,
        wallet_commit: WalletCommit,
    ) -> Result<(), WorkerExecutorError> {
        let recovery_worker = worker.clone();
        let lifecycle_jobs = self.lifecycle_jobs.clone();
        let wallet_recovery = Box::new(move || {
            if lifecycle_jobs
                .send(LifecycleJob::RecoverWalletPublication {
                    worker: recovery_worker.clone(),
                })
                .is_err()
                && !recovery_worker.tasks.actors_stopping()
            {
                panic!("lifecycle actor stopped before committed wallet recovery");
            }
        });
        let worker_keepalive: Arc<dyn Any + Send + Sync> = worker;
        self.commit
            .run_status_job(|done| StatusJob::AppendAndCommitAttached {
                entry: Box::new(wallet_commit.entry()),
                _worker_keepalive: worker_keepalive,
                _instance_guard: None,
                _card_event_boundary_guard: None,
                wallet_commit: Some(Box::new(wallet_commit)),
                wallet_recovery: Some(wallet_recovery),
                done,
            })
            .await
    }

    pub(crate) fn recover_wallet_generation(&self, worker: Arc<Worker<Ctx>>) {
        let stopping = worker.tasks.actors_stopping();
        if self
            .lifecycle_jobs
            .send(LifecycleJob::RecoverWalletPublication { worker })
            .is_err()
            && !stopping
        {
            panic!("lifecycle actor stopped before wallet generation recovery");
        }
    }

    /// Reports a stored invocation with an unreadable status only if this job appended it.
    /// A failed repair before the append remains an error.
    pub(super) async fn append_invocation_if_version(
        &self,
        entry: OplogEntry,
        caller: Option<Caller>,
        admission: Option<Arc<InvocationAdmission>>,
        attachment: Option<golem_common::model::durable_stream::StreamSessionAttachedRecord>,
        idempotency_key: InvocationId,
        expected_result_generation: u64,
        expected_revert_generation: u64,
        append_admission: Option<AppendAdmission>,
        instance_guard: OwnedMutexGuard<WorkerLifecycle>,
    ) -> Result<InvocationAppendOutcome, WorkerExecutorError> {
        self.commit
            .run_status_job(|done| StatusJob::AppendInvocationIfVersion {
                entry: Box::new(entry),
                caller: caller.map(Box::new),
                admission,
                attachment: attachment.map(Box::new),
                idempotency_key,
                expected_result_generation,
                expected_revert_generation,
                append_admission: append_admission.map(Box::new),
                instance_guard,
                done,
            })
            .await
    }

    /// Appends and commits `entry`, a send to `target`, unless the owner's status decides it
    /// first (`send_decision`).
    pub(super) async fn append_send(
        &self,
        entry: OplogEntry,
        target: SendTarget,
        instance_guard: OwnedMutexGuard<WorkerLifecycle>,
    ) -> Result<SendOutcome, SendAppendError> {
        match self
            .run_append_send(entry, target, None, instance_guard)
            .await?
        {
            DeliveryAppendOutcome::Decided(outcome) => Ok(outcome),
            DeliveryAppendOutcome::Retry => {
                unreachable!("a send without expected result generations is never retried")
            }
        }
    }

    /// [`Self::append_send`] for the webhook delivery that the caller looked up, in a status with
    /// the `expected` result generations, and found new.
    pub(super) async fn append_delivery_if_version(
        &self,
        entry: OplogEntry,
        target: SendTarget,
        expected: ResultGenerations,
        instance_guard: OwnedMutexGuard<WorkerLifecycle>,
    ) -> Result<DeliveryAppendOutcome, SendAppendError> {
        self.run_append_send(entry, target, Some(expected), instance_guard)
            .await
    }

    async fn run_append_send(
        &self,
        entry: OplogEntry,
        target: SendTarget,
        expected_results: Option<ResultGenerations>,
        instance_guard: OwnedMutexGuard<WorkerLifecycle>,
    ) -> Result<DeliveryAppendOutcome, SendAppendError> {
        self.commit
            .run_status_job(|done| StatusJob::AppendSend {
                entry: Box::new(entry),
                target,
                expected_results,
                instance_guard,
                done,
            })
            .await
    }

    pub(super) async fn append_manual_update(
        &self,
        entry: OplogEntry,
        instance_guard: OwnedMutexGuard<WorkerLifecycle>,
    ) -> Result<StoredAppend, WorkerExecutorError> {
        self.commit
            .run_status_job(|done| StatusJob::AppendManualUpdate {
                entry: Box::new(entry),
                instance_guard,
                done,
            })
            .await
    }

    pub(super) async fn append_failure(&self, entry: OplogEntry) -> Result<OplogIndex, OplogError> {
        self.commit
            .run_status_job(|done| StatusJob::AppendFailure {
                entry: Box::new(entry),
                done,
            })
            .await
    }

    /// Fails when a deletion has stopped the actor: a pinned caller can still hold the worker.
    pub async fn begin_invocation_admission(
        &self,
        invocation: &AgentInvocation,
        evidence: Option<VerifiedAwaitedRpc>,
    ) -> Result<Arc<InvocationAdmission>, WorkerExecutorError> {
        self.commit
            .try_run_status_job(|done| StatusJob::BeginInvocationAdmission {
                invocation: Box::new(invocation.clone()),
                evidence,
                release: self.commit.status_jobs.clone(),
                done,
            })
            .await
            .ok_or_else(|| WorkerExecutorError::runtime("Worker state actor stopped"))?
    }

    pub async fn reserve_awaited_rpc(
        &self,
        binding: Box<AwaitedRpcBinding>,
        instance_guard: OwnedMutexGuard<WorkerLifecycle>,
    ) -> Result<OplogIndex, WorkerExecutorError> {
        self.commit
            .run_status_job(|done| StatusJob::ReserveAwaitedRpc {
                binding,
                _instance_guard: instance_guard,
                done,
            })
            .await
    }

    pub async fn validate_invocation_admission(
        &self,
        admission: Arc<InvocationAdmission>,
    ) -> Result<(), WorkerExecutorError> {
        self.commit
            .run_status_job(|done| StatusJob::ValidateInvocationAdmission { admission, done })
            .await
    }

    pub async fn observe_invocation(
        &self,
        admission: Arc<InvocationAdmission>,
        output: AgentInvocationOutput,
    ) -> Result<InvocationObservation, WorkerExecutorError> {
        self.commit
            .try_run_status_job(|done| StatusJob::ObserveInvocation {
                admission,
                output: Box::new(output),
                done,
            })
            .await
            .ok_or_else(|| WorkerExecutorError::runtime("Worker state actor stopped"))?
    }

    pub async fn cancel_awaited_rpc(
        &self,
        evidence: VerifiedDroppedRpc,
        instance_guard: OwnedMutexGuard<WorkerLifecycle>,
    ) -> Result<(DroppedRpcCancelDisposition, Vec<InvocationId>), WorkerExecutorError> {
        self.commit
            .run_status_job(|done| StatusJob::CancelAwaitedRpc {
                evidence,
                _instance_guard: instance_guard,
                done,
            })
            .await
    }

    pub async fn bind_awaited_rpc(
        &self,
        binding: Box<AwaitedRpcBinding>,
        request: Box<golem_common::model::oplog::HostRequest>,
    ) -> Result<OplogIndex, WorkerExecutorError> {
        self.commit
            .run_status_job(|done| StatusJob::BindAwaitedRpc {
                binding,
                request,
                done,
            })
            .await
    }

    pub async fn reconcile_dropped_rpcs(
        &self,
        epoch: golem_common::model::ShardEpoch,
    ) -> Result<Vec<PendingRpcCancellation>, WorkerExecutorError> {
        self.commit
            .try_run_status_job(|done| StatusJob::ReconcileDroppedRpcs { epoch, done })
            .await
            .ok_or_else(|| WorkerExecutorError::runtime("Source cancellation actor stopped"))?
    }

    pub async fn acknowledge_dropped_rpc(
        &self,
        pending: PendingRpcCancellation,
        disposition: DroppedRpcCancelDisposition,
    ) -> Result<(), WorkerExecutorError> {
        self.commit
            .try_run_status_job(|done| StatusJob::AcknowledgeDroppedRpc {
                pending,
                disposition,
                done,
            })
            .await
            .ok_or_else(|| WorkerExecutorError::runtime("Source cancellation actor stopped"))?
    }

    pub fn enqueue_dropped_rpc(
        &self,
        entry: OplogEntry,
        expected_binding: Option<OplogIndex>,
        worker: Arc<Worker<Ctx>>,
    ) -> crate::durable_host::concurrent::CancellationReceipt {
        let (done, receipt) = oneshot::channel();
        let queued = self
            .commit
            .status_jobs
            .send(StatusJob::RecordDroppedRpc {
                entry: Box::new(entry),
                expected_binding,
                _worker_keepalive: worker,
                done,
            })
            .is_ok();
        async move {
            if !queued {
                return Err(WorkerExecutorError::runtime(
                    "Source cancellation actor is stopped",
                ));
            }
            receipt.await.map_err(|_| {
                WorkerExecutorError::runtime("Source cancellation actor lost its receipt")
            })?
        }
        .boxed()
        .shared()
    }

    pub async fn status(&self) -> Arc<AgentStatusRecord> {
        self.commit
            .run_status_job(|done| StatusJob::Status { done })
            .await
    }

    pub async fn revert(
        &self,
        expected_tail: OplogIndex,
        entries: Vec<crate::services::oplog::DurableStreamOplogRecord>,
        pending_cancellation: bool,
    ) -> Result<(), WorkerExecutorError> {
        self.commit
            .run_status_job(|done| StatusJob::Revert {
                expected_tail,
                entries,
                pending_cancellation,
                done,
            })
            .await
    }

    /// The published status, rebuilt first when an earlier rebuild left it detached. Gives the
    /// refusal of that rebuild instead of the detached status, so a caller that chooses work from
    /// the status never chooses it from one that is not a fold of the oplog.
    pub async fn repaired_status(&self) -> Result<Arc<AgentStatusRecord>, OplogRefusal> {
        self.commit.repaired_status().await
    }

    /// Observational reads can race retirement. A closed queue or dropped reply means the
    /// caller must resolve the worker's lifecycle before reading its persisted state.
    pub async fn observe_status(
        &self,
    ) -> Result<Option<Arc<AgentStatusRecord>>, WorkerExecutorError> {
        let (done, response) = oneshot::channel();
        if self
            .commit
            .status_jobs
            .send(StatusJob::Status { done })
            .is_err()
        {
            return Ok(None);
        }
        Ok(response.await.ok())
    }

    /// Observes an attached status, repairing a detached projection before replying. A failed
    /// repair returns its cause; a stopped actor returns `None` so the caller can resolve retirement.
    pub async fn observe_repaired_status(
        &self,
    ) -> Result<Option<Arc<AgentStatusRecord>>, WorkerExecutorError> {
        let (done, response) = oneshot::channel();
        if self
            .commit
            .status_jobs
            .send(StatusJob::RepairedStatus { done })
            .is_err()
        {
            return Ok(None);
        }
        response
            .await
            .ok()
            .transpose()
            .map_err(WorkerExecutorError::from)
    }

    pub async fn try_status(&self) -> Result<Arc<AgentStatusRecord>, WorkerExecutorError> {
        self.observe_status()
            .await?
            .ok_or_else(|| WorkerExecutorError::runtime("Worker status actor stopped"))
    }

    pub fn owner_commit_controller(&self) -> Arc<OwnerCommitController> {
        self.commit.clone()
    }

    /// Joins queued lifecycle work and its requeued descendants after execution has stopped.
    /// Must not be awaited while holding the worker instance lock or from a lifecycle job.
    pub async fn drain_lifecycle(&self) -> Result<(), WorkerExecutorError> {
        let (done, result) = oneshot::channel();
        self.lifecycle_jobs
            .send(LifecycleJob::Drain { done })
            .map_err(|_| WorkerExecutorError::runtime("Worker lifecycle actor stopped"))?;
        result
            .await
            .map_err(|_| WorkerExecutorError::runtime("Worker lifecycle drain stopped"))
    }

    /// Asks the lifecycle task to record a committed guest `memory.grow` of `delta` bytes. Fire
    /// and forget: called from the `memory.grow` resource limiter, which runs on a store-keeping
    /// fiber and must not await anything.
    pub fn grow_memory(&self, worker: Arc<Worker<Ctx>>, growth: Arc<PendingMemoryGrowth>) {
        if self
            .lifecycle_jobs
            .send(LifecycleJob::GrowMemory { worker, growth })
            .is_err()
        {
            panic!(
                "Worker state actor for {} terminated unexpectedly",
                self.owned_agent_id
            );
        }
    }

    pub fn reconcile_memory(
        &self,
        worker: Arc<Worker<Ctx>>,
        bytes: u64,
    ) -> oneshot::Receiver<Result<(), WorkerExecutorError>> {
        let (done, result) = oneshot::channel();
        if self
            .lifecycle_jobs
            .send(LifecycleJob::ReconcileMemory {
                worker,
                bytes,
                done,
            })
            .is_err()
        {
            panic!("worker lifecycle actor stopped during memory reconciliation");
        }
        result
    }

    pub fn finalize_instantiation_memory(
        &self,
        worker: Arc<Worker<Ctx>>,
        bytes: u64,
        delta: u64,
    ) -> oneshot::Receiver<Result<(), WorkerExecutorError>> {
        let (done, result) = oneshot::channel();
        if self
            .lifecycle_jobs
            .send(LifecycleJob::FinalizeInstantiationMemory {
                worker,
                bytes,
                delta,
                done,
            })
            .is_err()
        {
            panic!("worker lifecycle actor stopped during instantiation finalization");
        }
        result
    }

    pub fn memory_limit_exceeded(&self, worker: Arc<Worker<Ctx>>, memory: LinearMemoryTracker) {
        if self
            .lifecycle_jobs
            .send(LifecycleJob::MemoryLimitExceeded { worker, memory })
            .is_err()
        {
            panic!(
                "Worker state actor for {} terminated unexpectedly",
                self.owned_agent_id
            );
        }
    }

    /// Writes the confirmation record of the filesystem snapshot `name`, as
    /// [`StatusJob::ConfirmFilesystemSnapshot`] says. The job holds `instance_guard` until it ends.
    /// A status task that has ended, or that drops the job, gives [`ConfirmOutcome::Deferred`].
    /// Only `Worker::confirm_as` calls it, after the owner gate lets the confirmation through.
    pub(super) async fn append_confirmation(
        &self,
        name: FilesystemSnapshotName,
        instance_guard: OwnedMutexGuard<WorkerLifecycle>,
        on_confirmed: OnConfirmed,
    ) -> ConfirmOutcome {
        self.commit
            .try_run_status_job(|done| StatusJob::ConfirmFilesystemSnapshot {
                name,
                instance_guard,
                on_confirmed,
                done,
            })
            .await
            .unwrap_or(ConfirmOutcome::Deferred)
    }

    pub(super) async fn record_periodic_snapshot_rejections(
        &self,
        rejected: HashSet<OplogIndex>,
    ) -> Result<(), WorkerExecutorError> {
        self.commit
            .run_status_job(|done| StatusJob::RecordPeriodicSnapshotRejections { rejected, done })
            .await
    }

    pub fn queue_ordered_oplog_entry(
        &self,
        worker: Arc<Worker<Ctx>>,
        entry: OplogEntry,
        wallet: Arc<OwnerWallet>,
        boundary: BoxFuture<'static, Result<Arc<CardEventBoundary>, WorkerExecutorError>>,
    ) -> oneshot::Receiver<Result<(), WorkerExecutorError>> {
        let (done, done_rx) = oneshot::channel();
        if self
            .lifecycle_jobs
            .send(LifecycleJob::OrderedOplogEntry {
                worker,
                entry: Box::new(entry),
                wallet,
                boundary,
                done,
            })
            .is_err()
        {
            panic!(
                "Worker state actor for {} terminated unexpectedly",
                self.owned_agent_id
            );
        }
        done_rx
    }
}

impl OwnerCommitController {
    pub(crate) async fn repaired_status(&self) -> Result<Arc<AgentStatusRecord>, OplogRefusal> {
        self.run_status_job(|done| StatusJob::RepairedStatus { done })
            .await
    }

    /// The caller derives both parts of `scope` from the same accepted entity invocation.
    /// The actor serializes the open-body check, deduplication and durable publication.
    pub async fn request_entity_cancel(
        &self,
        scope: golem_common::model::InvocationCancelScope,
        requests: Arc<super::cancel_requests::CancelRequests>,
    ) -> Result<(), WorkerExecutorError> {
        self.run_status_job(|done| StatusJob::RequestEntityCancel {
            scope,
            requests,
            done,
        })
        .await
    }

    /// Sends a job to the status task and waits for its reply. Gives `None` when the task has
    /// ended or dropped the job without a reply. It never panics.
    async fn try_run_status_job<R>(
        &self,
        make_job: impl FnOnce(oneshot::Sender<R>) -> StatusJob,
    ) -> Option<R> {
        let (done, done_rx) = oneshot::channel();
        self.status_jobs.send(make_job(done)).ok()?;
        done_rx.await.ok()
    }

    pub async fn commit_and_update_state(
        &self,
        level: CommitLevel,
    ) -> Result<OplogIndex, OplogRefusal> {
        self.run_status_job(|done| StatusJob::CommitAndUpdateState {
            level,
            committed: None,
            done,
        })
        .await
    }

    /// Sends a job to the status task and waits for its reply.
    ///
    /// Panics if the task is gone: orderly shutdown drains accepted jobs after external producers
    /// stop, so a missing reply means the actor failed or the caller submitted work after shutdown.
    async fn run_status_job<R>(&self, make_job: impl FnOnce(oneshot::Sender<R>) -> StatusJob) -> R {
        let (done, done_rx) = oneshot::channel();
        if self.status_jobs.send(make_job(done)).is_err() {
            panic!(
                "Worker state actor for {} terminated unexpectedly",
                self.owned_agent_id
            );
        }
        match done_rx.await {
            Ok(result) => result,
            Err(_) => panic!(
                "Worker state actor for {} dropped a request without replying",
                self.owned_agent_id
            ),
        }
    }
}

/// Whether the last automatic snapshot record of `status` has `name` and its confirmation.
fn confirmed_with_name(status: &AgentStatusRecord, name: &FilesystemSnapshotName) -> bool {
    status.last_automatic_snapshot.as_ref().is_some_and(|last| {
        matches!(&last.files, golem_common::model::SnapshotFiles::Confirmed(own) if own == name)
    })
}

/// What a confirmation job does before its append, after its first commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BeforeAppend {
    /// The job appends nothing and replies this. Nobody asks the admission.
    Reply(ConfirmOutcome),
    /// The job appends the confirmation record when this executor still admits work of the
    /// agent, and replies `Deferred` otherwise. The job asks the admission last.
    NeedsAdmission,
}

/// The reply of a confirmation job before its append, or `None` when the job appends the
/// confirmation record. It asks `admission` only when `decision` needs it, and at most once.
fn reply_before_append(
    decision: BeforeAppend,
    admission: impl FnOnce() -> bool,
) -> Option<ConfirmOutcome> {
    match decision {
        BeforeAppend::Reply(reply) => Some(reply),
        BeforeAppend::NeedsAdmission if !admission() => Some(ConfirmOutcome::Deferred),
        BeforeAppend::NeedsAdmission => None,
    }
}

/// Decides a confirmation job before its append, after its first commit, over the status and
/// before the admission of the shard.
fn confirmation_before_append(
    detached: bool,
    status: &AgentStatusRecord,
    name: &FilesystemSnapshotName,
) -> BeforeAppend {
    if detached {
        BeforeAppend::Reply(ConfirmOutcome::Deferred)
    } else if confirmed_with_name(status, name) {
        BeforeAppend::Reply(ConfirmOutcome::Confirmed)
    } else if status
        .last_automatic_snapshot
        .as_ref()
        .and_then(|last| last.files.name())
        != Some(name)
    {
        BeforeAppend::Reply(ConfirmOutcome::Superseded)
    } else {
        BeforeAppend::NeedsAdmission
    }
}

/// Decides a confirmation job after its append and its second commit. Only a status that folded
/// the confirmation of the record with `name` gives `Confirmed`.
fn confirmation_after_append(
    detached: bool,
    status: &AgentStatusRecord,
    name: &FilesystemSnapshotName,
) -> ConfirmOutcome {
    if !detached && confirmed_with_name(status, name) {
        ConfirmOutcome::Confirmed
    } else {
        ConfirmOutcome::Deferred
    }
}

fn queue_status_notification<Ctx: WorkerCtx>(
    lifecycle_jobs: &mpsc::UnboundedSender<LifecycleJob<Ctx>>,
    notification_queued: &AtomicBool,
) {
    if !notification_queued.swap(true, Ordering::AcqRel)
        && lifecycle_jobs
            .send(LifecycleJob::NotifyStatusChanged)
            .is_err()
    {
        notification_queued.store(false, Ordering::Release);
    }
}

/// The status a commit of the status task rebuilt from the oplog. The commit landed, but an oplog
/// that does not read cannot give its status: that is returned as the refusal, and the caller that
/// receives it fails the agent with the cause. Nothing is latched, so a later commit can succeed.
/// Any other failure is fail-stop.
pub(super) fn reconstructed_status(
    status: Result<Option<AgentStatusRecord>, StatusError>,
) -> Result<AgentStatusRecord, OplogRefusal> {
    match status {
        Ok(Some(status)) => Ok(status),
        // An established actor rebuilds a nonempty fixed horizon. Missing entries and regions
        // that invalidate the empty baseline are unreadable oplogs, not an absent worker.
        Ok(None) => panic!("worker oplog disappeared during status reconstruction"),
        Err(StatusError::Unreadable(unreadable)) => Err(OplogRefusal::Unreadable(unreadable)),
        Err(error) => panic!("oplog status reconstruction: {error}"),
    }
}

/// Answers the storage or ordered-handoff receipt and returns the report or typed failure.
/// An unreadable error is a report that failed after the successful storage milestone, which
/// answers the receipt. Fenced and ArchiveWrite refuse the milestone and latch later writes.
/// Other write errors are fail-stop.
fn settle_commit(
    result: Result<BTreeMap<OplogIndex, OplogEntry>, OplogError>,
    committed: Option<CommitReceipt>,
) -> Result<BTreeMap<OplogIndex, OplogEntry>, OplogRefusal> {
    match result {
        Ok(entries) => {
            if let Some(committed) = committed {
                committed.committed();
            }
            Ok(entries)
        }
        Err(error) => match error.into_refusal() {
            Ok(refusal) => {
                if let Some(committed) = committed {
                    match &refusal {
                        OplogRefusal::Unreadable(_) => committed.committed(),
                        _ => committed.refused(&refusal),
                    }
                }
                Err(refusal)
            }
            Err(error) => panic!("oplog write: {error}"),
        },
    }
}

async fn complete_status_job<R>(transaction: impl Future<Output = R>, done: oneshot::Sender<R>) {
    let result = transaction.await;
    let _ = done.send(result);
}

impl<Ctx: WorkerCtx> StatusState<Ctx> {
    async fn record_periodic_snapshot_rejections(
        &self,
        rejected: HashSet<OplogIndex>,
    ) -> Result<(), WorkerExecutorError> {
        self.commit_and_update_state(CommitLevel::Always, None)
            .await
            .map_err(|refusal| refused_error(&refusal))?;
        let status = self.last_known_status.load_full();
        let current = persisted_rejections(&status, self.fingerprint);
        let indexes: Vec<_> = kept_rejections(&status, current.iter().copied().chain(rejected))
            .into_iter()
            .collect();
        if indexes == current {
            return Ok(());
        }
        self.oplog
            .add(OplogEntry::PeriodicSnapshotRejections {
                timestamp: Timestamp::now_utc(),
                fingerprint: self.fingerprint,
                indexes,
            })
            .await
            .map_err(|error| match error.into_refusal() {
                Ok(refusal) => refused_error(&self.refused(refusal)),
                Err(error) => WorkerExecutorError::from(error),
            })?;
        self.commit_and_update_state(CommitLevel::Always, None)
            .await
            .map_err(|refusal| refused_error(&refusal))?;
        Ok(())
    }

    async fn has_recorded_result(
        &self,
        status: &AgentStatusRecord,
        id: &InvocationId,
    ) -> Result<bool, WorkerExecutorError> {
        if status.invocation_results.contains_key(id) {
            return Ok(true);
        }
        if !status.invocation_results.might_contain(id) {
            return Ok(false);
        }
        let service = self.deps.worker_service();
        service
            .catch_up_invocation_result_index(
                &self.owned_agent_id,
                self.agent_mode,
                self.fingerprint,
                status,
            )
            .await?;
        match service
            .lookup_invocation_result_index(&self.owned_agent_id, self.fingerprint, status, id)
            .await
            .map_err(WorkerExecutorError::recovery_required)?
        {
            crate::services::worker::InvocationResultIndexLookup::Found(_) => Ok(true),
            crate::services::worker::InvocationResultIndexLookup::DefinitiveMiss => Ok(false),
            crate::services::worker::InvocationResultIndexLookup::Incomplete => {
                Err(WorkerExecutorError::recovery_required(
                    "Cannot establish awaited RPC reservation identity",
                ))
            }
        }
    }

    /// The confirmation job of a filesystem snapshot. It commits, checks that the status is
    /// attached and that the last automatic snapshot record has `name`, checks that this executor
    /// still admits work of the agent, appends the confirmation record, commits, and decides from
    /// the folded status. A commit or append the oplog refuses because the shard has a new owner
    /// gives `Deferred`; the refusal has already started the retirement of the agent. A failed
    /// archive write and an append that fails for another cause also give `Deferred`. A commit that
    /// fails for a cause other than a refusal panics in `commit_and_update_state`, as every commit
    /// of the status task does.
    async fn confirm_filesystem_snapshot(&self, name: FilesystemSnapshotName) -> ConfirmOutcome {
        if self
            .commit_and_update_state(CommitLevel::Always, None)
            .await
            .is_err()
        {
            return ConfirmOutcome::Deferred;
        }
        // The admission reads the clock and the shard assignment, so it is asked last, and only
        // when the decision needs it.
        let admitted = || {
            self.deps
                .shard_service()
                .check_admission(&self.owned_agent_id.agent_id)
                .is_ok()
        };
        match reply_before_append(
            confirmation_before_append(
                self.detached.load(Ordering::Acquire),
                &self.last_known_status.load(),
                &name,
            ),
            admitted,
        ) {
            Some(reply) => reply,
            None => {
                match self
                    .oplog
                    .add(OplogEntry::snapshot_confirmed(name.clone()))
                    .await
                {
                    Ok(_) => {}
                    Err(error) => {
                        match error.into_refusal() {
                            Ok(refusal) => {
                                self.refused(refusal);
                            }
                            Err(error) => warn!(
                                error = %error,
                                "Failed to append the confirmation of a filesystem snapshot"
                            ),
                        }
                        return ConfirmOutcome::Deferred;
                    }
                }
                if self
                    .commit_and_update_state(CommitLevel::Always, None)
                    .await
                    .is_err()
                {
                    return ConfirmOutcome::Deferred;
                }
                confirmation_after_append(
                    self.detached.load(Ordering::Acquire),
                    &self.last_known_status.load(),
                    &name,
                )
            }
        }
    }

    /// Rebuilds a detached status before a job decides on it: a detached status is not a fold of
    /// the oplog.
    async fn repair_detached_status(&self) -> Result<(), OplogRefusal> {
        if self.detached.load(Ordering::Acquire) {
            self.commit_and_update_state(CommitLevel::Always, None)
                .await?;
        }
        Ok(())
    }

    /// Commits and folds, and calls `notify` when the status changed or was not rebuilt. When
    /// the entries are stored but the status was not rebuilt, a caller that took the receipt may
    /// no longer wait for the reply, so the owner is woken to repair the detached status itself
    /// before it chooses more work.
    async fn commit_and_notify(
        &self,
        commit_level: CommitLevel,
        committed: Option<CommitReceipt>,
        notify: impl Fn(),
    ) -> Result<(), OplogRefusal> {
        let changed = self
            .commit_and_update_state(commit_level, committed)
            .await
            .inspect_err(|refusal| {
                if matches!(refusal, OplogRefusal::Unreadable(_)) {
                    notify();
                }
            })?;
        if changed {
            notify();
        }
        Ok(())
    }

    /// Retires the agent when an append was refused because its shard moved.
    fn retire_if_fenced(&self, error: &OplogError) {
        if let OplogError::Fenced(fence) = error {
            self.retire_fenced_agent(fence.clone());
        }
    }

    /// Acts on a refusal of a commit and returns it. A fence retires the agent. A failed archive
    /// write is left to the next write of the agent, which the oplog refuses with the same error:
    /// that write fails the invocation, the start or the periodic work, and the agent stops with
    /// the cause.
    fn refused(&self, refusal: OplogRefusal) -> OplogRefusal {
        if let Some(fence) = refusal.fence() {
            self.retire_fenced_agent(fence.clone());
        }
        refusal
    }

    /// Retires the agent after a background oplog write was refused because its shard moved.
    ///
    /// Spawned rather than awaited: this runs on the status task, which must never take the
    /// worker's instance lock (callers holding that lock await status jobs), and the stop inside
    /// [`Worker::interrupt_and_retire`] does take it. Handing the stop to an independent task keeps
    /// that discipline while still dropping the agent from this executor - which recording the
    /// retirement alone would not do, because on a background path nothing else is unwinding to
    /// carry the stop out.
    ///
    /// Only the generation this actor belongs to is retired, identified by the status cell the
    /// two share. By the time the task runs that generation may be gone and a newer one cached
    /// under the same id, which is left alone: at a stale epoch its own open latches the fence and
    /// retires it, and at a re-granted epoch it is legitimately this executor's.
    fn retire_fenced_agent(&self, fence: OplogFence) {
        let active_agents = self.deps.active_agents();
        let owned_agent_id = self.owned_agent_id.clone();
        let status_cell = self.last_known_status.clone();
        tokio::spawn(async move {
            if let Some(worker) = active_agents.try_get_cached(&owned_agent_id).await
                && worker.shares_status_cell(&status_cell)
            {
                let _ = worker
                    .interrupt_and_retire(
                        InterruptKind::ShardLost,
                        RetirementReason::Fenced(Some(fence)),
                    )
                    .await;
            }
        });
    }

    /// Commits the oplog, acknowledges the persistence milestone, then folds or reconstructs
    /// the projection before another status job can run. Returns whether status was republished.
    ///
    /// A commit the oplog refused, because the shard has a new owner or an archive layer did not
    /// store the entries, is returned as the refusal rather than folded into "unchanged": a caller
    /// whose entry was only buffered until this commit must not report it as written. A commit
    /// whose report or status rebuild cannot read the oplog returns `OplogRefusal::Unreadable`.
    /// Its storage or ordered-handoff milestone succeeded. The status stays detached until a
    /// later fold or rebuild succeeds; the refusal itself is not latched.
    async fn commit_and_update_state(
        &self,
        commit_level: CommitLevel,
        committed: Option<CommitReceipt>,
    ) -> Result<bool, OplogRefusal> {
        // Keep the status fold and rebuild future out of each job in the actor's poll frame.
        Box::pin(self.commit_and_update_state_with_wallet(commit_level, committed, None))
            .await
            .map(|outcome| outcome.changed)
    }

    async fn commit_and_update_state_with_wallet(
        &self,
        commit_level: CommitLevel,
        committed: Option<CommitReceipt>,
        wallet_commit: Option<&WalletCommit>,
    ) -> Result<CommittedOutcome, OplogRefusal> {
        // Sample before committing: a later sample could include new, uncommitted appends.
        // Reading the index is not a write, so a fenced oplog still answers it; the sample is
        // only consumed on the path where the commit below succeeded.
        let appended_through = self.oplog.current_oplog_index().await;
        // Only a failed rebuild or a failed report leaves the status detached between status jobs.
        let repairing = self.detached.load(Ordering::Acquire);
        let commit = self.oplog.commit(commit_level).await;
        let new_entries = match settle_commit(commit, committed) {
            Ok(entries) => entries,
            Err(refusal) => {
                // The report of a stored commit failed: the status misses its entries.
                if matches!(&refusal, OplogRefusal::Unreadable(_)) {
                    self.detached.store(true, Ordering::Release);
                    self.status_flusher.invalidate_baseline().await;
                }
                return Err(self.refused(refusal));
            }
        };

        let mut authority_change_count = new_entries
            .values()
            .filter(|entry| is_authority_state_entry(entry))
            .count() as u64;

        let old_status = self.last_known_status.load_full();
        if new_entries.iter().any(|(index, entry)| {
            *index > old_status.oplog_idx
                && matches!(entry, OplogEntry::AgentInvocationStarted { .. })
        }) {
            self.invocation_start_status.store(Some(old_status.clone()));
        }
        let (updated_status, receipt_gap, horizon) = fold_committed_status(
            &self.deps,
            &self.owned_agent_id,
            self.oplog.as_ref(),
            self.agent_mode,
            commit_level,
            appended_through,
            old_status.as_ref().clone(),
            new_entries,
        )
        .await;
        let (updated_status, reconstructed) = match updated_status {
            // A status that an earlier rebuild left detached is repaired by this fold: it is
            // published, attached and flushed as a rebuilt one.
            Ok(Some(status)) => (status, repairing),
            Ok(None) | Err(_) => {
                // Suppress background cache writes until the replacement projection is installed.
                self.detached.store(true, Ordering::Release);
                self.status_flusher.invalidate_baseline().await;
                let reader = StatusOplogReader::new(
                    &self.deps,
                    &self.owned_agent_id,
                    self.agent_mode,
                    Some(self.oplog.as_ref()),
                    horizon,
                );
                let baseline = self
                    .invocation_start_status
                    .load_full()
                    .map(|status| status.as_ref().clone());
                let status = calculate_status_with_reader(&self.deps, &reader, baseline, || async {
                    self.deps.worker_service()
                        .read_status_checkpoint(&self.owned_agent_id, self.fingerprint, self.agent_mode)
                        .await
                        .unwrap_or_else(|error| {
                            debug!(agent_id = %self.owned_agent_id, %error, "Status checkpoint unavailable; rebuilding from oplog");
                            None
                        })
                }).await;
                (reconstructed_status(status)?, true)
            }
        };
        if receipt_gap || reconstructed {
            // Repair may expose authority changes absent from the commit receipt.
            authority_change_count = authority_change_count.max(1);
        }

        // Compared without the indexes, which move on nearly every fold, to tell a fold that changed
        // other fields. The start-status filter in `calculate_plugin_status` prunes checkpoints
        // even with no entries. Do not bypass the fold on an empty receipt.
        let mut updated_status = updated_status;
        let updated_index = updated_status.oplog_idx;
        let updated_state_index = updated_status.state_oplog_idx;
        updated_status.oplog_idx = old_status.oplog_idx;
        updated_status.state_oplog_idx = old_status.state_oplog_idx;
        let fields_changed = reconstructed || updated_status != *old_status;
        updated_status.oplog_idx = updated_index;
        updated_status.state_oplog_idx = updated_state_index;
        let changed = if fields_changed || updated_index != old_status.oplog_idx {
            let updated_status = self.update_last_known_status(updated_status).await;
            if reconstructed {
                self.detached.store(false, Ordering::Release);
                if let Err(error) = self.status_flusher.flush(FlushReason::Forced).await {
                    debug!(agent_id = %self.owned_agent_id, %error, "Reconstructed status cache flush failed; background flusher will retry");
                }
            }
            self.schedule_oplog_archive_if_needed(&old_status, &updated_status)
                .await;
            super::retention::schedule(
                &self.deps,
                &self.owned_agent_id,
                self.fingerprint,
                self.standalone_invocation_id,
                &updated_status,
            )
            .await;
            true
        } else {
            false
        };

        let wallet_publication = wallet_commit.map_or(Ok(()), |wallet| wallet.publish());
        if wallet_publication.is_err()
            || wallet_commit
                .is_some_and(|wallet| matches!(wallet.entry(), OplogEntry::SuccessfulUpdate { .. }))
        {
            authority_change_count = authority_change_count.max(1);
        }

        // This release-publish is deliberately owned by the cancellation-proof
        // status actor and happens only after the committed entries were folded
        // or reconstructed. A producer cannot report success
        // for a committed card event while authorization still considers the
        // old generation current.
        if authority_change_count != 0 {
            self.published_authority_generation
                .fetch_add(authority_change_count, Ordering::Release);
        }

        Ok(CommittedOutcome {
            changed,
            fields_changed,
            wallet_publication,
        })
    }

    /// Publishes a new status and hands the (previous, new) pair to the flusher, which updates
    /// the `RunningWorkers` recovery index synchronously and either marks the worker dirty for
    /// the background sweeper or writes the blob inline (when background flushing is disabled).
    ///
    /// Returns the published record. The `Arc` is built before the swap and shared with the
    /// follow-up work, so the record itself is never copied here: it is large, and this runs on
    /// every commit that changed the status.
    async fn update_last_known_status(
        &self,
        new_status: AgentStatusRecord,
    ) -> Arc<AgentStatusRecord> {
        let previous_metrics_status = self.metrics_status.status();
        let new_status = Arc::new(new_status);
        let previous_status = self.last_known_status.swap(new_status.clone());
        self.metrics_status
            .update(previous_metrics_status, new_status.reported_status());
        self.status_flusher
            .on_status_changed(&previous_status, &new_status)
            .await;
        new_status
    }

    async fn schedule_oplog_archive_if_needed(
        &self,
        old_status: &AgentStatusRecord,
        new_status: &AgentStatusRecord,
    ) {
        // Teardown drains an ephemeral oplog, and the oplog sweep archives one stranded by a
        // crashed pod, so registering an archive per ephemeral invocation would only cost a
        // scheduler-storage write. With the sweep disabled nothing else covers the crash case, so
        // the registration still happens. See `OplogSweepConfig::enabled`.
        if self.agent_mode == AgentMode::Ephemeral && self.deps.config().oplog.sweep.enabled {
            return;
        }

        if old_status.status != new_status.status
            && matches!(
                new_status.status,
                AgentStatus::Idle | AgentStatus::Failed | AgentStatus::Exited
            )
        {
            let archive_interval = self.deps.config().oplog.archive_interval;
            let last_oplog_index = new_status.oplog_idx;

            debug!(
                worker_id = %self.owned_agent_id,
                new_status = ?new_status.status,
                "Scheduling ArchiveOplog after status transition"
            );

            self.deps
                .scheduler_service()
                .schedule(
                    jiff::Timestamp::now() + archive_interval,
                    ScheduledAction::ArchiveOplog {
                        account_id: self.created_by,
                        owned_agent_id: self.owned_agent_id.clone(),
                        agent_mode: self.agent_mode,
                        target_worker_fingerprint: self.fingerprint,
                        last_oplog_index,
                        next_after: archive_interval,
                    },
                )
                .await;
        }
    }
}

struct CommittedOutcome {
    changed: bool,
    /// Whether the status changed in more than its oplog index.
    fields_changed: bool,
    wallet_publication: Result<(), WalletPublicationFailure>,
}

fn is_authority_state_entry(entry: &OplogEntry) -> bool {
    matches!(
        entry,
        OplogEntry::CardEventQueued { .. }
            | OplogEntry::CardInstalled { .. }
            | OplogEntry::CardInstallFailed { .. }
            | OplogEntry::CardRevoked { .. }
            | OplogEntry::CardExpired { .. }
            | OplogEntry::CardDerived { .. }
            | OplogEntry::CardTransferStarted { .. }
            | OplogEntry::CardTransferred { .. }
            | OplogEntry::CardRevokedCascade { .. }
            | OplogEntry::CardTransferConfirmed { .. }
    )
}

/// The admission checks of a new invocation request, which the append job runs against the
/// status it appends to: the reentrant call and the pending bound.
pub(in crate::worker) struct AppendAdmission {
    /// The admission policy of the agent at the component revision it was resolved for. Only a
    /// request whose call tree lists the agent needs it; the pending bound alone does not.
    pub policy: Option<(
        crate::worker::invocation_loop::AdmissionPolicy,
        golem_common::model::component::ComponentRevision,
    )>,
    /// The invocations of this agent that the request's call tree lists.
    pub ancestors_here: std::collections::BTreeSet<golem_common::base_model::AncestorInvocation>,
    pub operation: golem_common::model::InvocationOperation,
    /// Whether the caller waits for the result: false for a call that returns an invocation
    /// handle, such as a trigger.
    pub caller_waits: bool,
    /// Whether a snapshot load or save of the agent runs, read when the job runs.
    pub agent_work_runs: Arc<std::sync::atomic::AtomicBool>,
    /// The invocations of the agent that wait in an import, read when the job runs.
    pub held: Arc<crate::worker::invocation_loop::HeldInvocations>,
    pub pending_bound: std::num::NonZeroUsize,
    pub pending_bound_retry_after: std::time::Duration,
}

impl AppendAdmission {
    fn check(
        &self,
        status: &AgentStatusRecord,
        agent_id: &golem_common::model::AgentId,
    ) -> Result<(), WorkerExecutorError> {
        use crate::worker::invocation_loop::{AppendCheck, AppendRequest, pending_bound_full};
        let now = golem_common::model::Timestamp::now_utc();
        let check = match &self.policy {
            Some((policy, _)) => policy.check_append(
                status,
                AppendRequest {
                    ancestors_here: &self.ancestors_here,
                    operation: &self.operation,
                    caller_waits: self.caller_waits,
                },
                self.agent_work_runs.load(Ordering::Acquire),
                &self.held,
                self.pending_bound,
                now,
            ),
            None if pending_bound_full(status, self.pending_bound, now) => {
                AppendCheck::PendingBoundFull
            }
            None => AppendCheck::Append,
        };
        match check {
            AppendCheck::Append => Ok(()),
            AppendCheck::ReentrantCall => Err(WorkerExecutorError::reentrant_call(agent_id)),
            AppendCheck::PendingBoundFull => Err(WorkerExecutorError::PendingBoundFull {
                agent_id: *agent_id,
                retry_after_seconds: self.pending_bound_retry_after.as_secs(),
            }),
        }
    }
}

/// How a target cancels the invocation of a dropped call that has not finished.
pub struct DroppedInvocationCancellation {
    pub disposition: DroppedRpcCancelDisposition,
    /// The pending invocations that `entries` cancel, whose waiters must be woken.
    pub withdrawn: Vec<InvocationId>,
    pub entries: Vec<OplogEntry>,
}

/// Withdraws the invocation `id` when it is pending, or requests the cancellation of one that
/// started. `None` when it is neither.
pub fn cancel_unfinished_invocation(
    status: &AgentStatusRecord,
    agent_mode: AgentMode,
    fingerprint: AgentFingerprint,
    id: InvocationId,
) -> Option<DroppedInvocationCancellation> {
    let is_pending = |id: &InvocationId| {
        status
            .pending_invocations
            .iter()
            .any(|pending| pending.has_idempotency_key(id))
    };
    let pending = is_pending(&id);
    let started = (!super::invocations::runs_no_more(status)
        && status
            .running
            .get(&id)
            .is_some_and(|running| running.accepts_cancel_request()))
        || (pending && agent_mode == AgentMode::Ephemeral && status.ephemeral_execution_begun);
    if started {
        return Some(DroppedInvocationCancellation {
            disposition: DroppedRpcCancelDisposition::Requested,
            withdrawn: Vec::new(),
            entries: (!status.cancel_requests.contains_key(&id.into()))
                .then(|| OplogEntry::invocation_cancel_requested(id, None))
                .into_iter()
                .collect(),
        });
    }
    if !pending {
        return None;
    }
    let constructor = InvocationId::constructor(fingerprint);
    let mut withdrawn = Vec::new();
    if agent_mode == AgentMode::Ephemeral && is_pending(&constructor) {
        withdrawn.push(constructor);
    }
    withdrawn.push(id);
    Some(DroppedInvocationCancellation {
        disposition: DroppedRpcCancelDisposition::Withdrawn,
        entries: withdrawn
            .iter()
            .map(|id| OplogEntry::cancel_pending_invocation(*id, None, None))
            .collect(),
        withdrawn,
    })
}

fn validate_admission(
    status: &AgentStatusRecord,
    active: &BTreeMap<Uuid, ActiveInvocationAdmission>,
    id: &InvocationId,
    admission: Option<&InvocationAdmission>,
) -> Result<(), WorkerExecutorError> {
    let reservation = status.awaited_rpc.reservations.get(id);
    match admission {
        None if reservation.is_none() => Ok(()),
        Some(admission) if admission.invocation_id == *id => {
            let grant = active
                .get(&admission.token)
                .filter(|grant| grant.invocation_id == *id)
                .ok_or_else(|| {
                    WorkerExecutorError::invalid_request("Invocation admission has retired")
                })?;
            match (grant.reservation_index, reservation) {
                (None, None) => Ok(()),
                (Some(reserved_at), Some(reservation))
                    if reservation.index == reserved_at
                        && reservation.disposition.is_none()
                        && reservation.observation.is_none() =>
                {
                    Ok(())
                }
                _ => Err(WorkerExecutorError::invalid_request(
                    "Awaited RPC admission is no longer permitted",
                )),
            }
        }
        _ => Err(WorkerExecutorError::invalid_request(
            "Invocation identity requires its awaited RPC proof",
        )),
    }
}

fn can_append_invocation(
    status: &AgentStatusRecord,
    idempotency_key: &InvocationId,
    expected_result_generation: u64,
    expected_revert_generation: u64,
) -> bool {
    status.invocation_results.change_generation() == expected_result_generation
        && status.invocation_results.revert_generation() == expected_revert_generation
        && !status.invocation_results.contains_key(idempotency_key)
        && !status.is_executing(idempotency_key)
        && !status
            .pending_invocations
            .iter()
            .any(|invocation| invocation.has_idempotency_key(idempotency_key))
}

#[cfg(test)]
mod report_tests;

#[cfg(test)]
mod tests {
    use super::{
        CommitReceipt, LifecycleJob, OwnerCommitController, StatusJob, WorkerStateActor,
        WorkerStateActorStop, can_append_invocation, complete_status_job, settle_commit,
    };
    use crate::services::oplog::{CommitLevel, Oplog, OplogRefusal, gated_ephemeral_fixture};
    use crate::workerctx::default::Context;
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::oplog::OplogEntry;
    use golem_common::model::oplog::OplogIndex;
    use golem_common::model::{
        AgentId, AgentStatusRecord, InvocationId, OwnedAgentId, PendingInvocationRef, Timestamp,
    };
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use test_r::{test, timeout};
    use tokio::sync::{Notify, mpsc, oneshot};
    use uuid::Uuid;

    #[test]
    #[timeout("30s")]
    async fn stop_drains_lifecycle_status_work_and_retains_cancelled_joins() {
        for pause_stage in 0..3 {
            for (panic_lifecycle, panic_status) in
                [(false, false), (true, false), (false, true), (true, true)]
            {
                let entered = Arc::new(Notify::new());
                let release = Arc::new(Notify::new());
                let status_finished = Arc::new(AtomicBool::new(false));
                let lifecycle_finished = Arc::new(AtomicBool::new(false));
                let finalized = Arc::new(AtomicBool::new(false));
                let (status_jobs, mut status_rx) = mpsc::unbounded_channel();
                let (lifecycle_jobs, mut lifecycle_rx) = mpsc::unbounded_channel();
                let status_task = tokio::spawn({
                    let entered = entered.clone();
                    let release = release.clone();
                    let finished = status_finished.clone();
                    async move {
                        // A lifecycle job must be able to submit status work before status Stop.
                        let Some(StatusJob::Status { done }) = status_rx.recv().await else {
                            panic!("status actor stopped before lifecycle work finished");
                        };
                        done.send(Arc::new(AgentStatusRecord::default())).unwrap();
                        assert!(matches!(status_rx.recv().await, Some(StatusJob::Stop)));
                        if pause_stage == 1 {
                            entered.notify_one();
                            release.notified().await;
                        }
                        finished.store(true, Ordering::Release);
                        assert!(!panic_status, "injected status actor panic");
                    }
                });
                let lifecycle_task = tokio::spawn({
                    let status_jobs = status_jobs.clone();
                    let entered = entered.clone();
                    let release = release.clone();
                    let finished = lifecycle_finished.clone();
                    async move {
                        assert!(matches!(
                            lifecycle_rx.recv().await,
                            Some(LifecycleJob::Stop)
                        ));
                        let (done, response) = oneshot::channel();
                        assert!(status_jobs.send(StatusJob::Status { done }).is_ok());
                        response.await.unwrap();
                        if pause_stage == 0 {
                            entered.notify_one();
                            release.notified().await;
                        }
                        finished.store(true, Ordering::Release);
                        assert!(!panic_lifecycle, "injected lifecycle actor panic");
                    }
                });
                let stop = WorkerStateActorStop::new(
                    {
                        let lifecycle_jobs = lifecycle_jobs.clone();
                        move || {
                            let _ = lifecycle_jobs.send(LifecycleJob::Stop);
                        }
                    },
                    lifecycle_task,
                    status_jobs.clone(),
                    status_task,
                    {
                        let entered = entered.clone();
                        let release = release.clone();
                        let finalized = finalized.clone();
                        let status_finished = status_finished.clone();
                        let lifecycle_finished = lifecycle_finished.clone();
                        async move {
                            assert!(status_finished.load(Ordering::Acquire));
                            assert!(lifecycle_finished.load(Ordering::Acquire));
                            if pause_stage == 2 {
                                entered.notify_one();
                                release.notified().await;
                            }
                            finalized.store(true, Ordering::Release);
                        }
                    },
                );
                let weak_stop = Arc::downgrade(&stop);
                let owned_agent_id =
                    OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 1));
                let actor = Arc::new(WorkerStateActor::<Context> {
                    commit: Arc::new(OwnerCommitController {
                        status_jobs,
                        owned_agent_id: owned_agent_id.clone(),
                    }),
                    lifecycle_jobs,
                    stop,
                    owned_agent_id,
                });
                if pause_stage == 2 {
                    // No explicit stop: dropping the old shell must initiate the same drain.
                    drop(actor);
                    entered.notified().await;
                } else {
                    let first = tokio::spawn({
                        let actor = actor.clone();
                        async move { actor.stop_handle().stop_and_wait().await }
                    });
                    entered.notified().await;
                    first.abort();
                    assert!(first.await.unwrap_err().is_cancelled());
                    drop(actor);
                }
                // The completion driver keeps a weak registration upgradeable after shell Drop.
                let stop = weak_stop.upgrade().unwrap();
                let mut retry = Box::pin(stop.stop_and_wait());
                let mut overlapping = Box::pin(stop.wait());
                assert!(futures::poll!(retry.as_mut()).is_pending());
                assert!(futures::poll!(overlapping.as_mut()).is_pending());
                assert!(!finalized.load(Ordering::Acquire));
                release.notify_one();
                let (result, overlapping) = tokio::join!(retry, overlapping);
                assert!(lifecycle_finished.load(Ordering::Acquire));
                assert!(status_finished.load(Ordering::Acquire));
                assert!(finalized.load(Ordering::Acquire));
                assert_eq!(result, overlapping);
                assert_eq!(result, stop.stop_and_wait().await);
                assert_eq!(result.is_err(), panic_lifecycle || panic_status);
                if let Err(error) = result {
                    assert_eq!(
                        error.contains("Worker lifecycle actor failed"),
                        panic_lifecycle
                    );
                    assert_eq!(error.contains("status actor failed"), panic_status);
                }
                drop(stop);
                while weak_stop.upgrade().is_some() {
                    tokio::task::yield_now().await;
                }
            }
        }
    }

    /// A commit of the status task on an ephemeral oplog whose archive layer did not store the
    /// entries answers the receipt and the caller with the latched archive write, and does not
    /// panic: the agent stops with the cause, and the process stays up.
    #[test]
    #[timeout("30s")]
    async fn a_commit_refused_by_a_failed_archive_write_answers_without_a_panic() {
        let fixture = gated_ephemeral_fixture(100).await;
        fixture
            .oplog
            .add(OplogEntry::suspend().rounded())
            .await
            .unwrap();
        fixture.oplog.commit(CommitLevel::Deferred).await.unwrap();
        fixture.archive.wait_for_appends(1).await;
        fixture.archive.fail_appends();

        let (receipt, answer) = oneshot::channel();
        let settled = settle_commit(
            fixture.oplog.commit(CommitLevel::Always).await,
            Some(CommitReceipt::Refusable(receipt)),
        );

        let Err(
            refusal @ OplogRefusal::ArchiveWrite(crate::services::oplog::ArchiveWriteFailure {
                level: 0,
                ..
            }),
        ) = settled
        else {
            panic!("the commit must be refused by the archive write: {settled:?}");
        };
        assert_eq!(answer.await.unwrap(), Err(refusal));
        assert!(
            fixture
                .oplog
                .commit(CommitLevel::Always)
                .await
                .is_err_and(|error| matches!(
                    error,
                    crate::services::oplog::OplogError::ArchiveWrite(_)
                ))
        );
    }

    /// Commits the oplog the way the status task does and returns what the receipt answered.
    async fn receipt_of_a_commit(
        oplog: &Arc<dyn Oplog>,
    ) -> (
        Result<std::collections::BTreeMap<OplogIndex, OplogEntry>, OplogRefusal>,
        Result<(), OplogRefusal>,
    ) {
        let (receipt, answer) = oneshot::channel();
        let commit = oplog.commit(CommitLevel::Always).await;
        let settled = settle_commit(commit, Some(CommitReceipt::Refusable(receipt)));
        (settled, answer.await.unwrap())
    }

    /// Gate: a commit that stored its batch and failed only to read its report answers the
    /// receipt as committed, and returns the unreadable report.
    #[test]
    #[timeout("30s")]
    async fn a_commit_whose_report_alone_fails_answers_the_receipt() {
        let storage = Arc::new(crate::services::oplog::tests::ReadCountingIndexedStorage::new());
        let service = crate::services::oplog::test_oplog_service(storage.clone()).await;
        let oplog = crate::services::oplog::create_test_oplog(
            &service,
            crate::test_agent_id("report-only-receipt"),
        )
        .await
        .unwrap();
        crate::services::oplog::add_grow_memory_entries(&oplog, 80..=80).await;
        oplog
            .wait_for_replicas(1, std::time::Duration::from_secs(1))
            .await
            .unwrap();
        crate::services::oplog::add_grow_memory_entries(&oplog, 81..=81).await;
        storage.set_read_error(Some(crate::storage::indexed::IndexedStorageError::Other(
            "report read failure".to_string(),
        )));

        let (settled, receipt) = receipt_of_a_commit(&oplog).await;
        storage.set_read_error(None);

        assert!(
            matches!(settled, Err(OplogRefusal::Unreadable(_))),
            "{settled:?}"
        );
        assert_eq!(receipt, Ok(()));
    }

    fn pending_invocation(key: InvocationId) -> PendingInvocationRef {
        PendingInvocationRef {
            ancestors_here: Default::default(),
            timestamp: Timestamp::now_utc(),
            not_before: None,
            oplog_index: OplogIndex::INITIAL,
            idempotency_key: Some(key),
            manual_update_target_revision: None,
            operation: None,
            caller_waits: true,
            creation_record: None,
        }
    }

    fn with_candidate(
        name: Option<&golem_common::model::oplog::FilesystemSnapshotName>,
        confirmed: bool,
    ) -> AgentStatusRecord {
        AgentStatusRecord {
            last_automatic_snapshot: Some(golem_common::model::AutomaticSnapshot {
                index: OplogIndex::from_u64(10),
                timestamp: golem_common::model::Timestamp::from(1_000),
                component_revision: golem_common::model::component::ComponentRevision::INITIAL,
                files: match (name, confirmed) {
                    (Some(name), true) => {
                        golem_common::model::SnapshotFiles::Confirmed(name.clone())
                    }
                    (name, _) => golem_common::model::SnapshotFiles::named(name.cloned()),
                },
                bootstrap: None,
            }),
            ..AgentStatusRecord::default()
        }
    }

    /// A confirmation gives `Confirmed` only from a status that folded the new confirmation
    /// record. When no other entry follows, the names that a start can select from that status
    /// are the own name of the job and the name of the previous usable record.
    #[test]
    fn a_confirmed_answer_selects_the_own_name_and_the_previous_usable_name_of_the_folded_status() {
        use super::{ConfirmOutcome, confirmation_after_append};
        use crate::worker::snapshot_selection::names_in_use;
        use golem_common::model::oplog::{FilesystemSnapshotName, OplogEntry, OplogPayload};
        let (previous, own) = (
            FilesystemSnapshotName::periodic(),
            FilesystemSnapshotName::periodic(),
        );
        let snapshot = |name: &FilesystemSnapshotName| OplogEntry::Snapshot {
            timestamp: Timestamp::now_utc(),
            data: OplogPayload::Inline(Box::new(vec![])),
            mime_type: "application/octet-stream".to_string(),
            active_cards: Vec::new(),
            wallet_generation: 0,
            filesystem_snapshot: Some(name.clone()),
            bootstrap: None,
        };
        let fold = |status: AgentStatusRecord, entries: Vec<(u64, OplogEntry)>| {
            crate::worker::status::update_status_with_new_entries(
                golem_common::model::agent::AgentMode::Durable,
                status,
                entries
                    .into_iter()
                    .map(|(index, entry)| (OplogIndex::from_u64(index), entry))
                    .collect(),
                &golem_common::model::RetryConfig::default(),
            )
            .unwrap()
            .unwrap()
        };
        let before = fold(
            AgentStatusRecord {
                oplog_idx: OplogIndex::from_u64(1),
                ..AgentStatusRecord::default()
            },
            vec![
                (2, snapshot(&previous)),
                (3, OplogEntry::snapshot_confirmed(previous.clone())),
                (4, snapshot(&own)),
            ],
        );
        let after = fold(
            before.clone(),
            vec![(5, OplogEntry::snapshot_confirmed(own.clone()))],
        );

        assert_eq!(
            confirmation_after_append(false, &before, &own),
            ConfirmOutcome::Deferred
        );
        assert_eq!(
            confirmation_after_append(false, &after, &own),
            ConfirmOutcome::Confirmed
        );
        let mut kept = [own, previous];
        kept.sort_unstable_by(|left, right| left.as_str().cmp(right.as_str()));
        assert_eq!(names_in_use(&after), Box::from(kept));
    }

    #[test]
    fn a_confirmation_job_goes_on_to_the_admission_only_for_the_unconfirmed_candidate() {
        use super::{BeforeAppend, ConfirmOutcome, confirmation_before_append};
        use golem_common::model::oplog::FilesystemSnapshotName;
        let name = FilesystemSnapshotName::periodic();
        let other = FilesystemSnapshotName::periodic();

        let cases = [
            confirmation_before_append(true, &with_candidate(Some(&name), false), &name),
            confirmation_before_append(false, &with_candidate(Some(&name), true), &name),
            confirmation_before_append(false, &with_candidate(Some(&other), false), &name),
            confirmation_before_append(false, &with_candidate(None, false), &name),
            confirmation_before_append(false, &with_candidate(Some(&name), false), &name),
        ];

        // Only the last case goes on to the admission; the others reply at once.
        assert_eq!(
            cases,
            [
                BeforeAppend::Reply(ConfirmOutcome::Deferred),
                BeforeAppend::Reply(ConfirmOutcome::Confirmed),
                BeforeAppend::Reply(ConfirmOutcome::Superseded),
                BeforeAppend::Reply(ConfirmOutcome::Superseded),
                BeforeAppend::NeedsAdmission,
            ]
        );
    }

    #[test]
    fn a_confirmation_job_asks_the_admission_once_and_only_when_its_decision_needs_it() {
        use super::{BeforeAppend, ConfirmOutcome, reply_before_append};
        let asked = std::cell::Cell::new(0);
        let admission = |admitted| {
            let asked = &asked;
            move || {
                asked.set(asked.get() + 1);
                admitted
            }
        };

        let replied = reply_before_append(
            BeforeAppend::Reply(ConfirmOutcome::Superseded),
            admission(true),
        );
        let asked_after_reply = asked.get();
        let appends = reply_before_append(BeforeAppend::NeedsAdmission, admission(true));
        let refused = reply_before_append(BeforeAppend::NeedsAdmission, admission(false));

        assert_eq!(
            (replied, asked_after_reply, appends, refused, asked.get()),
            (
                Some(ConfirmOutcome::Superseded),
                0,
                None,
                Some(ConfirmOutcome::Deferred),
                2
            )
        );
    }

    #[test]
    fn after_its_append_a_confirmation_job_answers_superseded_never() {
        use super::{ConfirmOutcome, confirmation_after_append};
        use golem_common::model::oplog::FilesystemSnapshotName;
        let name = FilesystemSnapshotName::periodic();
        let other = FilesystemSnapshotName::periodic();

        let cases = [
            confirmation_after_append(false, &with_candidate(Some(&name), true), &name),
            confirmation_after_append(true, &with_candidate(Some(&name), true), &name),
            confirmation_after_append(false, &with_candidate(Some(&name), false), &name),
            confirmation_after_append(false, &with_candidate(Some(&other), true), &name),
        ];

        assert_eq!(
            cases,
            [
                ConfirmOutcome::Confirmed,
                ConfirmOutcome::Deferred,
                ConfirmOutcome::Deferred,
                ConfirmOutcome::Deferred,
            ]
        );
    }

    #[test]
    #[timeout("10s")]
    async fn a_confirmation_to_a_stopped_status_task_is_deferred_and_does_not_panic() {
        use super::{ConfirmOutcome, WorkerLifecycle};
        use golem_common::model::oplog::FilesystemSnapshotName;
        let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 2));
        let (status_jobs, status_rx) = mpsc::unbounded_channel();
        let (lifecycle_jobs, _lifecycle_rx) = mpsc::unbounded_channel();
        let stop = WorkerStateActorStop::new(
            || {},
            tokio::spawn(async {}),
            status_jobs.clone(),
            tokio::spawn(async {}),
            async {},
        );
        let actor = WorkerStateActor::<Context> {
            commit: Arc::new(OwnerCommitController {
                status_jobs,
                owned_agent_id: owned_agent_id.clone(),
            }),
            lifecycle_jobs,
            stop,
            owned_agent_id,
        };
        drop(status_rx);
        let guard = Arc::new(tokio::sync::Mutex::new(WorkerLifecycle::unresolved()))
            .lock_owned()
            .await;

        let reply = actor
            .append_confirmation(FilesystemSnapshotName::periodic(), guard, Box::new(|_| {}))
            .await;

        assert_eq!(reply, ConfirmOutcome::Deferred);
    }

    #[test]
    #[timeout("10s")]
    async fn a_confirmation_gives_the_reply_of_the_status_task() {
        use super::{ConfirmOutcome, WorkerLifecycle};
        use golem_common::model::oplog::FilesystemSnapshotName;
        let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 3));
        let (status_jobs, mut status_rx) = mpsc::unbounded_channel();
        let (lifecycle_jobs, _lifecycle_rx) = mpsc::unbounded_channel();
        let stop = WorkerStateActorStop::new(
            || {},
            tokio::spawn(std::future::pending()),
            status_jobs.clone(),
            tokio::spawn(async {}),
            async {},
        );
        let actor = WorkerStateActor::<Context> {
            commit: Arc::new(OwnerCommitController {
                status_jobs,
                owned_agent_id: owned_agent_id.clone(),
            }),
            lifecycle_jobs,
            stop,
            owned_agent_id,
        };
        let status_task = tokio::spawn(async move {
            if let Some(StatusJob::ConfirmFilesystemSnapshot { done, .. }) = status_rx.recv().await
            {
                let _ = done.send(ConfirmOutcome::Superseded);
            }
        });
        let guard = Arc::new(tokio::sync::Mutex::new(WorkerLifecycle::unresolved()))
            .lock_owned()
            .await;

        let reply = actor
            .append_confirmation(FilesystemSnapshotName::periodic(), guard, Box::new(|_| {}))
            .await;
        status_task.await.unwrap();

        assert_eq!(reply, ConfirmOutcome::Superseded);
    }

    #[test]
    #[timeout("10s")]
    async fn a_stop_reports_a_failed_actor_once_after_its_handle_was_dropped() {
        fn actor(fails: bool) -> Arc<WorkerStateActorStop> {
            let (status_jobs, _status_rx) = mpsc::unbounded_channel();
            WorkerStateActorStop::new(
                || {},
                tokio::spawn(async {}),
                status_jobs,
                tokio::spawn(async move { assert!(!fails, "injected status actor failure") }),
                async {},
            )
        }
        // Waits only on the handle: polling the completion would hide an unpolled one.
        async fn drop_and_wait_for_exit(stop: Arc<WorkerStateActorStop>) {
            let handle = Arc::downgrade(&stop);
            drop(stop);
            // The completion driver drops its handle just after it publishes the result.
            while handle.strong_count() != 0 {
                tokio::task::yield_now().await;
            }
        }
        let tasks = crate::worker::tasks::WorkerTasks::default();
        let failed = actor(true);
        let clean = actor(false);
        tasks.register_actor(&failed);
        tasks.register_actor(&clean);
        drop_and_wait_for_exit(failed).await;
        drop_and_wait_for_exit(clean).await;

        let next = actor(false);
        tasks.register_actor(&next);
        assert_eq!(
            tasks.registered_actor_count(),
            2,
            "the next registration prunes the clean actor and keeps the failed one"
        );
        drop(next);

        let failure = tasks
            .stop_and_wait()
            .await
            .expect_err("the actor failed after its worker dropped the handle");
        assert!(
            failure.contains("injected status actor failure"),
            "{failure}"
        );
        assert_eq!(
            tasks.stop_and_wait().await,
            Ok(()),
            "a retried stop does not report the same failure again"
        );
    }

    #[test]
    fn invocation_admission_ignores_unrelated_oplog_and_pending_changes() {
        let key = InvocationId(Uuid::new_v4());
        let mut status = AgentStatusRecord {
            oplog_idx: OplogIndex::from_u64(100),
            pending_invocations: vec![pending_invocation(InvocationId(Uuid::new_v4()))],
            ..AgentStatusRecord::default()
        };
        let result_generation = status.invocation_results.change_generation();
        let revert_generation = status.invocation_results.revert_generation();

        assert!(can_append_invocation(
            &status,
            &key,
            result_generation,
            revert_generation
        ));

        status.oplog_idx = OplogIndex::from_u64(1_000);
        status
            .pending_invocations
            .push(pending_invocation(InvocationId(Uuid::new_v4())));
        assert!(can_append_invocation(
            &status,
            &key,
            result_generation,
            revert_generation
        ));
    }

    fn result_at(terminal: OplogIndex) -> golem_common::model::InvocationResultPosition {
        golem_common::model::InvocationResultPosition {
            stderr: Default::default(),
            terminal,
            request: None,
            end: golem_common::model::InvocationEnd::Completed,
            operation: None,
            accepted_at: None,
            changed_at: golem_common::model::Timestamp::from(0),
            creation_record: None,
        }
    }

    #[test]
    fn invocation_admission_rejects_same_key_or_result_branch_changes() {
        let key = InvocationId(Uuid::new_v4());
        let mut status = AgentStatusRecord::default();
        let result_generation = status.invocation_results.change_generation();
        let revert_generation = status.invocation_results.revert_generation();

        status.pending_invocations = vec![pending_invocation(key)];
        assert!(!can_append_invocation(
            &status,
            &key,
            result_generation,
            revert_generation
        ));

        status.pending_invocations.clear();
        status.running.start(
            key,
            golem_common::model::InvocationRequestRef {
                index: OplogIndex::INITIAL,
                accepted_at: golem_common::model::Timestamp::from(0),
                operation: None,
                creation_record: None,
            },
            golem_common::model::Timestamp::from(0),
        );
        assert!(!can_append_invocation(
            &status,
            &key,
            result_generation,
            revert_generation
        ));

        status.running = golem_common::model::RunningInvocations::default();
        status
            .invocation_results
            .insert(InvocationId(Uuid::new_v4()), result_at(OplogIndex::INITIAL));
        assert!(!can_append_invocation(
            &status,
            &key,
            result_generation,
            revert_generation
        ));

        status
            .invocation_results
            .insert(key, result_at(OplogIndex::from_u64(2)));
        let key_result_generation = status.invocation_results.change_generation();
        assert!(!can_append_invocation(
            &status,
            &key,
            key_result_generation,
            revert_generation
        ));

        status.invocation_results.set_revert_generation(1);
        assert!(!can_append_invocation(
            &status,
            &key,
            key_result_generation,
            revert_generation
        ));
    }

    #[test]
    async fn authority_publication_survives_producer_cancellation_before_actor_reply() {
        let generation = Arc::new(AtomicU64::new(0));
        let committed = Arc::new(AtomicU64::new(0));
        let before_reply = Arc::new(Notify::new());
        let release_reply = Arc::new(Notify::new());
        let (done, done_rx) = oneshot::channel();

        let actor = tokio::spawn({
            let generation = generation.clone();
            let committed = committed.clone();
            let before_reply = before_reply.clone();
            let release_reply = release_reply.clone();
            async move {
                complete_status_job(
                    async move {
                        committed.store(1, Ordering::Release);
                        generation.store(1, Ordering::Release);
                        before_reply.notify_one();
                        release_reply.notified().await;
                    },
                    done,
                )
                .await;
            }
        });
        let producer = tokio::spawn(done_rx);

        before_reply.notified().await;
        producer.abort();
        release_reply.notify_one();
        actor
            .await
            .expect("status actor must finish the transaction");

        assert_eq!(committed.load(Ordering::Acquire), 1);
        assert_eq!(generation.load(Ordering::Acquire), 1);
    }
}

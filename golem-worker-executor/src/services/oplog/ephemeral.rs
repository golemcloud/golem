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

use crate::durable_host::durable_stream::SessionError;
use crate::metrics::oplog::record_oplog_call;
use crate::services::oplog::multilayer::{
    ArchiveSource, BackgroundTransferMessage, InstrumentedOplogArchive, MultiLayerOplogService,
    OplogArchive, TransferFiber, WrappedOplogArchive, layers_fence, transfer_between_lower_layers,
};
use crate::services::oplog::reader::{
    OplogRead, OplogReadError, OplogReadSource, UnreadableOplog, checked_range_end,
};
use crate::services::oplog::{
    CommitLevel, DurableStreamBatchBuilder, IndexedReservedStartBuilder, Oplog, OplogAddReceipt,
    OplogCloseCompletion, OplogError, OplogFence, OplogService, OrderedOplogStart, PendingUpload,
    RawOplogPayloadDownloadError, ReservedRawStartBuilder, downcast_oplog, refuse_if_fenced,
};
use async_trait::async_trait;
use futures::FutureExt;
use golem_common::model::agent::AgentMode;
use golem_common::model::oplog::{OplogEntry, OplogIndex, PayloadId, RawOplogPayload};
use golem_common::model::{
    AgentFingerprint, AgentId, DurableStreamSessionStatus, OwnedAgentId, ShardEpoch,
};
use nonempty_collections::NEVec;
use std::cmp::{max, min};
use std::collections::{BTreeMap, VecDeque};
use std::fmt::{Debug, Formatter};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::mpsc::{Receiver, Sender, UnboundedReceiver, UnboundedSender};

#[cfg(test)]
pub(super) mod tests;

const MAX_QUEUED_WRITE_BATCHES: usize = 2;
const MAX_RETAINED_RECEIPT_BATCHES: usize = 32;

use golem_service_support::related_span;
use golem_service_support::tracing::TraceOrigin;
use tracing::{Instrument, Level, debug, error, info, warn};

/// Oplog implementation for ephemeral agents, writing directly to archive layers.
///
/// Structured as an actor for the same reason as `PrimaryOplog` (see its doc comment): this
/// oplog is called both from futures polled by wasmtime's store event loop and from host code
/// running on store-keeping wasm fibers, and while such a fiber is suspended the event loop
/// cannot poll store-polled futures (wasmtime#11869/#11870). A shared async mutex held across
/// archive IO — or even fairly handed to a queued store-polled future — deadlocks the store, so
/// instead the state is exclusively owned by an independent actor task and callers only await
/// oneshot replies.
pub struct EphemeralOplog {
    owned_agent_id: OwnedAgentId,
    agent_mode: AgentMode,
    fingerprint: AgentFingerprint,
    primary_service: Arc<dyn OplogService>,
    jobs: UnboundedSender<EphemeralJob>,
    closed: OplogCloseCompletion,
    settled: OplogCloseCompletion,
    tasks: super::WorkerTasks,
    retired: AtomicBool,
    executor_shutdown: Arc<AtomicBool>,
    lower: NEVec<Arc<dyn OplogArchive + Send + Sync>>,
    transfer: UnboundedSender<BackgroundTransferMessage>,
    transfer_fiber: TransferFiber,
    multi_layer_oplog_service: MultiLayerOplogService,
    close_fn: Mutex<Option<Box<dyn FnOnce() + Send + Sync>>>,
    /// The refusal the writer task met, shared with the writer and the actor: the actor refuses
    /// new writes on it, and [`Oplog::fence`] reports it without a round trip.
    fence: Arc<OnceLock<OplogFence>>,
}

/// A request processed by the [`EphemeralOplog`] actor task, which exclusively owns the
/// [`EphemeralOplogState`].
enum EphemeralJob {
    Close,
    Shutdown {
        done: tokio::sync::oneshot::Sender<()>,
    },
    Add {
        entry: OplogEntry,
        assigned: super::OplogAssignment,
        done: tokio::sync::oneshot::Sender<Result<OplogIndex, OplogError>>,
    },
    AddDurableStreamBatch {
        make_batch: DurableStreamBatchBuilder,
        done: tokio::sync::oneshot::Sender<Result<Vec<(OplogIndex, OplogEntry)>, OplogError>>,
    },
    AddAtomicBatch {
        entries: Vec<OplogEntry>,
        done: tokio::sync::oneshot::Sender<Result<Vec<(OplogIndex, OplogEntry)>, OplogError>>,
    },
    AddPair {
        start: OplogEntry,
        make_second: Box<dyn FnOnce(OplogIndex) -> OplogEntry + Send>,
        done: tokio::sync::oneshot::Sender<Result<(OplogIndex, OplogIndex), OplogError>>,
    },
    AddIndexedStart {
        build_request: IndexedReservedStartBuilder,
        done: tokio::sync::oneshot::Sender<Result<OrderedOplogStart, OplogError>>,
    },
    Commit {
        wait_for_storage: bool,
        done: tokio::sync::oneshot::Sender<Result<BTreeMap<OplogIndex, OplogEntry>, OplogError>>,
    },
    SettleWrites {
        done: tokio::sync::oneshot::Sender<()>,
    },
    Drain {
        done: tokio::sync::oneshot::Sender<()>,
    },
    CurrentIndex {
        done: tokio::sync::oneshot::Sender<OplogIndex>,
    },
    TrackCalls {
        request: super::CallTracking,
        done: tokio::sync::oneshot::Sender<(OplogIndex, bool)>,
    },
    StreamTail {
        done: tokio::sync::oneshot::Sender<super::StreamTail>,
    },
    RawDurableStreamSessionStatus {
        session_key: golem_common::model::durable_stream::StreamSessionKey,
        done: tokio::sync::oneshot::Sender<RawSessionLookup>,
    },
    CompleteRawDurableStreamSessionStatus {
        session_key: golem_common::model::durable_stream::StreamSessionKey,
        expected_watermark: OplogIndex,
        expected_committed: OplogIndex,
        status: Box<Result<Option<DurableStreamSessionStatus>, SessionError>>,
        done: tokio::sync::oneshot::Sender<Option<super::RawDurableStreamSessionStatus>>,
    },
    LastAddedNonHintEntry {
        done: tokio::sync::oneshot::Sender<Option<OplogIndex>>,
    },
    /// Snapshots the state needed for reads; the caller reads the archive layers itself, off the
    /// actor, so large reads do not head-of-line block writes.
    ReadSnapshot {
        done: tokio::sync::oneshot::Sender<EphemeralReadSnapshot>,
    },
}

struct RawSessionLookup {
    watermark: OplogIndex,
    committed: OplogIndex,
    buffer: VecDeque<OplogEntry>,
    cached: Option<Result<Option<DurableStreamSessionStatus>, SessionError>>,
}

/// Snapshot of the uncommitted buffer and commit watermark, used to serve reads outside the
/// actor.
struct EphemeralReadSnapshot {
    tail: Vec<OplogEntry>,
    last_committed_idx: OplogIndex,
}

enum WriteCommand {
    Append {
        entries: Vec<(OplogIndex, OplogEntry)>,
        barrier: Option<tokio::sync::oneshot::Sender<()>>,
    },
}

struct EphemeralOplogState {
    buffer: VecDeque<OplogEntry>,
    last_oplog_idx: OplogIndex,
    last_committed_idx: OplogIndex,
    max_operations_before_commit: u64,
    writer: Sender<WriteCommand>,
    handed_off: VecDeque<(OplogIndex, OplogEntry)>,
    retained_receipts: VecDeque<BTreeMap<OplogIndex, OplogEntry>>,
    writer_watermark: Arc<AtomicU64>,
    last_added_non_hint_entry: Option<OplogIndex>,
    tracked_calls: super::TrackedCalls,
    durable_stream_sessions: super::raw_session::RawSessionCache,
    fence: Arc<OnceLock<OplogFence>>,
    /// The archive write the writer task could not store, latched like the fence.
    failure: Arc<OnceLock<OplogError>>,
    lower: NEVec<Arc<dyn OplogArchive + Send + Sync>>,
}

impl EphemeralOplogState {
    /// Refuses a new write once the writer, or a transfer between the archive layers, has met a
    /// newer owner's epoch, or once the writer could not store a batch: nothing this handle
    /// writes can land any more, so the agent stops.
    fn refuse_if_fenced(&self) -> Result<(), OplogError> {
        refuse_if_fenced(fenced(&self.fence, &self.lower).as_ref())?;
        match self.failure.get() {
            Some(failure) => Err(failure.clone()),
            None => Ok(()),
        }
    }

    /// Pushes an entry into the in-memory buffer and advances the oplog index,
    /// without checking the commit threshold. Callers must run [`maybe_commit`]
    /// afterwards. Used by `add_pair` to buffer a `Start`/`End` pair before a
    /// single commit-threshold check, so the pair is never split by a commit.
    fn push(&mut self, entry: OplogEntry) -> OplogIndex {
        let is_hint = entry.is_hint();
        self.durable_stream_sessions
            .apply_entry(self.last_oplog_idx.next(), &entry);
        self.tracked_calls
            .append(self.last_oplog_idx.next(), &entry);
        self.buffer.push_back(entry);
        self.last_oplog_idx = self.last_oplog_idx.next();
        if !is_hint {
            self.last_added_non_hint_entry = Some(self.last_oplog_idx);
        }
        self.last_oplog_idx
    }

    async fn maybe_commit(&mut self) -> Result<(), OplogError> {
        if self.buffer.len() > self.max_operations_before_commit as usize {
            self.flush(false).await
        } else {
            Ok(())
        }
    }

    async fn add(
        &mut self,
        entry: OplogEntry,
        assigned: super::OplogAssignment,
    ) -> Result<OplogIndex, OplogError> {
        self.refuse_if_fenced()?;
        let idx = self.push(entry);
        if let Some(assigned) = assigned {
            let _ = assigned.send(idx);
        }
        self.maybe_commit().await?;
        Ok(idx)
    }

    /// Hands the buffer to the writer task and, with `wait_for_storage`, waits until it is
    /// stored. Fails with the fence when the writer has met one, before or while writing this
    /// batch: the entries are then not committed, and stay readable from this handle only.
    async fn flush(&mut self, wait_for_storage: bool) -> Result<(), OplogError> {
        self.refuse_if_fenced()?;
        let entries = std::mem::take(&mut self.buffer);
        let mut receipt = BTreeMap::new();
        let mut pairs = Vec::new();
        let mut next_idx = self
            .handed_off
            .back()
            .map(|(idx, _)| idx.next())
            .unwrap_or_else(|| self.last_committed_idx.next());
        for entry in entries {
            let oplog_idx = next_idx;
            next_idx = next_idx.next();
            receipt.insert(oplog_idx, entry.clone());
            pairs.push((oplog_idx, entry));
        }
        self.handed_off.extend(pairs.iter().cloned());
        if !receipt.is_empty() {
            self.retained_receipts.push_back(receipt);
            // A single generated batch can be oversized. Limiting batch count still bounds the
            // normal threshold path; keeping the oldest batch makes overflow visible as a gap in
            // the eventual receipt rather than incorrectly claiming a contiguous status range.
            if self.retained_receipts.len() > MAX_RETAINED_RECEIPT_BATCHES {
                self.retained_receipts.remove(1);
            }
        }
        let (barrier, barrier_rx) = if wait_for_storage {
            let (tx, rx) = tokio::sync::oneshot::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        if !pairs.is_empty() {
            self.writer
                .send(WriteCommand::Append {
                    entries: pairs,
                    barrier,
                })
                .await
                .expect("ephemeral oplog writer terminated unexpectedly");
        } else if wait_for_storage {
            self.writer
                .send(WriteCommand::Append {
                    entries: Vec::new(),
                    barrier,
                })
                .await
                .expect("ephemeral oplog writer terminated unexpectedly");
        }
        if let Some(rx) = barrier_rx {
            rx.await
                .expect("ephemeral oplog writer failed before the storage barrier");
            self.refuse_if_fenced()?;
            if let Some((idx, _)) = self.handed_off.back() {
                self.last_committed_idx = *idx;
            }
            self.handed_off.clear();
        }
        Ok(())
    }

    async fn wait_for_admitted_writes(&mut self) {
        let (barrier, barrier_rx) = tokio::sync::oneshot::channel();
        self.writer
            .send(WriteCommand::Append {
                entries: Vec::new(),
                barrier: Some(barrier),
            })
            .await
            .expect("ephemeral oplog writer terminated unexpectedly");
        barrier_rx
            .await
            .expect("ephemeral oplog writer failed before the storage barrier");
        self.reap_completed();
    }

    fn take_receipts(&mut self) -> BTreeMap<OplogIndex, OplogEntry> {
        std::mem::take(&mut self.retained_receipts)
            .into_iter()
            .flatten()
            .collect()
    }

    fn reap_completed(&mut self) {
        let end = OplogIndex::from_u64(self.writer_watermark.load(Ordering::Acquire));
        while self.handed_off.front().is_some_and(|(idx, _)| *idx <= end) {
            let (idx, _) = self.handed_off.pop_front().unwrap();
            self.last_committed_idx = idx;
        }
    }
}

impl EphemeralOplog {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn new(
        owned_agent_id: OwnedAgentId,
        agent_mode: AgentMode,
        fingerprint: AgentFingerprint,
        last_oplog_idx: OplogIndex,
        max_operations_before_commit: u64,
        primary_service: Arc<dyn OplogService>,
        lower: NEVec<Arc<dyn OplogArchive + Send + Sync>>,
        transfer: UnboundedSender<BackgroundTransferMessage>,
        transfer_fiber: TransferFiber,
        multi_layer_oplog_service: MultiLayerOplogService,
        close: Box<dyn FnOnce() + Send + Sync>,
    ) -> Self {
        let target = lower.first().clone();
        // A layer that refused its opening record, or this oplog's first entry, has latched
        // already: the handle is born finished, as a stale create of a primary oplog is.
        let fence = Arc::new(match layers_fence(&lower) {
            Some(fence) => OnceLock::from(fence),
            None => OnceLock::new(),
        });
        let (jobs, mut job_rx) = tokio::sync::mpsc::unbounded_channel::<EphemeralJob>();
        let (writer, writer_rx) = tokio::sync::mpsc::channel(MAX_QUEUED_WRITE_BATCHES);
        let writer_watermark = Arc::new(AtomicU64::new(last_oplog_idx.as_u64()));
        let failure = Arc::new(OnceLock::new());
        let writer_task = tokio::spawn(Self::write_batches(
            owned_agent_id.agent_id(),
            target,
            writer_rx,
            writer_watermark.clone(),
            fence.clone(),
            failure.clone(),
        ));
        let mut state = EphemeralOplogState {
            buffer: VecDeque::new(),
            last_oplog_idx,
            last_committed_idx: last_oplog_idx,
            max_operations_before_commit,
            writer,
            handed_off: VecDeque::new(),
            retained_receipts: VecDeque::new(),
            writer_watermark,
            last_added_non_hint_entry: None,
            tracked_calls: Default::default(),
            durable_stream_sessions: super::raw_session::RawSessionCache::default(),
            fence: fence.clone(),
            failure,
            lower: lower.clone(),
        };

        let actor_primary_service = primary_service.clone();
        let actor_owned_agent_id = owned_agent_id.clone();
        let executor_shutdown = Arc::new(AtomicBool::new(false));
        let actor = tokio::spawn(async move {
            let mut flush_on_close = true;
            while let Some(job) = job_rx.recv().await {
                state.reap_completed();
                match job {
                    EphemeralJob::Close => break,
                    EphemeralJob::Shutdown { done } => {
                        state.wait_for_admitted_writes().await;
                        flush_on_close = false;
                        let _ = done.send(());
                        break;
                    }
                    EphemeralJob::Add {
                        entry,
                        assigned,
                        done,
                    } => {
                        let result = state.add(entry, assigned).await;
                        let _ = done.send(result);
                    }
                    EphemeralJob::AddAtomicBatch { entries, done } => {
                        let result = async {
                            if entries.len() > super::MAX_ATOMIC_OPLOG_BATCH_SIZE {
                                return Err(OplogError::Payload(
                                    "atomic oplog batch is too large".into(),
                                ));
                            }
                            // Isolate the batch inside the writer job. A caller-side commit
                            // leaves room for guest writes to fill the next archive chunk.
                            state.flush(true).await?;
                            let result = entries
                                .into_iter()
                                .map(|entry| (state.push(entry.clone()), entry))
                                .collect();
                            state.flush(true).await?;
                            Ok(result)
                        }
                        .await;
                        let _ = done.send(result);
                    }
                    EphemeralJob::AddDurableStreamBatch { make_batch, done } => {
                        if let Err(error) = state.refuse_if_fenced() {
                            let _ = done.send(Err(error));
                            continue;
                        }
                        let records = make_batch(state.last_oplog_idx.next());
                        let result = records
                            .into_iter()
                            .map(|record| {
                                let entry = record.into_inline_entry();
                                let idx = state.push(entry.clone());
                                (idx, entry)
                            })
                            .collect();
                        let result = state.maybe_commit().await.map(|()| result);
                        let _ = done.send(result);
                    }
                    EphemeralJob::AddPair {
                        start,
                        make_second,
                        done,
                    } => {
                        if let Err(error) = state.refuse_if_fenced() {
                            let _ = done.send(Err(error));
                            continue;
                        }
                        let first_idx = state.push(start);
                        let second = make_second(first_idx);
                        let second_idx = state.push(second);
                        let result = state.maybe_commit().await.map(|()| (first_idx, second_idx));
                        let _ = done.send(result);
                    }
                    EphemeralJob::AddIndexedStart {
                        build_request,
                        done,
                    } => {
                        // Refused before the request payload is uploaded, so nothing is stored for
                        // a `Start` that can never be written.
                        if let Err(error) = state.refuse_if_fenced() {
                            let _ = done.send(Err(error));
                            continue;
                        }
                        let result = match build_request(state.last_oplog_idx.next()) {
                            Ok((serialized_request, build_start)) => actor_primary_service
                                .upload_raw_payload(
                                    &actor_owned_agent_id,
                                    agent_mode,
                                    serialized_request,
                                )
                                .await
                                .and_then(build_start)
                                .map(|entry| {
                                    let index = state.push(entry.clone());
                                    OrderedOplogStart {
                                        index,
                                        entry,
                                        pending_upload: PendingUpload::already_durable(),
                                    }
                                }),
                            Err(error) => Err(error),
                        };
                        let result = match result {
                            Ok(start) => state.maybe_commit().await.map(|()| start),
                            Err(error) => Err(OplogError::from(error)),
                        };
                        let _ = done.send(result);
                    }
                    EphemeralJob::Commit {
                        wait_for_storage,
                        done,
                    } => {
                        let result = state
                            .flush(wait_for_storage)
                            .await
                            .map(|()| state.take_receipts());
                        let _ = done.send(result);
                    }
                    EphemeralJob::SettleWrites { done } => {
                        let _ = state.flush(true).await;
                        // A fence can refuse flush before its barrier. Writes already handed
                        // to the writer must still finish before storage can prove absence.
                        state.wait_for_admitted_writes().await;
                        let _ = done.send(());
                    }
                    EphemeralJob::Drain { done } => {
                        // The job has no error to reply with: a fence stays latched, where
                        // `archive` and every later write read it.
                        let _ = state.flush(true).await;
                        let _ = done.send(());
                    }
                    EphemeralJob::CurrentIndex { done } => {
                        let _ = done.send(state.last_oplog_idx);
                    }
                    EphemeralJob::TrackCalls { request, done } => {
                        let _ = done.send(state.tracked_calls.apply(request, state.last_oplog_idx));
                    }
                    EphemeralJob::StreamTail { done } => {
                        let _ = done.send(super::StreamTail::capture(
                            state.last_committed_idx,
                            state
                                .handed_off
                                .iter()
                                .map(|(_, entry)| entry)
                                .chain(state.buffer.iter()),
                        ));
                    }
                    EphemeralJob::RawDurableStreamSessionStatus { session_key, done } => {
                        let cached = state
                            .durable_stream_sessions
                            .cached(&actor_owned_agent_id.agent_id, &session_key)
                            .transpose();
                        let _ = done.send(RawSessionLookup {
                            watermark: state.last_oplog_idx,
                            committed: state.last_committed_idx,
                            buffer: if cached.is_none() {
                                state
                                    .handed_off
                                    .iter()
                                    .map(|(_, entry)| entry.clone())
                                    .chain(state.buffer.iter().cloned())
                                    .collect()
                            } else {
                                VecDeque::new()
                            },
                            cached,
                        });
                    }
                    EphemeralJob::CompleteRawDurableStreamSessionStatus {
                        session_key,
                        expected_watermark,
                        expected_committed,
                        status,
                        done,
                    } => {
                        let result = if state.last_oplog_idx == expected_watermark
                            && state.last_committed_idx == expected_committed
                        {
                            if let Ok(value) = status.as_ref() {
                                state
                                    .durable_stream_sessions
                                    .insert(session_key, value.clone());
                            }
                            Some(super::RawDurableStreamSessionStatus {
                                watermark: expected_watermark,
                                status: *status,
                            })
                        } else {
                            None
                        };
                        let _ = done.send(result);
                    }
                    EphemeralJob::LastAddedNonHintEntry { done } => {
                        let _ = done.send(state.last_added_non_hint_entry);
                    }
                    EphemeralJob::ReadSnapshot { done } => {
                        let _ = done.send(EphemeralReadSnapshot {
                            tail: state
                                .handed_off
                                .iter()
                                .map(|(_, entry)| entry.clone())
                                .chain(state.buffer.iter().cloned())
                                .collect(),
                            last_committed_idx: state.last_committed_idx,
                        });
                    }
                }
            }
            if flush_on_close {
                let _ = state.flush(true).await;
            }
        });

        let transfer_closed = MultiLayerOplogService::transfer_closed(&transfer_fiber);
        let transfer_to_close = transfer_fiber.clone();
        let service_to_close = multi_layer_oplog_service.clone();
        let (settle, settled) = tokio::sync::oneshot::channel();
        // Independently drive shutdown even when the last observer drops its completion future.
        // Joining the writer outside the actor also covers actor panics and abandoned replies.
        let cleanup = tokio::spawn(async move {
            let (actor, writer) = futures::join!(actor, writer_task);
            let settlement = actor
                .as_ref()
                .map(|_| ())
                .map_err(|error| error.to_string())
                .and(
                    writer
                        .as_ref()
                        .map(|_| ())
                        .map_err(|error| error.to_string()),
                );
            let _ = settle.send(settlement);
            service_to_close.abort_transfer_in_drop(&transfer_to_close);
            let transfer = transfer_closed.await;
            actor.map_err(|error| error.to_string())?;
            writer.map_err(|error| error.to_string())??;
            transfer
        });
        let closed = async move { cleanup.await.map_err(|error| error.to_string())? }
            .boxed()
            .shared();
        Self {
            owned_agent_id,
            agent_mode,
            fingerprint,
            primary_service,
            jobs,
            closed,
            settled: async move { settled.await.map_err(|error| error.to_string())? }
                .boxed()
                .shared(),
            tasks: super::WorkerTasks::default(),
            retired: AtomicBool::new(false),
            executor_shutdown,
            lower,
            transfer,
            transfer_fiber,
            multi_layer_oplog_service,
            close_fn: Mutex::new(Some(close)),
            fence,
        }
    }

    /// Writes each batch to the first archive layer. Once the layer refuses one, the fence is
    /// latched, and once it fails to store one after its retries, `failure` is latched; either
    /// way no later batch is written, so none lands out of order after one that did not land. The
    /// watermark stays at the last stored batch. Barriers are always released, and the waiter
    /// reads the latch.
    ///
    /// A batch committed with `CommitLevel::Deferred` was acknowledged before it was written, so
    /// a failure can leave acknowledged entries out of the archived history. An ephemeral agent is
    /// never resumed from that history, which exists to observe the agent, so the agent stops
    /// instead of the process.
    async fn write_batches(
        agent_id: AgentId,
        target: Arc<dyn OplogArchive + Send + Sync>,
        mut rx: Receiver<WriteCommand>,
        watermark: Arc<AtomicU64>,
        fence: Arc<OnceLock<OplogFence>>,
        failure: Arc<OnceLock<OplogError>>,
    ) -> Result<(), String> {
        while let Some(command) = rx.recv().await {
            match command {
                WriteCommand::Append { entries, barrier } => {
                    if let Some((end, _)) = entries.last()
                        && fence.get().is_none()
                        && failure.get().is_none()
                    {
                        match target.append(&entries).await {
                            Ok(_) => watermark.store(end.as_u64(), Ordering::Release),
                            Err(OplogError::Fenced(refusal)) => {
                                let _ = fence.set(refusal);
                            }
                            Err(error) => {
                                error!(
                                    agent_id = %agent_id,
                                    archive_layer = 0,
                                    error = %error,
                                    "Failed to write ephemeral oplog entries to the archive; the agent stops"
                                );
                                let _ = failure.set(OplogError::ArchiveWrite(
                                    crate::services::oplog::ArchiveWriteFailure {
                                        agent_id,
                                        level: 0,
                                        details: error.to_string(),
                                    },
                                ));
                            }
                        }
                    }
                    if let Some(barrier) = barrier {
                        let _ = barrier.send(());
                    }
                }
            }
        }
        // A latched failure is the result of the writer, which the close of the oplog reports.
        match failure.get() {
            Some(failure) => Err(failure.to_string()),
            None => Ok(()),
        }
    }

    /// Enqueues a job for the actor task and awaits its reply.
    ///
    /// A missing reply means the actor failed or this handle was used after retirement.
    /// Orderly shutdown drains jobs queued before Close.
    async fn run_job<R>(
        &self,
        make_job: impl FnOnce(tokio::sync::oneshot::Sender<R>) -> EphemeralJob,
    ) -> R {
        let (done, done_rx) = tokio::sync::oneshot::channel();
        if self.jobs.send(make_job(done)).is_err() {
            panic!(
                "Ephemeral oplog actor for {:?} terminated unexpectedly",
                self.owned_agent_id
            );
        }
        match done_rx.await {
            Ok(result) => result,
            Err(_) => panic!(
                "Ephemeral oplog actor for {:?} dropped a request without replying",
                self.owned_agent_id
            ),
        }
    }

    pub async fn try_archive(this: &Arc<dyn Oplog>) -> Result<Option<bool>, String> {
        let Some(this) = downcast_oplog::<EphemeralOplog>(this) else {
            return Ok(None);
        };
        this.archive(false, false).await.map(Some)
    }

    pub async fn try_archive_blocking(this: &Arc<dyn Oplog>) -> Result<Option<bool>, String> {
        let Some(this) = downcast_oplog::<EphemeralOplog>(this) else {
            return Ok(None);
        };
        this.archive(true, false).await.map(Some)
    }

    pub async fn try_archive_background(this: &Arc<dyn Oplog>) -> Result<Option<bool>, String> {
        let Some(this) = downcast_oplog::<EphemeralOplog>(this) else {
            return Ok(None);
        };
        this.archive(false, true).await.map(Some)
    }

    async fn archive(self: &Arc<Self>, blocking: bool, drain: bool) -> Result<bool, String> {
        self.run_job(|done| EphemeralJob::Drain { done }).await;

        // A newer owner holds the oplog: its own archiving decides what moves, and nothing here
        // could be written anyway.
        if self.fence().is_some() {
            return Ok(false);
        }

        // With only one lower layer there is nowhere to transfer to.
        if self.lower.len().get() <= 1 {
            return Ok(false);
        }

        let (done_tx, done_rx) = if blocking {
            let (done_tx, done_rx) = tokio::sync::oneshot::channel();
            (Some(done_tx), Some(done_rx))
        } else {
            (None, None)
        };

        // Find the first non-empty lower layer that has a target below it.
        let last_movable = self.lower.len().get() - 1;
        let mut first_non_empty = None;
        for i in 0..last_movable {
            if self.lower[i]
                .length()
                .await
                .map_err(|error| error.to_string())?
                > 0
            {
                first_non_empty = Some(i);
                break;
            }
        }

        let result = if let Some(source) = first_non_empty {
            let last_idx = self.lower[source]
                .current_oplog_index()
                .await
                .map_err(|error| error.to_string())?;
            if !self
                .multi_layer_oplog_service
                .begin_archive_attempt(&self.owned_agent_id, ArchiveSource::Lower(source))
            {
                return if blocking {
                    Err("Oplog archive retry is backed off after a previous failure".to_string())
                } else {
                    Ok(true)
                };
            }
            info!(
                "Transferring oplog entries up to index {last_idx} of ephemeral oplog layer {source} to the next layer"
            );
            let keep_alive: Arc<dyn Oplog> = self.clone();
            self.transfer
                .send(BackgroundTransferMessage::TransferFromLower {
                    source,
                    last_transferred_idx: last_idx,
                    keep_alive: Some(keep_alive),
                    done: done_tx,
                    drain,
                    transfer_origin: TraceOrigin::capture_current(),
                })
                .expect("Failed to enqueue transfer of ephemeral oplog entries");
            !blocking || source + 1 < last_movable
        } else {
            // Fully archived, and no transfer was enqueued to wait for
            return Ok(false);
        };

        if let Some(done_rx) = done_rx {
            let transferred = done_rx.await.map_err(|_| {
                "Ephemeral oplog archive transfer stopped before reporting completion".to_string()
            })?;
            match transferred {
                Ok(()) => {}
                Err(OplogError::Fenced(_)) => return Ok(false),
                Err(error) => return Err(error.to_string()),
            }
        }

        Ok(result)
    }

    /// Spawns the background transfer fiber that processes `TransferFromLower`
    /// messages for ephemeral oplogs.
    pub fn spawn_background_transfer(
        owned_agent_id: OwnedAgentId,
        lower: NEVec<Arc<dyn OplogArchive + Send + Sync>>,
        multi_layer_oplog_service: MultiLayerOplogService,
        rx: UnboundedReceiver<BackgroundTransferMessage>,
        start: tokio::sync::oneshot::Receiver<()>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            if start.await.is_ok() {
                Self::background_transfer(owned_agent_id, lower, multi_layer_oplog_service, rx)
                    .await;
            }
        })
    }

    async fn background_transfer(
        owned_agent_id: OwnedAgentId,
        lower: NEVec<Arc<dyn OplogArchive + Send + Sync>>,
        multi_layer_oplog_service: MultiLayerOplogService,
        mut rx: UnboundedReceiver<BackgroundTransferMessage>,
    ) {
        while let Some(msg) = rx.recv().await {
            match msg {
                BackgroundTransferMessage::TransferFromLower {
                    source,
                    last_transferred_idx,
                    mut keep_alive,
                    done,
                    drain,
                    transfer_origin,
                } => {
                    async {
                        if source + 1 >= lower.len().get() {
                            warn!(
                                "Invalid TransferFromLower source layer {source} — no target layer exists"
                            );
                            let _ = keep_alive.take();
                            if let Some(done) = done {
                                let _ = done.send(Ok(()));
                            }
                            return;
                        }

                        multi_layer_oplog_service
                            .wait_until_archive_ready(
                                &owned_agent_id,
                                ArchiveSource::Lower(source),
                            )
                            .await;
                        info!(
                            "Transferring oplog entries up to index {last_transferred_idx} of ephemeral oplog layer {source} to the next layer"
                        );
                        debug!("Reading entries from ephemeral oplog layer {source}");

                        let result = transfer_between_lower_layers(
                            source,
                            last_transferred_idx,
                            lower.clone(),
                        )
                        .await;

                        match &result {
                            Ok(()) => {
                                multi_layer_oplog_service
                                    .record_archive_success(
                                        &owned_agent_id,
                                        ArchiveSource::Lower(source),
                                    );
                                if drain && let Some(oplog) = keep_alive.as_ref() {
                                    let _ = EphemeralOplog::try_archive_background(oplog).await;
                                }
                            }
                            // A newer owner holds the oplog: nothing here is retried.
                            Err(OplogError::Fenced(_)) => {
                                info!("Ephemeral oplog transfer stopped: the shard has a new owner")
                            }
                            Err(error) => {
                                multi_layer_oplog_service
                                    .record_archive_failure(
                                        &owned_agent_id,
                                        ArchiveSource::Lower(source),
                                    );
                                crate::metrics::oplog::record_archive_maintenance_failure(
                                    "ephemeral_transfer",
                                );
                                warn!(error = %error, "Failed to archive ephemeral oplog; the source entries remain available for retry");
                            }
                        }
                        let _ = keep_alive.take();
                        if let Some(done) = done {
                            let _ = done.send(result);
                        }
                    }
                    .instrument(related_span!(
                        transfer_origin,
                        Level::INFO,
                        "ephemeral_oplog_background_transfer",
                        agent_id = %owned_agent_id.agent_id,
                        from = %format!("layer-{source}"),
                        last_transferred_idx = %last_transferred_idx,
                    ))
                    .await;
                }
                BackgroundTransferMessage::TransferFromPrimary {
                    mut keep_alive,
                    done,
                    transfer_origin,
                    ..
                } => {
                    async {
                        // Ephemeral oplogs do not use primary storage — ignore.
                        warn!(
                            "Unexpected TransferFromPrimary message in ephemeral oplog for {}",
                            owned_agent_id
                        );
                        let _ = keep_alive.take();
                        if let Some(done) = done {
                            let _ = done.send(Ok(()));
                        }
                    }
                    .instrument(related_span!(
                        transfer_origin,
                        Level::INFO,
                        "ephemeral_oplog_background_transfer",
                        agent_id = %owned_agent_id.agent_id,
                        from = "primary",
                    ))
                    .await;
                }
            }
        }
    }

    /// Builds the wrapped lower-layer stack for an ephemeral oplog. Layers except the
    /// last are wrapped with `WrappedOplogArchive` to trigger automatic overflow
    /// transfers.
    pub async fn build_lower_layers(
        lower_services: &NEVec<Arc<dyn super::multilayer::OplogArchiveService>>,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        entry_count_limit: u64,
        transfer_tx: &UnboundedSender<BackgroundTransferMessage>,
        multi_layer_oplog_service: &MultiLayerOplogService,
        fresh: bool,
        fingerprint: AgentFingerprint,
        shard_epoch: Option<ShardEpoch>,
    ) -> Result<NEVec<Arc<dyn OplogArchive + Send + Sync>>, UnreadableOplog> {
        let mut shard_epoch = shard_epoch;
        let mut lower: Vec<Arc<dyn OplogArchive + Send + Sync>> = Vec::new();
        for (i, layer) in lower_services.iter().enumerate() {
            let raw = if fresh {
                layer
                    .open_fresh(owned_agent_id, agent_mode, fingerprint, shard_epoch)
                    .await
            } else {
                layer
                    .open(owned_agent_id, agent_mode, fingerprint, shard_epoch)
                    .await
            }
            .map_err(|error| {
                UnreadableOplog::new(
                    &owned_agent_id.agent_id,
                    OplogReadError::of_archive(OplogReadSource::Archive(i), error),
                )
            })?;
            // A refused claim leaves the oplog finished: every write is refused on its fence, and
            // nothing ever writes the layers below, so they are opened without an epoch rather
            // than paying a refused write, a warning, or a stale claim on each.
            if raw.fence().is_some() {
                shard_epoch = None;
            }
            if i != (lower_services.len().get() - 1) {
                let instrumented = Arc::new(InstrumentedOplogArchive::new(raw));
                let wrapped = if fresh {
                    WrappedOplogArchive::new_fresh(
                        i,
                        instrumented,
                        transfer_tx.clone(),
                        owned_agent_id.clone(),
                        multi_layer_oplog_service.clone(),
                        entry_count_limit,
                    )
                } else {
                    WrappedOplogArchive::new(
                        i,
                        instrumented,
                        transfer_tx.clone(),
                        owned_agent_id.clone(),
                        multi_layer_oplog_service.clone(),
                        entry_count_limit,
                    )
                    .await
                };
                lower.push(Arc::new(wrapped));
            } else {
                lower.push(Arc::new(InstrumentedOplogArchive::new(raw)));
            }
        }
        Ok(NEVec::try_from_vec(lower).expect("At least one lower layer is required"))
    }
}

/// The refusal the writer latched, or one an archive layer latched in a transfer: a newer owner
/// recorded its epoch on every layer, so either one means the handle is finished.
fn fenced(
    latched: &OnceLock<OplogFence>,
    lower: &NEVec<Arc<dyn OplogArchive + Send + Sync>>,
) -> Option<OplogFence> {
    latched.get().cloned().or_else(|| layers_fence(lower))
}

impl Drop for EphemeralOplog {
    fn drop(&mut self) {
        self.multi_layer_oplog_service
            .unregister_transfer(&self.owned_agent_id.agent_id, &self.transfer_fiber);
        if let Some(close_fn) = self.close_fn.get_mut().unwrap().take() {
            close_fn();
        }
        if self.executor_shutdown.load(Ordering::Acquire) {
            let (done, _done_rx) = tokio::sync::oneshot::channel();
            let _ = self.jobs.send(EphemeralJob::Shutdown { done });
        } else {
            let _ = self.jobs.send(EphemeralJob::Close);
        }
    }
}

impl Debug for EphemeralOplog {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EphemeralOplog")
            .field("agent_id", &self.owned_agent_id)
            .finish()
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl Oplog for EphemeralOplog {
    fn executor_shutdown_handle(&self) -> super::OplogShutdownHandle {
        let executor_shutdown = self.executor_shutdown.clone();
        let service = self.multi_layer_oplog_service.clone();
        let agent_id = self.owned_agent_id.agent_id;
        let transfer_fiber = self.transfer_fiber.clone();
        let close_executor_shutdown = executor_shutdown.clone();
        let close_service = service.clone();
        let close_agent_id = agent_id;
        let close_transfer_fiber = transfer_fiber.clone();
        let jobs = self.jobs.clone();
        let closed = self.closed();
        super::OplogShutdownHandle::new(
            move || {
                executor_shutdown.store(true, Ordering::Release);
                service.unregister_transfer(&agent_id, &transfer_fiber);
                service.abort_transfer_in_drop(&transfer_fiber);
            },
            move || {
                let executor_shutdown = close_executor_shutdown.clone();
                let service = close_service.clone();
                let agent_id = close_agent_id;
                let transfer_fiber = close_transfer_fiber.clone();
                let jobs = jobs.clone();
                let closed = closed.clone();
                async move {
                    executor_shutdown.store(true, Ordering::Release);
                    service.unregister_transfer(&agent_id, &transfer_fiber);
                    service.abort_transfer_in_drop(&transfer_fiber);
                    let (done, _done_rx) = tokio::sync::oneshot::channel();
                    let _ = jobs.send(EphemeralJob::Shutdown { done });
                    closed.await
                }
                .boxed()
            },
        )
    }

    fn retire(&self) {
        if !self.retired.swap(true, Ordering::AcqRel) {
            let _ = self.jobs.send(EphemeralJob::Close);
        }
        self.multi_layer_oplog_service
            .unregister_transfer(&self.owned_agent_id.agent_id, &self.transfer_fiber);
    }

    fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire) || self.jobs.is_closed()
    }

    fn closed(&self) -> OplogCloseCompletion {
        self.closed.clone()
    }

    fn task_owner(&self) -> Option<&super::WorkerTasks> {
        Some(&self.tasks)
    }

    fn enqueue_add_with_assignment(
        &self,
        entry: OplogEntry,
        assigned: super::OplogAssignment,
    ) -> OplogAddReceipt {
        record_oplog_call("add");
        let (done, done_rx) = tokio::sync::oneshot::channel();
        if self
            .jobs
            .send(EphemeralJob::Add {
                entry,
                assigned,
                done,
            })
            .is_err()
        {
            panic!(
                "Ephemeral oplog actor for {:?} terminated unexpectedly",
                self.owned_agent_id
            );
        }
        let owned_agent_id = self.owned_agent_id.clone();
        Box::pin(async move {
            done_rx.await.unwrap_or_else(|_| {
                panic!(
                    "Ephemeral oplog actor for {owned_agent_id:?} dropped an add request without replying"
                )
            })
        })
    }

    async fn add_atomic_batch(
        &self,
        entries: Vec<OplogEntry>,
    ) -> Result<Vec<(OplogIndex, OplogEntry)>, OplogError> {
        self.run_job(|done| EphemeralJob::AddAtomicBatch { entries, done })
            .await
    }

    async fn add_durable_stream_batch(
        &self,
        make_batch: DurableStreamBatchBuilder,
    ) -> Result<Vec<(OplogIndex, OplogEntry)>, OplogError> {
        record_oplog_call("add_durable_stream_batch");
        self.run_job(|done| EphemeralJob::AddDurableStreamBatch { make_batch, done })
            .await
    }

    fn enqueue_add_pair(
        &self,
        start: OplogEntry,
        make_second: Box<dyn FnOnce(OplogIndex) -> OplogEntry + Send>,
    ) -> super::OplogAddPairReceipt {
        record_oplog_call("add_pair");
        let (done, done_rx) = tokio::sync::oneshot::channel();
        if self
            .jobs
            .send(EphemeralJob::AddPair {
                start,
                make_second,
                done,
            })
            .is_err()
        {
            panic!(
                "Ephemeral oplog actor for {:?} terminated unexpectedly",
                self.owned_agent_id
            );
        }
        let owned_agent_id = self.owned_agent_id.clone();
        Box::pin(async move {
            done_rx.await.unwrap_or_else(|_| {
                panic!(
                    "Ephemeral oplog actor for {owned_agent_id:?} dropped an add-pair request without replying"
                )
            })
        })
    }

    async fn add_start_with_reserved_raw_payload(
        &self,
        serialized_request: Vec<u8>,
        build_start: ReservedRawStartBuilder,
    ) -> Result<OrderedOplogStart, OplogError> {
        record_oplog_call("add_start_with_reserved_raw_payload");
        // Ephemeral oplogs are never replayed, so cross-call `Start` ordering need not be
        // deterministic and there is no deferred-upload/commit-barrier machinery here. Upload the
        // request payload eagerly (so it is already durable) and then append the `Start`; the
        // returned `PendingUpload` is therefore a no-op. A fenced oplog refuses before uploading, so
        // nothing is stored for a `Start` that can never be written.
        if let Some(fence) = self.fence() {
            return Err(OplogError::Fenced(fence));
        }
        let raw = self.upload_raw_payload(serialized_request).await?;
        let entry = build_start(raw)?;
        let index = self
            .run_job(|done| EphemeralJob::Add {
                entry: entry.clone(),
                assigned: None,
                done,
            })
            .await?;
        Ok(OrderedOplogStart {
            index,
            entry,
            pending_upload: PendingUpload::already_durable(),
        })
    }

    async fn add_start_with_indexed_reserved_raw_payload(
        &self,
        build_request: IndexedReservedStartBuilder,
    ) -> Result<OrderedOplogStart, OplogError> {
        record_oplog_call("add_start_with_indexed_reserved_raw_payload");
        self.run_job(|done| EphemeralJob::AddIndexedStart {
            build_request,
            done,
        })
        .await
    }

    async fn drop_prefix(&self, last_dropped_id: OplogIndex) -> u64 {
        record_oplog_call("drop_prefix");
        let mut dropped = 0;
        for (level, layer) in self.lower.iter().enumerate() {
            match layer.drop_prefix(last_dropped_id).await {
                Ok(count) => dropped += count,
                // The layer latched the refusal, where `fence` reports it.
                Err(OplogError::Fenced(_)) => break,
                // Maintenance: the entries stay where they are, and a later archive drops them.
                Err(error) => {
                    warn!(
                        agent_id = %self.owned_agent_id,
                        archive_layer = level,
                        error = %error,
                        "Failed to drop the prefix of an ephemeral oplog archive layer"
                    );
                    break;
                }
            }
        }
        dropped
    }

    async fn settle_pending_writes(&self) -> Result<(), String> {
        let (done, reply) = tokio::sync::oneshot::channel();
        if self.jobs.send(EphemeralJob::SettleWrites { done }).is_ok() && reply.await.is_ok() {
            Ok(())
        } else {
            // Normal actor/writer exits settle writes even if archive storage refused them.
            self.settled.clone().await
        }
    }

    async fn commit(
        &self,
        level: CommitLevel,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, OplogError> {
        record_oplog_call("commit");
        match level {
            CommitLevel::Always => {
                self.run_job(|done| EphemeralJob::Commit {
                    wait_for_storage: true,
                    done,
                })
                .await
            }
            CommitLevel::Deferred => {
                self.run_job(|done| EphemeralJob::Commit {
                    wait_for_storage: false,
                    done,
                })
                .await
            }
            // `DurableOnly` commits nothing for an ephemeral agent. `ReportOnly` commits nothing
            // and has nothing to report: an ephemeral oplog calls no auto-commit listener, and the
            // explicit commit at the end of each invocation reports its own entries.
            CommitLevel::DurableOnly | CommitLevel::ReportOnly => Ok(BTreeMap::new()),
        }
    }

    async fn current_oplog_index(&self) -> OplogIndex {
        record_oplog_call("current_oplog_index");
        self.run_job(|done| EphemeralJob::CurrentIndex { done })
            .await
    }

    async fn track_calls(&self, request: super::CallTracking) -> (OplogIndex, bool) {
        self.run_job(|done| EphemeralJob::TrackCalls { request, done })
            .await
    }

    async fn stream_tail(&self) -> super::StreamTail {
        self.run_job(|done| EphemeralJob::StreamTail { done }).await
    }

    async fn raw_durable_stream_session_status(
        &self,
        session_key: &golem_common::model::durable_stream::StreamSessionKey,
    ) -> super::RawDurableStreamSessionStatus {
        loop {
            let snapshot = self
                .run_job(|done| EphemeralJob::RawDurableStreamSessionStatus {
                    session_key: session_key.clone(),
                    done,
                })
                .await;
            if let Some(status) = snapshot.cached {
                return super::RawDurableStreamSessionStatus {
                    watermark: snapshot.watermark,
                    status,
                };
            }
            let index = self.primary_service.stream_session_index();
            let status = super::raw_session::RawSessionCache::reconstruct(
                index.as_ref(),
                &self.owned_agent_id,
                self.agent_mode,
                self.fingerprint,
                snapshot.committed,
                &snapshot.buffer,
                session_key,
            )
            .await;
            if let Some(result) = self
                .run_job(|done| EphemeralJob::CompleteRawDurableStreamSessionStatus {
                    session_key: session_key.clone(),
                    expected_watermark: snapshot.watermark,
                    expected_committed: snapshot.committed,
                    status: Box::new(status),
                    done,
                })
                .await
            {
                return result;
            }
        }
    }

    async fn last_added_non_hint_entry(&self) -> Option<OplogIndex> {
        record_oplog_call("last_added_non_hint_entry");
        self.run_job(|done| EphemeralJob::LastAddedNonHintEntry { done })
            .await
    }

    async fn wait_for_replicas(
        &self,
        _replicas: u8,
        _timeout: Duration,
    ) -> Result<bool, OplogError> {
        record_oplog_call("wait_for_replicas");
        // Not supported
        Ok(false)
    }

    async fn read_exact(
        &self,
        _permit: &crate::services::oplog::ReadPermit,
        oplog_index: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
        record_oplog_call("read_exact");
        let unreadable = |error| UnreadableOplog::new(&self.owned_agent_id.agent_id, error);
        let mut read = OplogRead::new(oplog_index, n).map_err(unreadable)?;
        if read.next_range().is_none() {
            return read.finish().map_err(unreadable);
        }

        // A consistent snapshot of the uncommitted buffer and commit watermark is enough: a
        // commit that runs after the snapshot only moves entries from the buffer to the archive
        // layers, and those entries are already present in the snapshot.
        let snapshot = self
            .run_job(|done| EphemeralJob::ReadSnapshot { done })
            .await;

        let req_start: u64 = oplog_index.into();
        let req_end = checked_range_end(oplog_index, n)
            .map_err(unreadable)?
            .unwrap()
            .as_u64();
        let snapshot_end = snapshot
            .last_committed_idx
            .as_u64()
            .checked_add(snapshot.tail.len() as u64)
            .ok_or_else(|| {
                unreadable(OplogReadError::corruption(
                    OplogReadSource::EphemeralBuffer,
                    "snapshot tail exceeds the oplog index range",
                ))
            })?;
        if req_end > snapshot_end {
            return Err(unreadable(OplogReadError::Gap {
                start: OplogIndex::from_u64(max(req_start, snapshot_end + 1)),
                end: OplogIndex::from_u64(req_end),
            }));
        }

        let mut buffered = BTreeMap::new();

        // First, fill from the in-memory buffer (uncommitted entries)
        if !snapshot.tail.is_empty() {
            let first_uncommitted: u64 = snapshot.last_committed_idx.next().into();
            let buffer_end: u64 = first_uncommitted + snapshot.tail.len() as u64 - 1;

            let overlap_start = max(req_start, first_uncommitted);
            let overlap_end = min(req_end, buffer_end);

            if overlap_start <= overlap_end {
                let offset = (overlap_start - first_uncommitted) as usize;
                let count = (overlap_end - overlap_start + 1) as usize;
                for i in 0..count {
                    let idx = OplogIndex::from_u64(overlap_start + i as u64);
                    let entry = snapshot.tail[offset + i].clone();
                    buffered.insert(idx, entry);
                }
            }
        }
        read.add_source(OplogReadSource::EphemeralBuffer, buffered)
            .map_err(unreadable)?;

        for (level, layer) in self.lower.iter().enumerate() {
            if let Some((start, count)) = read.next_range() {
                let entries = layer.read_source(start, count).await.map_err(unreadable)?;
                read.add_source(OplogReadSource::Archive(level), entries)
                    .map_err(unreadable)?;
            } else {
                break;
            }
        }

        read.finish().map_err(unreadable)
    }

    async fn length(&self) -> Result<u64, UnreadableOplog> {
        record_oplog_call("length");
        let mut total = 0;
        for (level, layer) in self.lower.iter().enumerate() {
            total += layer.length().await.map_err(|error| {
                UnreadableOplog::new(
                    &self.owned_agent_id.agent_id,
                    OplogReadError::of_archive(OplogReadSource::Archive(level), error),
                )
            })?;
        }
        Ok(total)
    }

    async fn upload_raw_payload(&self, data: Vec<u8>) -> Result<RawOplogPayload, String> {
        self.primary_service
            .upload_raw_payload(&self.owned_agent_id, self.agent_mode, data)
            .await
    }

    async fn download_raw_payload(
        &self,
        payload_id: PayloadId,
        md5_hash: Vec<u8>,
    ) -> Result<Vec<u8>, String> {
        self.primary_service
            .download_raw_payload(&self.owned_agent_id, self.agent_mode, payload_id, md5_hash)
            .await
    }

    async fn delete_raw_payload(
        &self,
        payload_id: PayloadId,
        md5_hash: Vec<u8>,
    ) -> Result<(), String> {
        self.primary_service
            .delete_raw_payload(&self.owned_agent_id, self.agent_mode, payload_id, md5_hash)
            .await
    }

    async fn download_raw_payload_classified(
        &self,
        payload_id: PayloadId,
        md5_hash: Vec<u8>,
    ) -> Result<Vec<u8>, RawOplogPayloadDownloadError> {
        self.primary_service
            .download_raw_payload_classified(
                &self.owned_agent_id,
                self.agent_mode,
                payload_id,
                md5_hash,
            )
            .await
    }

    fn fence(&self) -> Option<OplogFence> {
        fenced(&self.fence, &self.lower)
    }
}

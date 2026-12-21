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

use crate::metrics::oplog::record_oplog_storage_retry;
use crate::services::oplog::{
    ArchiveClaim, OplogArchiveError, OplogError, OplogFence, PrimaryOplogService, ScanPage,
    decode_scan_cursor, epoch_record_service, epoch_record_verdict, next_scan_cursor,
    record_epoch_verdict, refuse_if_fenced, retry_scan_storage_op,
};
use crate::storage::indexed::{
    IndexedStorage, IndexedStorageError, IndexedStorageLabelledApi, IndexedStorageMetaNamespace,
    IndexedStorageNamespace,
};
use bytes::Bytes;
use desert_rust::{BinaryDeserializer, BinarySerializer};
use golem_common::model::agent::AgentMode;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::OplogIndex;
use golem_common::model::type_id::TypeId;
use golem_common::model::{AgentId, OwnedAgentId, RetryConfig, ScanCursor, ShardEpoch};
use golem_common::retries::get_delay;
use golem_common::serialization::DecodeError;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::sync::{Arc, OnceLock};
use tracing::warn;

/// Runs a storage operation under the retry policy, retrying transient failures. Any other failure,
/// a fence included, is returned for the caller to classify.
async fn retry_storage_op<T, F, Fut>(
    retry_config: &RetryConfig,
    op_name: &str,
    key: &str,
    mut op: F,
) -> Result<T, IndexedStorageError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, IndexedStorageError>>,
{
    let mut attempts = 0u32;
    loop {
        attempts += 1;
        match op().await {
            Ok(val) => return Ok(val),
            Err(IndexedStorageError::Transient(msg)) => {
                if let Some(delay) = get_delay(retry_config, attempts) {
                    record_oplog_storage_retry(op_name);
                    warn!(
                        op = op_name,
                        key = key,
                        attempt = attempts,
                        delay_ms = delay.as_millis() as u64,
                        "Transient indexed storage error, retrying: {msg}"
                    );
                    tokio::time::sleep(delay).await;
                } else {
                    return Err(IndexedStorageError::Transient(format!(
                        "operation '{op_name}' failed for key '{key}' after {attempts} attempts: {msg}"
                    )));
                }
            }
            Err(err) => return Err(err),
        }
    }
}

/// How an archive level's storage calls are labelled and its failures described.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StreamLabels {
    /// The service label of every storage call.
    pub svc: &'static str,
    /// The entity label of the values the stream holds.
    pub entity: &'static str,
    /// The prefix of the retry operation names.
    pub op: &'static str,
    /// What the stream holds, as failure messages name it.
    pub what: &'static str,
}

/// One agent's entries at one archive level in indexed storage, each keyed by the last oplog
/// index it covers, written as the owner of a shard epoch: the epoch is recorded on the key when
/// the stream is opened and asserted on every write, and the first refusal latches, as it does for
/// the primary oplog. A compressed level keeps its chunks here; a blob level keeps only the epoch
/// record, which its writers check before they publish a chunk.
///
/// A refused write is `OplogError::Fenced` and is never retried. Any other storage failure is
/// returned as a maintenance failure, which archive maintenance retries later.
#[derive(Debug)]
pub(crate) struct FencedIndexedStream {
    agent_id: AgentId,
    namespace: IndexedStorageNamespace,
    key: String,
    labels: StreamLabels,
    indexed_storage: Arc<dyn IndexedStorage + Send + Sync>,
    retry_config: RetryConfig,
    /// The writer generation every write asserts. `None` asserts nothing.
    shard_epoch: Option<ShardEpoch>,
    /// Set by the first refused write, or at open when a newer owner's generation was already
    /// recorded. Every later write through this stream is refused without reaching the storage.
    fence: OnceLock<OplogFence>,
}

impl FencedIndexedStream {
    /// A stream that asserts no epoch, for reads, deletion and executors without a shard
    /// assignment.
    pub fn new(
        owned_agent_id: OwnedAgentId,
        namespace: IndexedStorageNamespace,
        labels: StreamLabels,
        indexed_storage: Arc<dyn IndexedStorage + Send + Sync>,
        retry_config: RetryConfig,
    ) -> Self {
        let key = owned_agent_id.storage_key();
        Self {
            agent_id: owned_agent_id.agent_id,
            namespace,
            key,
            labels,
            indexed_storage,
            retry_config,
            shard_epoch: None,
            fence: OnceLock::new(),
        }
    }

    /// A stream that writes as the owner of `shard_epoch`: records it on the key (a monotonic
    /// compare-and-set, as the primary oplog does at open) and asserts it on every write. A newer
    /// owner's record refuses the open, and the stream is returned already fenced. A record that
    /// fails for another reason, after the retries, fails the open.
    pub async fn opened(
        owned_agent_id: OwnedAgentId,
        namespace: IndexedStorageNamespace,
        labels: StreamLabels,
        indexed_storage: Arc<dyn IndexedStorage + Send + Sync>,
        retry_config: RetryConfig,
        shard_epoch: Option<ShardEpoch>,
    ) -> Result<Self, IndexedStorageError> {
        let mut stream = Self::new(
            owned_agent_id,
            namespace,
            labels,
            indexed_storage,
            retry_config,
        );
        let Some(shard_epoch) = shard_epoch else {
            return Ok(stream);
        };
        stream.shard_epoch = Some(shard_epoch);
        let svc_name = epoch_record_service(&stream.namespace);
        let outcome = retry_storage_op(&stream.retry_config, "set_key_epoch", &stream.key, || {
            let storage = stream.indexed_storage.clone();
            let namespace = stream.namespace.clone();
            let key = stream.key.clone();
            async move {
                storage
                    .set_key_epoch(svc_name, "set_key_epoch", namespace, &key, shard_epoch)
                    .await
            }
        })
        .await;
        if let Some(fence) = epoch_record_verdict(&stream.namespace, &stream.agent_id, outcome)? {
            let _ = stream.fence.set(fence);
        }
        Ok(stream)
    }

    /// The epoch this stream records and asserts, or `None` when it asserts none.
    pub fn shard_epoch(&self) -> Option<ShardEpoch> {
        self.shard_epoch
    }

    pub fn fence(&self) -> Option<OplogFence> {
        self.fence.get().cloned()
    }

    /// Where every write starts: refused, without reaching the storage, once the stream is fenced.
    pub fn refuse_if_fenced(&self) -> Result<(), OplogError> {
        refuse_if_fenced(self.fence.get())
    }

    /// Checks that the stream's epoch is still exactly the recorded one, writing nothing. An
    /// absent record refuses too, so a stream whose record a delete removed cannot pass. A stream
    /// without an epoch asserts nothing.
    pub async fn assert_epoch(&self) -> Result<(), OplogError> {
        self.refuse_if_fenced()?;
        match self.shard_epoch {
            Some(shard_epoch) => self.check_epoch(shard_epoch).await,
            None => Ok(()),
        }
    }

    /// Confirms, writing nothing, that the key's writer generation is exactly `epoch`; an absent
    /// record refuses. A refusal latches.
    pub async fn check_epoch(&self, shard_epoch: ShardEpoch) -> Result<(), OplogError> {
        let labels = self.labels;
        let checked = retry_storage_op(
            &self.retry_config,
            &format!("{}_assert_epoch", labels.op),
            &self.key,
            || {
                let is = self.indexed_storage.clone();
                let ns = self.namespace.clone();
                let key = self.key.clone();
                // Trimming up to index 0 removes nothing, and checks the generation in the same
                // atomic step as any trim.
                async move {
                    is.with(labels.svc, "assert_epoch")
                        .drop_prefix(ns, &key, 0, Some(shard_epoch))
                        .await
                }
            },
        )
        .await;
        record_epoch_verdict("archive_assert_epoch", &checked);
        checked.map_err(|error| self.write_error("check the writer generation of", error))
    }

    /// Appends `value` under `id`, asserting the stream's epoch. With `claim`, the append lands
    /// only while the agent's archive write claim still holds it.
    pub async fn append<V: BinarySerializer + Sync>(
        &self,
        id: OplogIndex,
        value: &V,
        claim: Option<&ArchiveClaim>,
    ) -> Result<(), OplogError> {
        let id: u64 = id.into();
        let labels = self.labels;
        let shard_epoch = self.shard_epoch;
        let guarded = match claim {
            Some(claim) => Some((
                claim,
                Bytes::from(
                    golem_common::serialization::serialize(value).map_err(|error| {
                        OplogError::Maintenance(format!(
                            "failed to encode {}: {error}",
                            labels.what
                        ))
                    })?,
                ),
            )),
            None => None,
        };
        let appended = retry_storage_op(
            &self.retry_config,
            &format!("{}_append", labels.op),
            &self.key,
            || {
                let is = self.indexed_storage.clone();
                let ns = self.namespace.clone();
                let key = self.key.clone();
                let guarded = guarded.clone();
                async move {
                    match guarded {
                        Some((claim, bytes)) => {
                            is.append_if_archive_claim(
                                &ns,
                                &key,
                                Arc::from([(id, bytes)]),
                                shard_epoch,
                                claim.bytes(),
                            )
                            .await
                        }
                        None => is
                            .with_entity(labels.svc, "append", labels.entity)
                            .append(ns, &key, id, value, shard_epoch)
                            .await
                            .map(|()| true),
                    }
                }
            },
        )
        .await;
        if shard_epoch.is_some() {
            record_epoch_verdict("archive_append", &appended);
        }
        match appended {
            Ok(true) => Ok(()),
            Ok(false) => Err(self.claim_changed("append")),
            Err(error) => Err(self.write_error("append", error)),
        }
    }

    /// The first entry whose id is at least `id`.
    pub async fn closest<V: BinaryDeserializer>(
        &self,
        id: OplogIndex,
    ) -> Result<Option<(OplogIndex, V)>, OplogArchiveError> {
        let labels = self.labels;
        let found = retry_storage_op(
            &self.retry_config,
            &format!("{}_closest", labels.op),
            &self.key,
            || {
                let is = self.indexed_storage.clone();
                let ns = self.namespace.clone();
                let key = self.key.clone();
                async move {
                    is.with_entity(labels.svc, "read", labels.entity)
                        .closest_try_decode(ns, &key, id.into())
                        .await
                }
            },
        )
        .await
        .map_err(|error| self.read_error("read", error))?;
        found.map(|(id, value)| self.decoded(id, value)).transpose()
    }

    fn decoded<V>(
        &self,
        id: u64,
        value: Result<V, DecodeError>,
    ) -> Result<(OplogIndex, V), OplogArchiveError> {
        value
            .map(|value| (OplogIndex::from_u64(id), value))
            .map_err(|error| {
                OplogArchiveError::Corruption(format!(
                    "failed to decode {} for {} at {id}: {error}",
                    self.labels.what, self.agent_id
                ))
            })
    }

    pub async fn length(&self) -> Result<u64, OplogArchiveError> {
        let labels = self.labels;
        retry_storage_op(
            &self.retry_config,
            &format!("{}_length", labels.op),
            &self.key,
            || {
                let is = self.indexed_storage.clone();
                let ns = self.namespace.clone();
                let key = self.key.clone();
                async move { is.with(labels.svc, "length").length(ns, &key).await }
            },
        )
        .await
        .map_err(|error| self.read_error("read the length of", error))
    }

    /// The id of the last entry, or `OplogIndex::NONE` when there is none.
    pub async fn last_id(&self) -> Result<OplogIndex, OplogArchiveError> {
        self.read_last_id(false).await
    }

    /// The id of the last entry, as [`Self::last_id`], read for maintenance; see
    /// [`IndexedStorage::inspect_last_id`].
    pub async fn inspect_last_id(&self) -> Result<OplogIndex, OplogArchiveError> {
        self.read_last_id(true).await
    }

    async fn read_last_id(&self, inspect: bool) -> Result<OplogIndex, OplogArchiveError> {
        let labels = self.labels;
        retry_storage_op(
            &self.retry_config,
            &format!("{}_last_id", labels.op),
            &self.key,
            || {
                let is = self.indexed_storage.clone();
                let ns = self.namespace.clone();
                let key = self.key.clone();
                async move {
                    let storage = is.with_entity(labels.svc, "last_id", labels.entity);
                    if inspect {
                        storage.inspect_last_id(ns, &key).await
                    } else {
                        storage.last_id(ns, &key).await
                    }
                }
            },
        )
        .await
        .map(|id| OplogIndex::from_u64(id.unwrap_or_default()))
        .map_err(|error| self.read_error("read the last index of", error))
    }

    pub async fn exists(&self) -> Result<bool, OplogArchiveError> {
        let labels = self.labels;
        retry_storage_op(
            &self.retry_config,
            &format!("{}_exists", labels.op),
            &self.key,
            || {
                let is = self.indexed_storage.clone();
                let ns = self.namespace.clone();
                let key = self.key.clone();
                async move { is.with(labels.svc, "exists").exists(ns, &key).await }
            },
        )
        .await
        .map_err(|error| self.read_error("check the existence of", error))
    }

    /// Trims every entry up to `last_dropped_id`, asserting the stream's epoch, and deletes the
    /// key once it holds nothing: only while it is still empty, and the writer generation stays
    /// behind, so a newer owner's or a concurrent writer's entries are never removed and this
    /// owner can keep writing the key. Returns how many entries remain. A refusal removes nothing.
    /// With `claim`, the trim lands only while the agent's archive write claim still holds it.
    pub async fn drop_prefix(
        &self,
        last_dropped_id: OplogIndex,
        claim: Option<&ArchiveClaim>,
    ) -> Result<u64, OplogError> {
        let labels = self.labels;
        let dropped_id: u64 = last_dropped_id.into();
        let shard_epoch = self.shard_epoch;
        let trimmed = retry_storage_op(
            &self.retry_config,
            &format!("{}_drop_prefix", labels.op),
            &self.key,
            || {
                let is = self.indexed_storage.clone();
                let ns = self.namespace.clone();
                let key = self.key.clone();
                async move {
                    match claim {
                        Some(claim) => {
                            is.drop_prefix_if_archive_claim(
                                ns,
                                &key,
                                dropped_id,
                                shard_epoch,
                                claim.bytes(),
                            )
                            .await
                        }
                        None => is
                            .with(labels.svc, "drop_prefix")
                            .drop_prefix(ns, &key, dropped_id, shard_epoch)
                            .await
                            .map(|()| true),
                    }
                }
            },
        )
        .await;
        if shard_epoch.is_some() {
            record_epoch_verdict("archive_drop_prefix", &trimmed);
        }
        match trimmed {
            Ok(true) => {}
            Ok(false) => return Err(self.claim_changed("drop the prefix of")),
            Err(error) => return Err(self.write_error("drop the prefix of", error)),
        }
        let remaining = self
            .length()
            .await
            .map_err(|error| OplogError::Maintenance(error.to_string()))?;
        if remaining == 0 {
            let deleted = retry_storage_op(
                &self.retry_config,
                &format!("{}_delete_empty", labels.op),
                &self.key,
                || {
                    let is = self.indexed_storage.clone();
                    let ns = self.namespace.clone();
                    let key = self.key.clone();
                    async move {
                        is.with(labels.svc, "drop_prefix")
                            .delete_empty_with_epoch(ns, &key, shard_epoch)
                            .await
                    }
                },
            )
            .await;
            if shard_epoch.is_some() {
                record_epoch_verdict("archive_delete_empty", &deleted);
            }
            match deleted {
                Err(error @ IndexedStorageError::Fenced { .. }) => return Err(self.latch(error)),
                Err(error) => warn!(
                    agent_id = %self.agent_id,
                    namespace = ?self.namespace,
                    error = %error,
                    "Failed to remove an emptied oplog archive key after deleting its entries"
                ),
                Ok(_) => {}
            }
        }
        Ok(remaining)
    }

    /// Deletes the key and its recorded generation, only while the generation is this stream's
    /// epoch, for a release of the oplog rows of an agent whose key the caller found empty. A
    /// stream without an epoch refuses: without the check it could remove a newer owner's key. A
    /// newer owner's record refuses too, and latches.
    pub async fn release(&self) -> Result<(), OplogError> {
        let labels = self.labels;
        let shard_epoch = self.shard_epoch.ok_or_else(|| {
            OplogError::Maintenance(format!(
                "cannot release {} of {} without an owning epoch",
                labels.what, self.agent_id
            ))
        })?;
        self.refuse_if_fenced()?;
        let deleted = retry_storage_op(
            &self.retry_config,
            &format!("{}_release", labels.op),
            &self.key,
            || {
                let is = self.indexed_storage.clone();
                let ns = self.namespace.clone();
                let key = self.key.clone();
                async move {
                    is.with(labels.svc, "release")
                        .delete_with_epoch(ns, &key, Some(shard_epoch))
                        .await
                }
            },
        )
        .await;
        match deleted {
            Ok(()) => Ok(()),
            Err(error @ IndexedStorageError::Fenced { .. }) => Err(self.latch(error)),
            Err(error) => Err(self.write_error("release", error)),
        }
    }

    /// Deletes the key and its recorded generation. With `Some(epoch)` it first records the epoch
    /// (the monotonic compare-and-set of an open; a release or an executor that never opened the
    /// key at this epoch left no such record), then deletes only while the record is exactly that
    /// epoch; a newer owner's record refuses with `OplogError::Fenced`, deleting nothing. `None`
    /// deletes whatever epoch recorded it.
    pub async fn delete(&self, expected_epoch: Option<ShardEpoch>) -> Result<(), OplogError> {
        if let Some(shard_epoch) = expected_epoch {
            self.record_epoch(shard_epoch).await?;
        }
        let labels = self.labels;
        retry_storage_op(
            &self.retry_config,
            &format!("{}_delete", labels.op),
            &self.key,
            || {
                let is = self.indexed_storage.clone();
                let ns = self.namespace.clone();
                let key = self.key.clone();
                async move {
                    is.with(labels.svc, "delete")
                        .delete_with_epoch(ns, &key, expected_epoch)
                        .await
                }
            },
        )
        .await
        .map_err(|error| self.write_error("delete", error))
    }

    /// Records `shard_epoch` on the key as an open does; a newer record refuses and latches.
    pub async fn record_epoch(&self, shard_epoch: ShardEpoch) -> Result<(), OplogError> {
        let svc_name = epoch_record_service(&self.namespace);
        retry_storage_op(&self.retry_config, "set_key_epoch", &self.key, || {
            let storage = self.indexed_storage.clone();
            let namespace = self.namespace.clone();
            let key = self.key.clone();
            async move {
                storage
                    .set_key_epoch(svc_name, "set_key_epoch", namespace, &key, shard_epoch)
                    .await
            }
        })
        .await
        .map_err(|error| self.write_error("record the epoch of", error))
    }

    /// A guarded write that found the agent's archive write claim changed, by a takeover or the
    /// agent's delete. It wrote nothing.
    fn claim_changed(&self, action: &str) -> OplogError {
        OplogError::Maintenance(format!(
            "failed to {action} {} for {}: its archive write claim changed",
            self.labels.what, self.agent_id
        ))
    }

    /// Describes a failed read, keeping whether a later read can pass.
    fn read_error(&self, action: &str, error: IndexedStorageError) -> OplogArchiveError {
        OplogArchiveError::of_indexed(
            &error,
            format!(
                "failed to {action} {} for {}: {error}",
                self.labels.what, self.agent_id
            ),
        )
    }

    /// Classifies a failed storage write: a refusal latches the fence and ends this stream's
    /// writes, and anything else is a maintenance failure the archive transfer retries later.
    fn write_error(&self, action: &str, error: IndexedStorageError) -> OplogError {
        match error {
            IndexedStorageError::Fenced { .. } => self.latch(error),
            other => OplogError::Maintenance(self.read_error(action, other).to_string()),
        }
    }

    /// Latches the fence a refused storage call reported, and returns it as the write's error.
    fn latch(&self, error: IndexedStorageError) -> OplogError {
        let fence = OplogFence::refused(self.agent_id, error);
        if self.fence.set(fence.clone()).is_ok() {
            warn!(
                agent_id = %self.agent_id,
                namespace = ?self.namespace,
                expected_epoch = fence.expected_epoch.0,
                actual_epoch = ?fence.actual_epoch.map(|epoch| epoch.0),
                "Oplog archive write fenced: the shard has a new owner, refusing further writes"
            );
        }
        OplogError::Fenced(fence)
    }
}

/// A page of the agents of one component that hold a stream in `meta(mode)`, for the archive
/// services' `scan_for_type`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn scan_type_streams(
    indexed_storage: &Arc<dyn IndexedStorage + Send + Sync>,
    retry_config: &RetryConfig,
    labels: StreamLabels,
    environment_id: &EnvironmentId,
    type_id: TypeId,
    modes: Option<AgentMode>,
    cursor: ScanCursor,
    count: u64,
    meta: impl Fn(AgentMode) -> IndexedStorageMetaNamespace,
) -> Result<ScanPage, WorkerExecutorError> {
    let state = decode_scan_cursor(&cursor, modes)?;
    let namespace = meta(state.mode);
    let prefix = OwnedAgentId::type_storage_key_prefix(*environment_id, type_id);
    let resume = state.resume.clone();
    let (next_resume, keys) = retry_scan_storage_op(
        retry_config,
        &format!("{}_scan", labels.op),
        &prefix,
        || {
            let is = indexed_storage.clone();
            let namespace = namespace.clone();
            let prefix = prefix.clone();
            let resume = resume.clone();
            async move {
                is.with(labels.svc, "scan")
                    .scan_stable(namespace, Some(&prefix), resume, count)
                    .await
            }
        },
    )
    .await?;

    // Each key is the stream of one agent.
    Ok(ScanPage {
        cursor: next_scan_cursor(state, modes, next_resume)?,
        examined_keys: keys.len() as u64,
        agent_ids: PrimaryOplogService::owned_agent_ids_of_keys(environment_id, keys),
    })
}

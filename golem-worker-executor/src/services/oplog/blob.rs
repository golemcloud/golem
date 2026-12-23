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

use crate::services::oplog::fenced_stream::{FencedIndexedStream, StreamLabels};
use crate::services::oplog::multilayer::{OplogArchive, OplogArchiveError, OplogArchiveResult};
use crate::services::oplog::reader::{OplogReadError, OplogReadSource, verify_persisted_entries};
use crate::services::oplog::retention::OplogRetention;
use crate::services::oplog::{
    ArchiveClaim, ArchiveIncarnations, CompressedOplogChunk, OplogArchiveService, OplogError,
    OplogFence, ScanPage,
};
use crate::storage::indexed::{IndexedStorage, IndexedStorageNamespace};
use async_trait::async_trait;
use evicting_cache_map::EvictingCacheMap;
use golem_common::model::agent::AgentMode;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::{OplogEntry, OplogIndex};
use golem_common::model::type_id::TypeId;
use golem_common::model::{AgentFingerprint, OwnedAgentId, RetryConfig, ScanCursor, ShardEpoch};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::storage::blob::{
    BlobStorage, BlobStorageLabelledApi, BlobStorageNamespace,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tracing::warn;

mod discovery;

pub use discovery::incarnation_directory;

const FENCE_LABELS: StreamLabels = StreamLabels {
    svc: "blob_oplog",
    entity: "blob_fence",
    op: "blob_fence",
    what: "blob oplog fence",
};

/// An oplog archive implementation that stores compressed chunks of the oplog in the configured
/// blob storage.
///
/// Each incarnation of an agent has a directory of its own, `{agent}/{fingerprint}/`, and its
/// objects are its archive: a listing finds the chunks
/// `{agent}/{fingerprint}/chunk-{first}-{last}-{uuid}` by their names, which carry their index
/// ranges. A writer publishes a chunk at a fresh key in three steps: it reserves the key with zero bytes, checks that its epoch is still the one recorded on
/// the level's fence in indexed storage, and replaces the reservation only while it is unchanged.
/// A writer that records a newer epoch first retires every reservation that still holds zero
/// bytes, so a former owner's upload that is still on its way cannot land after the new owner
/// has read the archive.
#[derive(Debug)]
pub struct BlobOplogArchiveService {
    blob_storage: Arc<dyn BlobStorage + Send + Sync>,
    indexed_storage: Arc<dyn IndexedStorage + Send + Sync>,
    level: usize,
    retry_config: RetryConfig,
}

impl BlobOplogArchiveService {
    const MAX_CHUNK_SIZE: usize = super::MAX_ATOMIC_OPLOG_BATCH_SIZE;
    const CACHE_SIZE: usize = 4096;

    pub fn new(
        blob_storage: Arc<dyn BlobStorage + Send + Sync>,
        indexed_storage: Arc<dyn IndexedStorage + Send + Sync>,
        level: usize,
        retry_config: RetryConfig,
    ) -> Self {
        BlobOplogArchiveService {
            blob_storage,
            indexed_storage,
            level,
            retry_config,
        }
    }

    /// The level's fence for an agent, asserting no epoch.
    fn fence(&self, owned_agent_id: &OwnedAgentId, agent_mode: AgentMode) -> FencedIndexedStream {
        FencedIndexedStream::new(
            owned_agent_id.clone(),
            BlobOplogArchive::fence_namespace(owned_agent_id, agent_mode, self.level),
            FENCE_LABELS,
            self.indexed_storage.clone(),
            self.retry_config.clone(),
        )
    }

    fn namespace(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
    ) -> BlobStorageNamespace {
        BlobOplogArchive::blob_namespace(owned_agent_id, agent_mode, self.level)
    }

    /// The directory of the incarnation that the level holds for the agent, with its listing
    /// and the published chunks that overlap `range`, for a read that does not know the
    /// incarnation; see [`discovery::current_incarnation`]. One listing of the agent gives both.
    async fn incarnation(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        range: Option<std::ops::RangeInclusive<OplogIndex>>,
    ) -> OplogArchiveResult<Option<(String, discovery::IncarnationListing)>> {
        let mut incarnations = discovery::incarnations(
            self.blob_storage.as_ref(),
            &self.namespace(owned_agent_id, agent_mode),
            &owned_agent_id.agent_id,
            range,
        )
        .await?;
        Ok(
            discovery::current_incarnation(&incarnations, &owned_agent_id.agent_id).map(
                |directory| {
                    let listing = incarnations.remove(&directory).unwrap_or_default();
                    (directory, listing)
                },
            ),
        )
    }

    async fn open_directory(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        directory: String,
        shard_epoch: Option<ShardEpoch>,
    ) -> OplogArchiveResult<BlobOplogArchive> {
        BlobOplogArchive::opened(
            owned_agent_id.clone(),
            agent_mode,
            directory,
            self.blob_storage.clone(),
            self.indexed_storage.clone(),
            self.level,
            self.retry_config.clone(),
            shard_epoch,
        )
        .await
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl OplogArchiveService for BlobOplogArchiveService {
    /// The handle reads and writes the directory of the incarnation `fingerprint` only.
    async fn open(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        fingerprint: AgentFingerprint,
        shard_epoch: Option<ShardEpoch>,
    ) -> OplogArchiveResult<Arc<dyn OplogArchive + Send + Sync>> {
        let directory = discovery::incarnation_directory(&owned_agent_id.agent_id, fingerprint);
        Ok(Arc::new(
            self.open_directory(owned_agent_id, agent_mode, directory, shard_epoch)
                .await?,
        ))
    }

    async fn open_fresh(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        fingerprint: AgentFingerprint,
        shard_epoch: Option<ShardEpoch>,
    ) -> OplogArchiveResult<Arc<dyn OplogArchive + Send + Sync>> {
        self.open(owned_agent_id, agent_mode, fingerprint, shard_epoch)
            .await
    }

    /// Retires the `Create` chunks of the deleted incarnations, removes the fence with its
    /// recorded generation, then removes the directories of those incarnations. A writer checks
    /// the fence after it reserves a key, so a writer whose check passed reserved its key before
    /// the fence went, and the directory delete removes the reservation: its replacement can no
    /// longer land. The directory of another incarnation stays, so a delete that a newer owner's
    /// record no longer refuses, as after that owner released its rows, cannot remove the
    /// objects or the retention record of the agent created again.
    ///
    /// A delete of one incarnation (`Only`) writes the record [`discovery::deletion_key`] in its
    /// directory before it retires the `Create` chunk. A removal of debris (`AllExcept`) removes
    /// only directories that hold that record and no published `Create` chunk, so it never takes
    /// the directory of a live incarnation that a create made after it decided there was debris.
    ///
    /// With `Some(expected_epoch)`, a level that holds `Create` gives it up only to that epoch.
    /// The delete reads each `Create` chunk with its validator before it checks the epoch, and
    /// replaces the chunk with a retired marker only while it still holds those bytes. A writable
    /// open records its epoch before it pins `Create` with a rewrite, so an open that pinned
    /// after the read fails the replacement, and an open that pinned before it fails the check.
    async fn delete(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        incarnations: ArchiveIncarnations,
        expected_epoch: Option<ShardEpoch>,
    ) -> Result<(), OplogError> {
        let namespace = self.namespace(owned_agent_id, agent_mode);
        let fence = self.fence(owned_agent_id, agent_mode);
        let maintenance = |action: &str, error: &dyn std::fmt::Display| {
            OplogError::Maintenance(format!(
                "failed to {action} the blob oplog of {}: {error}",
                owned_agent_id.agent_id
            ))
        };
        let directories = match incarnations {
            ArchiveIncarnations::Only(fingerprint) => vec![discovery::incarnation_directory(
                &owned_agent_id.agent_id,
                fingerprint,
            )],
            ArchiveIncarnations::AllExcept(fingerprint) => {
                let kept = discovery::incarnation_directory(&owned_agent_id.agent_id, fingerprint);
                discovery::incarnations(
                    self.blob_storage.as_ref(),
                    &namespace,
                    &owned_agent_id.agent_id,
                    None,
                )
                .await
                .map_err(|error| maintenance("list the incarnations of", &error))?
                .into_iter()
                .filter(|(directory, listing)| {
                    *directory != kept && listing.deleted && !listing.anchored
                })
                .map(|(directory, _)| directory)
                .collect()
            }
        };
        // Only the delete of an incarnation marks its directory deleted; the removal of debris
        // removes only marked directories, so it never removes a live incarnation that it did
        // not see when it decided that the agent holds debris.
        let marked = match incarnations {
            ArchiveIncarnations::Only(_) => directories.as_slice(),
            ArchiveIncarnations::AllExcept(_) => &[],
        };
        let mark_deleted = async || -> Result<(), OplogError> {
            for directory in marked {
                self.blob_storage
                    .with("blob_oplog", "mark_deleted")
                    .put_raw(
                        namespace.clone(),
                        Path::new(&discovery::deletion_key(directory)),
                        b"deleted",
                    )
                    .await
                    .map_err(|error| maintenance("mark the deletion of", &error))?;
            }
            Ok(())
        };
        if let Some(expected_epoch) = expected_epoch {
            // The read comes before the check: an open that pins after the read changes the
            // bytes, so the replacement below fails, and an open that pinned before it recorded
            // its epoch first, so the check refuses the delete.
            let mut anchors = Vec::new();
            for directory in &directories {
                anchors.extend(
                    read_anchors(self.blob_storage.as_ref(), &namespace, directory)
                        .await
                        .map_err(|error| maintenance("read the anchor of", &error))?,
                );
            }
            // The delete records its epoch as an open does (a release removed the record with the
            // rows), so a newer owner's record refuses it before it touches the level.
            fence.record_epoch(expected_epoch).await?;
            fence.check_epoch(expected_epoch).await?;
            mark_deleted().await?;
            for (path, validator, _) in anchors {
                let retired = self
                    .blob_storage
                    .replace_archive_chunk_reservation(
                        &namespace,
                        &path,
                        &validator,
                        discovery::RETIRED_RESERVATION,
                    )
                    .await
                    .map_err(|error| maintenance("retire the anchor of", &error))?;
                if !retired {
                    // A newer owner's open pinned it; its record refuses the check. The mark
                    // goes, so the live incarnation does not look deleted; a mark that stays
                    // after a crash here is harmless while the anchor stays published.
                    for directory in marked {
                        let _ = self
                            .blob_storage
                            .with("blob_oplog", "unmark_deleted")
                            .delete(
                                namespace.clone(),
                                Path::new(&discovery::deletion_key(directory)),
                            )
                            .await;
                    }
                    fence.check_epoch(expected_epoch).await?;
                    return Err(maintenance(
                        "retire the anchor of",
                        &"the `Create` chunk changed",
                    ));
                }
            }
        }
        if expected_epoch.is_none() {
            mark_deleted().await?;
        }
        // A newer owner that recorded its epoch since refuses the removal of its record, and the
        // directories stay.
        fence.delete(expected_epoch).await?;
        for directory in directories {
            // The deletion record goes last: a backend that removes some objects of a directory
            // and fails on others, as an S3 `DeleteObjects` request can, must not leave chunks
            // without the record that makes them debris.
            let objects = discovery::objects_before_deletion_record(
                self.blob_storage.as_ref(),
                &namespace,
                &directory,
            )
            .await
            .map_err(|error| maintenance("list", &error))?;
            self.blob_storage
                .with("blob_oplog", "delete")
                .delete_many(namespace.clone(), &objects)
                .await
                .map_err(|error| maintenance("drop", &error))?;
            self.blob_storage
                .with("blob_oplog", "delete")
                .delete_dir(namespace.clone(), Path::new(&directory))
                .await
                .map_err(|error| maintenance("drop", &error))?;
        }
        Ok(())
    }

    async fn read_source(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        idx: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, OplogReadError> {
        if n == 0 {
            return Ok(BTreeMap::new());
        }
        let source = OplogReadSource::Archive(self.level);
        let end = OplogIndex::from_u64(idx.as_u64().saturating_add(n - 1));
        let Some((directory, listing)) = self
            .incarnation(owned_agent_id, agent_mode, Some(idx..=end))
            .await
            .map_err(|error| OplogReadError::of_archive(source, error))?
        else {
            return Ok(BTreeMap::new());
        };
        let archive = self
            .open_directory(owned_agent_id, agent_mode, directory, None)
            .await
            .map_err(|error| OplogReadError::of_archive(source, error))?;
        archive.read_chunks(listing.chunks, idx, n).await
    }

    async fn exists(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
    ) -> OplogArchiveResult<bool> {
        discovery::exists(
            self.blob_storage.as_ref(),
            &self.namespace(owned_agent_id, agent_mode),
            &owned_agent_id.agent_id,
        )
        .await
    }

    async fn holds_debris(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
    ) -> OplogArchiveResult<bool> {
        Ok(discovery::incarnations(
            self.blob_storage.as_ref(),
            &self.namespace(owned_agent_id, agent_mode),
            &owned_agent_id.agent_id,
            None,
        )
        .await?
        .values()
        .any(|listing| listing.published || listing.deleted))
    }

    async fn scan_for_type(
        &self,
        environment_id: &EnvironmentId,
        type_id: TypeId,
        modes: Option<AgentMode>,
        cursor: ScanCursor,
        count: u64,
    ) -> Result<ScanPage, WorkerExecutorError> {
        discovery::scan_for_type(
            self.blob_storage.as_ref(),
            self.level,
            environment_id,
            type_id,
            modes,
            cursor,
            count,
        )
        .await
    }

    async fn get_last_index(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
    ) -> OplogArchiveResult<OplogIndex> {
        Ok(self
            .incarnation(owned_agent_id, agent_mode, None)
            .await?
            .map_or(OplogIndex::NONE, |(_, listing)| listing.last))
    }

    async fn released_retention(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
    ) -> OplogArchiveResult<Option<OplogRetention>> {
        let Some((directory, _)) = self.incarnation(owned_agent_id, agent_mode, None).await? else {
            return Ok(None);
        };
        let key = discovery::retention_key(&directory);
        let Some(bytes) = self
            .blob_storage
            .with("blob_oplog", "read_retention")
            .get_raw(self.namespace(owned_agent_id, agent_mode), Path::new(&key))
            .await
            .map_err(|error| {
                OplogArchiveError::of_blob(
                    &error,
                    format!(
                        "failed to read the released oplog retention of {} in blob storage: {error}",
                        owned_agent_id.agent_id
                    ),
                )
            })?
        else {
            return Ok(None);
        };
        golem_common::serialization::deserialize(&bytes)
            .map(Some)
            .map_err(|error| {
                OplogArchiveError::Corruption(format!(
                    "failed to decode the released oplog retention of {} in blob storage: {error}",
                    owned_agent_id.agent_id
                ))
            })
    }
}

/// The `Create` chunks in the incarnation's directory with the validator and the bytes that each
/// holds, without the chunks that a delete retired since the listing.
async fn read_anchors(
    storage: &(dyn BlobStorage + Send + Sync),
    namespace: &BlobStorageNamespace,
    directory: &str,
) -> OplogArchiveResult<Vec<(Box<Path>, String, Vec<u8>)>> {
    let mut anchors = Vec::new();
    for path in discovery::anchor_chunks(storage, namespace, directory).await? {
        let read = storage
            .get_archive_chunk(namespace, &path)
            .await
            .map_err(|error| {
                OplogArchiveError::of_blob(
                    &error,
                    format!("failed to read the `Create` chunk in {directory}: {error}"),
                )
            })?;
        if let Some((bytes, validator)) = read
            && bytes.len() > discovery::RETIRED_RESERVATION.len()
        {
            anchors.push((path, validator, bytes));
        }
    }
    Ok(anchors)
}

#[derive(Debug)]
struct BlobOplogArchive {
    owned_agent_id: OwnedAgentId,
    agent_mode: AgentMode,
    /// The directory of the incarnation that this handle reads and writes.
    directory: String,
    blob_storage: Arc<dyn BlobStorage + Send + Sync>,
    indexed_storage: Arc<dyn IndexedStorage + Send + Sync>,
    level: usize,
    retry_config: RetryConfig,
    /// The level's epoch record, which every publication checks.
    fence: FencedIndexedStream,
    /// `cache` is guarded by a `std` mutex rather than an async lock: the archive is used both by
    /// wasmtime store-polled futures (durable host calls) and by independent tokio tasks. Tokio's
    /// fair locks hand ownership to a queued waiter at wake time, before it is polled, so a
    /// store-polled future queued on an async lock could become its owner while the store is
    /// unable to poll it (wasmtime#11869/#11870), wedging every other user of the archive. Every
    /// critical section below is synchronous and never spans an `await`.
    #[allow(clippy::type_complexity)]
    cache: Mutex<
        EvictingCacheMap<
            OplogIndex,
            OplogEntry,
            { BlobOplogArchiveService::CACHE_SIZE },
            fn(OplogIndex, OplogEntry) -> (),
        >,
    >,
}

impl BlobOplogArchive {
    /// Every entry of `idx..idx + n` that the listed `chunks` hold. Chunks of the same oplog
    /// that cover the same index hold the same entry, so the first one read is kept.
    async fn read_chunks(
        &self,
        mut chunks: Vec<(OplogIndex, OplogIndex, Box<Path>)>,
        idx: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, OplogReadError> {
        if n == 0 {
            return Ok(BTreeMap::new());
        }
        let end = OplogIndex::from_u64(idx.as_u64().saturating_add(n - 1));
        chunks.retain(|(first, last, _)| *first <= end && *last >= idx);
        chunks.sort_by_key(|(_, last, _)| std::cmp::Reverse(*last));

        let mut result = BTreeMap::new();
        for (first, last, path) in chunks {
            let from = first.max(idx);
            let to = last.min(end);
            {
                let mut cache = self.cache.lock().unwrap();
                let mut index = from;
                while index <= to {
                    if let std::collections::btree_map::Entry::Vacant(vacant) = result.entry(index)
                    {
                        let Some(entry) = cache.get(&index) else {
                            break;
                        };
                        vacant.insert(entry.clone());
                    }
                    index = index.next();
                }
                if index > to {
                    continue;
                }
            }
            let Some(entries) = self.load_chunk(first, last, &path).await? else {
                continue;
            };
            let mut cache = self.cache.lock().unwrap();
            for (index, entry) in entries {
                cache.insert(index, entry.clone());
                if index >= idx && index <= end {
                    result.entry(index).or_insert(entry);
                }
            }
        }
        Ok(result)
    }

    /// A handle that writes as the owner of `shard_epoch`, recorded on the level's fence; `None`
    /// records and asserts nothing, for reads and executors without a shard assignment. A handle
    /// that records its epoch settles the reservations of earlier writers before it is returned,
    /// so it reads the archive only after no former owner's upload can land. A record that fails
    /// for another reason than a newer owner's fails the open.
    #[allow(clippy::too_many_arguments)]
    async fn opened(
        owned_agent_id: OwnedAgentId,
        agent_mode: AgentMode,
        directory: String,
        blob_storage: Arc<dyn BlobStorage + Send + Sync>,
        indexed_storage: Arc<dyn IndexedStorage + Send + Sync>,
        level: usize,
        retry_config: RetryConfig,
        shard_epoch: Option<ShardEpoch>,
    ) -> OplogArchiveResult<Self> {
        let fence = FencedIndexedStream::opened(
            owned_agent_id.clone(),
            Self::fence_namespace(&owned_agent_id, agent_mode, level),
            FENCE_LABELS,
            indexed_storage.clone(),
            retry_config.clone(),
            shard_epoch,
        )
        .await
        .map_err(|error| {
            OplogArchiveError::of_indexed(
                &error,
                format!(
                    "failed to record the owning epoch of the blob oplog of {owned_agent_id} at level {level}: {error}"
                ),
            )
        })?;
        let archive = BlobOplogArchive {
            owned_agent_id,
            agent_mode,
            directory,
            blob_storage,
            indexed_storage,
            level,
            retry_config,
            fence,
            cache: Mutex::new(EvictingCacheMap::new()),
        };
        if shard_epoch.is_some() && archive.fence.fence().is_none() {
            discovery::settle(
                archive.blob_storage.as_ref(),
                &archive.namespace(),
                &archive.directory,
            )
            .await?;
            archive.pin_anchor().await?;
        }
        Ok(archive)
    }

    /// Rewrites each `Create` chunk with a higher pin count, after this handle recorded its
    /// epoch. A delete that read a chunk before the rewrite can no longer retire it, and a delete
    /// that reads it after the rewrite fails its epoch check. A chunk that changed since the read
    /// was retired by a delete, or pinned by a newer owner, whose record refuses this handle's
    /// writes.
    async fn pin_anchor(&self) -> OplogArchiveResult<()> {
        let namespace = self.namespace();
        let anchors = read_anchors(self.blob_storage.as_ref(), &namespace, &self.directory).await?;
        for (path, validator, bytes) in anchors {
            let mut chunk: CompressedOplogChunk = golem_common::serialization::decode(&bytes)
                .map_err(|error| {
                    OplogArchiveError::Corruption(format!(
                        "failed to decode the `Create` chunk of {} in blob storage: {error}",
                        self.owned_agent_id.agent_id
                    ))
                })?;
            chunk.pin += 1;
            let pinned = golem_common::serialization::serialize(&chunk).map_err(|error| {
                OplogArchiveError::Failed(format!(
                    "failed to encode the `Create` chunk of {}: {error}",
                    self.owned_agent_id.agent_id
                ))
            })?;
            let pinned = self
                .blob_storage
                .replace_archive_chunk_reservation(&namespace, &path, &validator, &pinned)
                .await
                .map_err(|error| {
                    OplogArchiveError::of_blob(
                        &error,
                        format!(
                            "failed to pin the `Create` chunk of {} in blob storage: {error}",
                            self.owned_agent_id.agent_id
                        ),
                    )
                })?;
            // The chunk changed since it was read: another open pinned it, which pins it for this
            // one too, or a delete retired it, and then the agent this open read is gone.
            if !pinned
                && !read_anchors(self.blob_storage.as_ref(), &namespace, &self.directory)
                    .await?
                    .iter()
                    .any(|(anchor, _, _)| *anchor == path)
            {
                return Err(OplogArchiveError::Failed(format!(
                    "a delete retired the `Create` chunk of {} while an open pinned it",
                    self.owned_agent_id.agent_id
                )));
            }
        }
        Ok(())
    }

    fn fence_namespace(
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        level: usize,
    ) -> IndexedStorageNamespace {
        IndexedStorageNamespace::BlobOplogFence {
            owned_agent_id: owned_agent_id.clone(),
            agent_mode,
            level,
        }
    }

    fn blob_namespace(
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        level: usize,
    ) -> BlobStorageNamespace {
        BlobStorageNamespace::CompressedOplog {
            environment_id: owned_agent_id.environment_id(),
            type_tag: owned_agent_id.agent_id.type_tag(),
            agent_mode,
            level,
        }
    }

    fn namespace(&self) -> BlobStorageNamespace {
        Self::blob_namespace(&self.owned_agent_id, self.agent_mode, self.level)
    }

    fn maintenance(&self, action: &str, error: impl std::fmt::Display) -> OplogError {
        OplogError::Maintenance(format!(
            "failed to {action} blob oplog chunk for {}: {error}",
            self.owned_agent_id.agent_id
        ))
    }

    /// The bytes at `path`, or `None` when the object is gone.
    async fn fetch(&self, path: &Path) -> Result<Option<Vec<u8>>, anyhow::Error> {
        self.blob_storage
            .with("blob_oplog", "read")
            .get_raw(self.namespace(), path)
            .await
    }

    /// The entries of the chunk `first..=last` at `path`, or `None` when its object is gone, as
    /// after a concurrent trim.
    async fn load_chunk(
        &self,
        first: OplogIndex,
        last: OplogIndex,
        path: &Path,
    ) -> Result<Option<Vec<(OplogIndex, OplogEntry)>>, OplogReadError> {
        let source = OplogReadSource::Archive(self.level);
        // The bytes are fetched first and decoded apart, so that a failed storage call is
        // classified by the storage and a container that does not decode is corrupt data.
        let Some(bytes) = self.fetch(path).await.map_err(|error| {
            OplogReadError::of_archive(
                source,
                OplogArchiveError::of_blob(
                    &error,
                    format!(
                        "failed to read compressed oplog for worker {} in blob storage: {error}",
                        self.owned_agent_id
                    ),
                ),
            )
        })?
        else {
            return Ok(None);
        };
        let chunk: CompressedOplogChunk = golem_common::serialization::decode(&bytes).map_err(|error| {
            OplogReadError::corruption(
                source,
                format!(
                    "failed to decode the compressed oplog chunk ending at {last} in blob storage: {error}"
                ),
            )
        })?;
        if chunk.count != last.as_u64() - first.as_u64() + 1 {
            return Err(OplogReadError::corruption(
                source,
                format!(
                    "compressed oplog chunk {first}..={last} holds {} entries",
                    chunk.count
                ),
            ));
        }
        chunk.decode(source, last).map(Some)
    }

    /// Retires this writer's own reservation, so its replacement cannot land later. Answers
    /// whether the key held the reservation; `false` means the chunk landed or the key is gone.
    async fn retire(&self, path: &Path, validator: &str) -> Result<bool, anyhow::Error> {
        let retired = self
            .blob_storage
            .replace_archive_chunk_reservation(
                &self.namespace(),
                path,
                validator,
                discovery::RETIRED_RESERVATION,
            )
            .await?;
        if retired {
            self.delete_objects(vec![path.to_path_buf()]).await;
        }
        Ok(retired)
    }

    /// Deletes objects that are not part of the archive. Best effort: listings ignore a retired
    /// reservation, and the agent's delete removes whatever is left.
    async fn delete_objects(&self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        if let Err(error) = self
            .blob_storage
            .with("blob_oplog", "delete_objects")
            .delete_many(self.namespace(), &paths)
            .await
        {
            warn!(
                agent_id = %self.owned_agent_id,
                error = %error,
                "Failed to delete blob oplog objects"
            );
        }
    }

    /// Publishes one chunk at a fresh key: reserves the key, checks the epoch, then replaces the
    /// reservation. An answer that does not tell whether the replacement landed is settled by
    /// reading the key back, before the append reports anything.
    async fn publish(
        &self,
        first: OplogIndex,
        last: OplogIndex,
        bytes: &[u8],
    ) -> Result<(), OplogError> {
        let key = PathBuf::from(discovery::chunk_key(&self.directory, first, last));
        // One request: a repeat at the same key could restore a reservation that a new owner
        // has already settled. A failure abandons the key, which settlement retires later.
        let validator = self
            .blob_storage
            .reserve_archive_chunk_once(&self.namespace(), &key, b"")
            .await
            .map_err(|error| self.maintenance("reserve", error))?;
        if let Err(error) = self.fence.assert_epoch().await {
            if let Err(retire_error) = self.retire(&key, &validator).await {
                warn!(
                    agent_id = %self.owned_agent_id,
                    error = %retire_error,
                    "Failed to retire a blob oplog reservation after its epoch check failed"
                );
            }
            return Err(error);
        }
        let replaced = self
            .blob_storage
            .replace_archive_chunk_reservation(&self.namespace(), &key, &validator, bytes)
            .await;
        match replaced {
            Ok(true) => Ok(()),
            // Only a writer that recorded a newer epoch, or the agent's delete, removes a
            // reservation. The fence tells which.
            Ok(false) => match self.fence.assert_epoch().await {
                Err(error) => Err(error),
                Ok(()) => Err(self.maintenance(
                    "publish",
                    "its reservation was removed before the chunk landed",
                )),
            },
            Err(error) => self.reconcile(&key, &validator, bytes, error).await,
        }
    }

    /// Settles a replacement whose answer was lost: the chunk landed, or the reservation is
    /// retired so that the replacement cannot land later.
    async fn reconcile(
        &self,
        key: &Path,
        validator: &str,
        bytes: &[u8],
        replace_error: anyhow::Error,
    ) -> Result<(), OplogError> {
        let landed = |found: Option<Vec<u8>>| found.as_deref() == Some(bytes);
        let found = self
            .fetch(key)
            .await
            .map_err(|error| self.maintenance("reconcile", format!("{replace_error}; {error}")))?;
        if landed(found) {
            return Ok(());
        }
        let retired = self
            .retire(key, validator)
            .await
            .map_err(|error| self.maintenance("reconcile", format!("{replace_error}; {error}")))?;
        if !retired {
            let found = self.fetch(key).await.map_err(|error| {
                self.maintenance("reconcile", format!("{replace_error}; {error}"))
            })?;
            if landed(found) {
                return Ok(());
            }
        }
        Err(self.maintenance("publish", replace_error))
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl OplogArchive for BlobOplogArchive {
    /// Every entry of `idx..idx + n` that a published chunk holds. Chunks of the same oplog that
    /// cover the same index hold the same entry, so the first one read is kept.
    async fn read_source(
        &self,
        idx: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, OplogReadError> {
        if n == 0 {
            return Ok(BTreeMap::new());
        }
        let end = OplogIndex::from_u64(idx.as_u64().saturating_add(n - 1));
        let chunks = discovery::list_chunks(
            self.blob_storage.as_ref(),
            &self.namespace(),
            &self.directory,
            "read",
            |first, last| first <= end && last >= idx,
        )
        .await
        .map_err(|error| OplogReadError::of_archive(OplogReadSource::Archive(self.level), error))?;
        self.read_chunks(chunks, idx, n).await
    }

    /// Publishes each sub-chunk as its own object. The level holds what a listing finds, so a
    /// published chunk is part of the oplog at once.
    async fn append(&self, chunk: &[(OplogIndex, OplogEntry)]) -> Result<u64, OplogError> {
        if chunk.is_empty() {
            return Ok(0);
        }
        self.fence.refuse_if_fenced()?;

        // `Create` goes alone into its own chunk, the anchor that a writable open pins and a
        // delete retires.
        let (anchor, rest) = if chunk[0].0 == OplogIndex::INITIAL {
            chunk.split_at(1)
        } else {
            chunk.split_at(0)
        };
        let mut total_bytes = 0u64;
        for sub_chunk in std::iter::once(anchor)
            .filter(|anchor| !anchor.is_empty())
            .chain(rest.chunks(BlobOplogArchiveService::MAX_CHUNK_SIZE))
        {
            let first = sub_chunk.first().unwrap().0;
            let last = sub_chunk.last().unwrap().0;
            let entries: Vec<OplogEntry> =
                sub_chunk.iter().map(|(_, entry)| entry.clone()).collect();
            let compressed_chunk = CompressedOplogChunk::compress(entries).map_err(|error| {
                OplogError::Maintenance(format!("failed to compress oplog chunk: {error}"))
            })?;
            let bytes = golem_common::serialization::serialize(&compressed_chunk)
                .map_err(|error| self.maintenance("encode", error))?;
            self.publish(first, last, &bytes).await?;
            total_bytes += compressed_chunk.compressed_data.len() as u64;
        }
        Ok(total_bytes)
    }

    /// A chunk needs no claim. The delete of the agent aborts its transfer and awaits it before it
    /// touches storage, and an open of the agent created again waits for the old handle's close,
    /// so no publication of the deleted incarnation starts after the delete. A request already on
    /// its way can land late, in the deleted incarnation's directory: a replacement finds its
    /// reservation removed with the directory, and a reservation is a zero-byte object that
    /// listings ignore. No writer settles that directory again, so such a reservation stays as
    /// an orphan object, at most one for each upload that the delete stopped.
    async fn append_claimed(
        &self,
        chunk: &[(OplogIndex, OplogEntry)],
        _claim: &ArchiveClaim,
    ) -> Result<u64, OplogError> {
        self.append(chunk).await
    }

    async fn verify_persisted(
        &self,
        entries: &[(OplogIndex, OplogEntry)],
    ) -> OplogArchiveResult<()> {
        let Some((start, _)) = entries.first() else {
            return Ok(());
        };
        let uncached = Self::opened(
            self.owned_agent_id.clone(),
            self.agent_mode,
            self.directory.clone(),
            self.blob_storage.clone(),
            self.indexed_storage.clone(),
            self.level,
            self.retry_config.clone(),
            None,
        )
        .await?;
        let actual = uncached
            .read_source(*start, entries.len() as u64)
            .await
            .map_err(OplogArchiveError::from)?;
        verify_persisted_entries(OplogReadSource::Archive(self.level), entries, actual)
            .map_err(OplogArchiveError::from)
    }

    async fn current_oplog_index(&self) -> OplogArchiveResult<OplogIndex> {
        discovery::last_index(
            self.blob_storage.as_ref(),
            &self.namespace(),
            &self.directory,
        )
        .await
    }

    /// Checks the epoch, then deletes every chunk that holds only entries up to
    /// `last_dropped_id`. A chunk that also holds later entries stays.
    async fn drop_prefix(&self, last_dropped_id: OplogIndex) -> Result<u64, OplogError> {
        self.fence.assert_epoch().await?;
        let dropped = discovery::list_chunks(
            self.blob_storage.as_ref(),
            &self.namespace(),
            &self.directory,
            "drop_prefix",
            |_, last| last <= last_dropped_id,
        )
        .await
        .map_err(|error| OplogError::Maintenance(error.to_string()))?;
        let count = dropped.len() as u64;
        let paths = dropped
            .into_iter()
            .map(|(_, _, path)| path.into_path_buf())
            .collect::<Vec<_>>();
        if !paths.is_empty() {
            self.blob_storage
                .with("blob_oplog", "drop_prefix")
                .delete_many(self.namespace(), &paths)
                .await
                .map_err(|error| self.maintenance("drop", error))?;
        }
        *self.cache.lock().unwrap() = EvictingCacheMap::new();
        Ok(count)
    }

    /// A trim deletes chunks by their keys, which hold a fresh UUID per publication, so a late
    /// trim of the deleted incarnation never deletes a chunk of the agent created again.
    async fn drop_prefix_claimed(
        &self,
        last_dropped_id: OplogIndex,
        _claim: &ArchiveClaim,
    ) -> Result<u64, OplogError> {
        self.drop_prefix(last_dropped_id).await
    }

    async fn length(&self) -> OplogArchiveResult<u64> {
        Ok(discovery::list_chunks(
            self.blob_storage.as_ref(),
            &self.namespace(),
            &self.directory,
            "length",
            |_, _| true,
        )
        .await?
        .len() as u64)
    }

    async fn get_last_index(&self) -> OplogArchiveResult<OplogIndex> {
        self.current_oplog_index().await
    }

    fn fence(&self) -> Option<OplogFence> {
        self.fence.fence()
    }

    /// Stores `retention` next to the chunks, where [`BlobOplogArchiveService::released_retention`]
    /// reads it, after it confirmed that the level's epoch record still holds this handle's epoch.
    /// A handle without an epoch holds no released oplog. Without a record the key is removed:
    /// the open of a released agent stores its record in the key-value storage again, so a key
    /// that the release finds without a record is a stale one, such as the record of an earlier
    /// incarnation that a stopped delete left, and the agent would read it as its own.
    async fn keep_released_retention(
        &self,
        retention: Option<OplogRetention>,
    ) -> Result<bool, OplogError> {
        if self.fence.shard_epoch().is_none() {
            return Ok(false);
        }
        self.fence.assert_epoch().await?;
        let key = discovery::retention_key(&self.directory);
        match retention {
            Some(retention) => {
                let encoded = golem_common::serialization::serialize(&retention)
                    .map_err(|error| self.maintenance("encode the retention of", error))?;
                self.blob_storage
                    .with("blob_oplog", "write_retention")
                    .put_raw(self.namespace(), Path::new(&key), &encoded)
                    .await
                    .map_err(|error| self.maintenance("write the retention of", error))?;
            }
            None => self
                .blob_storage
                .with("blob_oplog", "remove_retention")
                .delete(self.namespace(), Path::new(&key))
                .await
                .map_err(|error| self.maintenance("remove the retention of", error))?,
        }
        Ok(true)
    }

    async fn release_rows(&self) -> Result<(), OplogError> {
        self.fence.release().await
    }
}

#[cfg(test)]
mod tests;

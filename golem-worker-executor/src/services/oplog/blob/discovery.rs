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

//! Finds the chunks of a blob archive level from the names and sizes a listing gives. Each
//! incarnation of an agent has a directory of its own, `{agent}/{fingerprint}`, so the cleanup of
//! one incarnation never touches the objects of another one with the same agent ID. A chunk is the
//! object `{agent}/{fingerprint}/chunk-{first}-{last}-{uuid}`, which holds the entries
//! `first..=last`. A listing never reads an object's bytes: a reservation has zero bytes and a
//! retired reservation has [`RETIRED_RESERVATION`], and every encoded chunk is larger than both.
//! The directory also holds the retention record of a released oplog at [`retention_key`], which
//! is not a chunk.

use super::BlobOplogArchiveService;
use crate::services::oplog::multilayer::{OplogArchiveError, OplogArchiveResult};
use crate::services::oplog::{ScanPage, decode_scan_cursor, next_scan_cursor};
use crate::storage::indexed::ScanResume;
use golem_common::model::agent::AgentMode;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::OplogIndex;
use golem_common::model::type_id::TypeId;
use golem_common::model::{AgentFingerprint, AgentId, OwnedAgentId, ScanCursor};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::storage::blob::{
    BlobListCursor, BlobStorage, BlobStorageLabelledApi, BlobStorageNamespace, ListedBlob,
    agent_path_segment, join_blob_key, normalized_blob_path_text,
};
use std::collections::BTreeMap;
use std::ops::{ControlFlow, RangeInclusive};
use std::path::{Path, PathBuf};
use tracing::warn;
use uuid::Uuid;

const MAX_PAGE_KEYS: u32 = 1000;

/// What a writer that settles a reservation replaces it with. The replacement changes the key's
/// validator, so the replacement of the reservation's writer can no longer land.
pub const RETIRED_RESERVATION: &[u8] = b"r";

/// The directory of one incarnation of the agent in a level.
pub fn incarnation_directory(agent: &AgentId, fingerprint: AgentFingerprint) -> String {
    join_blob_key(
        &agent_path_segment(agent),
        &fingerprint.0.simple().to_string(),
    )
}

/// The key of the retention record that a release of the incarnation's oplog rows left. Its name
/// is not a chunk name, so the listings of the archive pass over it.
pub fn retention_key(directory: &str) -> String {
    join_blob_key(directory, "retention")
}

/// The key of the record that a delete of the incarnation writes before it retires the
/// incarnation's `Create` chunk. Its name is not a chunk name, so the listings of the archive
/// pass over it. The removal of debris before a create removes only directories that hold it.
pub fn deletion_key(directory: &str) -> String {
    join_blob_key(directory, DELETION_RECORD)
}

const DELETION_RECORD: &str = "deleted";

/// Every object in the incarnation's directory except its deletion record ([`deletion_key`]):
/// what a delete removes before it removes the record, so a delete that stops part way still
/// leaves the record that lets a later removal of debris finish it.
pub async fn objects_before_deletion_record(
    storage: &dyn BlobStorage,
    namespace: &BlobStorageNamespace,
    directory: &str,
) -> OplogArchiveResult<Vec<PathBuf>> {
    let mut objects = Vec::new();
    visit_blobs(
        storage,
        namespace,
        directory,
        "delete",
        MAX_PAGE_KEYS,
        |blob| {
            if blob
                .path
                .file_name()
                .is_none_or(|name| name != DELETION_RECORD)
            {
                objects.push(blob.path.to_path_buf());
            }
            ControlFlow::Continue(())
        },
    )
    .await?;
    Ok(objects)
}

/// A fresh key in the incarnation's directory for a chunk holding the entries `first..=last`.
pub fn chunk_key(directory: &str, first: OplogIndex, last: OplogIndex) -> String {
    join_blob_key(
        directory,
        &format!(
            "chunk-{}-{}-{}",
            first.as_u64(),
            last.as_u64(),
            Uuid::new_v4()
        ),
    )
}

fn parse_index(text: &str) -> Option<u64> {
    if matches!(text.as_bytes().first(), Some(b'1'..=b'9')) {
        text.parse().ok()
    } else {
        None
    }
}

/// The incarnation directory and the index range of a listed chunk key, whatever the object
/// holds.
fn chunk_name(blob: &ListedBlob) -> Option<(&str, OplogIndex, OplogIndex)> {
    let (directory, name) = blob.path.to_str()?.rsplit_once('/')?;
    let (first, rest) = name.strip_prefix("chunk-")?.split_once('-')?;
    let (last, uuid) = rest.split_once('-')?;
    let first = parse_index(first)?;
    let last = parse_index(last)?;
    if last.checked_sub(first)? >= BlobOplogArchiveService::MAX_CHUNK_SIZE as u64 {
        return None;
    }
    let id = Uuid::parse_str(uuid).ok()?;
    if id.hyphenated().encode_lower(&mut Uuid::encode_buffer()) != uuid {
        return None;
    }
    Some((
        directory,
        OplogIndex::from_u64(first),
        OplogIndex::from_u64(last),
    ))
}

/// A listed object that is a published chunk: neither a reservation nor a retired one.
fn listed_chunk(blob: &ListedBlob) -> Option<(&str, OplogIndex, OplogIndex)> {
    if blob.size <= RETIRED_RESERVATION.len() as u64 {
        return None;
    }
    chunk_name(blob)
}

/// Visits every object below `directory`, page by page, until `visit` breaks. Answers whether
/// it broke.
async fn visit_blobs(
    storage: &dyn BlobStorage,
    namespace: &BlobStorageNamespace,
    directory: &str,
    operation: &'static str,
    page_keys: u32,
    mut visit: impl FnMut(ListedBlob) -> ControlFlow<()>,
) -> OplogArchiveResult<bool> {
    let mut after = None;
    loop {
        let page = storage
            .with("blob_oplog", operation)
            .list_page(
                namespace.clone(),
                Path::new(directory),
                after.as_ref(),
                page_keys,
            )
            .await
            .map_err(|error| {
                OplogArchiveError::of_blob(
                    &error,
                    format!("failed to list the blob oplog chunks of {directory}: {error}"),
                )
            })?;
        for blob in page.blobs {
            if visit(blob).is_break() {
                return Ok(true);
            }
        }
        after = page.next_cursor;
        if after.is_none() {
            return Ok(false);
        }
    }
}

/// Visits the published chunks in the incarnation's directory.
async fn visit_chunks(
    storage: &dyn BlobStorage,
    namespace: &BlobStorageNamespace,
    directory: &str,
    operation: &'static str,
    page_keys: u32,
    mut visit: impl FnMut(OplogIndex, OplogIndex, Box<Path>) -> ControlFlow<()>,
) -> OplogArchiveResult<bool> {
    visit_blobs(
        storage,
        namespace,
        directory,
        operation,
        page_keys,
        |blob| match listed_chunk(&blob) {
            Some((parent, first, last)) if parent == directory => {
                visit(first, last, blob.path.clone())
            }
            _ => ControlFlow::Continue(()),
        },
    )
    .await
}

/// Whether any incarnation of the agent has a published chunk in the level.
pub async fn exists(
    storage: &dyn BlobStorage,
    namespace: &BlobStorageNamespace,
    agent_id: &AgentId,
) -> OplogArchiveResult<bool> {
    visit_blobs(
        storage,
        namespace,
        &agent_path_segment(agent_id),
        "exists",
        1,
        |blob| match listed_chunk(&blob) {
            Some(_) => ControlFlow::Break(()),
            None => ControlFlow::Continue(()),
        },
    )
    .await
}

/// What a listing shows of one incarnation directory of the agent.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct IncarnationListing {
    /// The directory holds a published chunk.
    pub published: bool,
    /// The directory holds a published `Create` chunk, the anchor of a live incarnation.
    pub anchored: bool,
    /// The directory holds the record of a delete of its incarnation ([`deletion_key`]).
    pub deleted: bool,
    /// The last index that a published chunk of the directory holds, or `OplogIndex::NONE`.
    pub last: OplogIndex,
    /// The published chunks of the directory that overlap the range the listing was asked for,
    /// in listing order, so a range read of the incarnation needs no second listing. Empty
    /// without a range.
    pub chunks: Vec<(OplogIndex, OplogIndex, Box<Path>)>,
}

/// Every incarnation directory of the agent that holds an object, chunk or not. With `range`,
/// each listing also keeps the published chunks that overlap it.
pub async fn incarnations(
    storage: &dyn BlobStorage,
    namespace: &BlobStorageNamespace,
    agent_id: &AgentId,
    range: Option<RangeInclusive<OplogIndex>>,
) -> OplogArchiveResult<BTreeMap<String, IncarnationListing>> {
    let agent = agent_path_segment(agent_id);
    let mut incarnations = BTreeMap::<String, IncarnationListing>::new();
    visit_blobs(
        storage,
        namespace,
        &agent,
        "incarnations",
        MAX_PAGE_KEYS,
        |blob| {
            let Some(directory) = blob
                .path
                .to_str()
                .and_then(|path| path.rsplit_once('/'))
                .map(|(directory, _)| directory)
                .filter(|directory| {
                    directory
                        .split_once('/')
                        .is_some_and(|(parent, name)| parent == agent && !name.contains('/'))
                })
            else {
                return ControlFlow::Continue(());
            };
            let listing = incarnations.entry(directory.to_string()).or_default();
            listing.deleted |= blob
                .path
                .file_name()
                .is_some_and(|name| name == DELETION_RECORD);
            if let Some((_, first, last)) = listed_chunk(&blob) {
                listing.published = true;
                listing.anchored |= first == OplogIndex::INITIAL && last == OplogIndex::INITIAL;
                listing.last = listing.last.max(last);
                if range
                    .as_ref()
                    .is_some_and(|range| first <= *range.end() && last >= *range.start())
                {
                    listing.chunks.push((first, last, blob.path.clone()));
                }
            }
            ControlFlow::Continue(())
        },
    )
    .await?;
    Ok(incarnations)
}

/// The incarnation directory that a read reads when it does not know the incarnation: the one
/// whose `Create` chunk is published, or the one incarnation that has published chunks. A level
/// where only stopped deletes left chunks without an anchor, in more than one incarnation, has
/// no current incarnation. A writer knows its incarnation and never uses this.
pub fn current_incarnation(
    incarnations: &BTreeMap<String, IncarnationListing>,
    agent_id: &AgentId,
) -> Option<String> {
    let pick = |select: fn(&IncarnationListing) -> bool| {
        let mut selected = incarnations
            .iter()
            .filter(|(_, listing)| select(listing))
            .map(|(directory, _)| directory);
        match (selected.next(), selected.next()) {
            (Some(directory), None) => Some(Some(directory.clone())),
            (Some(_), Some(_)) => Some(None),
            (None, _) => None,
        }
    };
    let found = pick(|listing| listing.anchored)
        .or_else(|| pick(|listing| listing.published))
        .flatten();
    if found.is_none() && incarnations.values().any(|listing| listing.published) {
        warn!(
            agent_id = %agent_id,
            incarnations = ?incarnations.keys().collect::<Vec<_>>(),
            "A blob oplog level holds chunks of more than one incarnation and no single `Create` chunk"
        );
    }
    found
}

/// The published chunks in the incarnation's directory whose index ranges satisfy `select`, in
/// listing order.
pub async fn list_chunks(
    storage: &dyn BlobStorage,
    namespace: &BlobStorageNamespace,
    directory: &str,
    operation: &'static str,
    mut select: impl FnMut(OplogIndex, OplogIndex) -> bool,
) -> OplogArchiveResult<Vec<(OplogIndex, OplogIndex, Box<Path>)>> {
    let mut chunks = Vec::new();
    visit_chunks(
        storage,
        namespace,
        directory,
        operation,
        MAX_PAGE_KEYS,
        |first, last, path| {
            if select(first, last) {
                chunks.push((first, last, path));
            }
            ControlFlow::Continue(())
        },
    )
    .await?;
    Ok(chunks)
}

/// The published chunks in the incarnation's directory that hold the `Create` entry alone: the
/// anchor of the incarnation's existence in this level. A repeated transfer can publish more
/// than one.
pub async fn anchor_chunks(
    storage: &dyn BlobStorage,
    namespace: &BlobStorageNamespace,
    directory: &str,
) -> OplogArchiveResult<Vec<Box<Path>>> {
    Ok(
        list_chunks(storage, namespace, directory, "anchor", |first, last| {
            first == OplogIndex::INITIAL && last == OplogIndex::INITIAL
        })
        .await?
        .into_iter()
        .map(|(_, _, path)| path)
        .collect(),
    )
}

/// The last index any published chunk in the incarnation's directory holds, or
/// `OplogIndex::NONE`.
pub async fn last_index(
    storage: &dyn BlobStorage,
    namespace: &BlobStorageNamespace,
    directory: &str,
) -> OplogArchiveResult<OplogIndex> {
    let mut last_index = OplogIndex::NONE;
    visit_chunks(
        storage,
        namespace,
        directory,
        "last_index",
        MAX_PAGE_KEYS,
        |_, last, _| {
            last_index = last_index.max(last);
            ControlFlow::Continue(())
        },
    )
    .await?;
    Ok(last_index)
}

/// Settles the reservations of earlier writers in the incarnation's directory, for a writer that
/// has just recorded its epoch. A reservation that still holds zero bytes is retired, so the
/// replacement its writer may still send cannot land; a reservation whose chunk landed is a
/// published chunk and stays. Retired reservations are then removed. A writer whose epoch check
/// passed reserved its key before this writer recorded its epoch, so this listing sees the key.
pub async fn settle(
    storage: &dyn BlobStorage,
    namespace: &BlobStorageNamespace,
    directory: &str,
) -> OplogArchiveResult<()> {
    let mut pending = Vec::new();
    visit_blobs(
        storage,
        namespace,
        directory,
        "settle",
        MAX_PAGE_KEYS,
        |blob| {
            if blob.size <= RETIRED_RESERVATION.len() as u64
                && chunk_name(&blob).is_some_and(|(parent, _, _)| parent == directory)
            {
                pending.push(blob);
            }
            ControlFlow::Continue(())
        },
    )
    .await?;
    for blob in pending {
        if blob.size == 0 {
            let retired = storage
                .replace_archive_chunk_reservation(namespace, &blob.path, "", RETIRED_RESERVATION)
                .await
                .map_err(|error| {
                    OplogArchiveError::of_blob(
                        &error,
                        format!(
                            "failed to settle the blob oplog reservation {}: {error}",
                            blob.path.display()
                        ),
                    )
                })?;
            if !retired {
                continue;
            }
        }
        if let Err(error) = storage
            .with("blob_oplog", "settle")
            .delete(namespace.clone(), &blob.path)
            .await
        {
            warn!(
                directory = %directory,
                error = %error,
                "Failed to remove a retired blob oplog reservation; listings ignore it"
            );
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn scan_for_type(
    storage: &dyn BlobStorage,
    level: usize,
    environment_id: &EnvironmentId,
    type_id: TypeId,
    modes: Option<AgentMode>,
    cursor: ScanCursor,
    count: u64,
) -> Result<ScanPage, WorkerExecutorError> {
    if count == 0 {
        return Err(WorkerExecutorError::invalid_request(
            "Blob oplog scan count must be positive",
        ));
    }
    let state = decode_scan_cursor(&cursor, modes)?;
    let mut after = match &state.resume {
        Some(ScanResume::Marker(key)) => Some(
            BlobListCursor::from_blob_path(Path::new(key)).map_err(|error| {
                WorkerExecutorError::invalid_request(format!("Invalid blob oplog marker: {error}"))
            })?,
        ),
        Some(ScanResume::Cursor(_)) => {
            return Err(WorkerExecutorError::invalid_request(
                "Blob oplog scan cursor must contain a key marker",
            ));
        }
        None => None,
    };
    let namespace = BlobStorageNamespace::CompressedOplog {
        environment_id: *environment_id,
        type_tag: type_id.get(),
        agent_mode: state.mode,
        level,
    };
    let page_keys = count.min(u64::from(MAX_PAGE_KEYS)) as u32;
    // The scan charges every key that the listing gave, not one key for each agent. A page of
    // only directory markers counts as one key, because it still costs a request.
    let mut examined_keys = 0u64;
    let page = loop {
        let page = storage
            .with("blob_oplog", "scan")
            .list_page(namespace.clone(), Path::new(""), after.as_ref(), page_keys)
            .await
            .map_err(|error| {
                match OplogArchiveError::of_blob(
                    &error,
                    format!("Failed to scan blob oplog chunks: {error}"),
                ) {
                    OplogArchiveError::Unavailable(details) => {
                        WorkerExecutorError::recovery_required(details)
                    }
                    error => WorkerExecutorError::runtime(error.to_string()),
                }
            })?;
        examined_keys += page.blobs.len().max(1) as u64;
        // A page can hold only directory markers. Keep its cursor until a page gives a blob key
        // to record, or the storage reports the end.
        if !page.blobs.is_empty() || page.next_cursor.is_none() {
            break page;
        }
        after = page.next_cursor;
    };

    let mut agents = Vec::new();
    let mut last_segment = None;
    for blob in &page.blobs {
        if let Some((directory, _, _)) = listed_chunk(blob)
            && let Some((segment, _)) = directory.split_once('/')
            && last_segment != Some(segment)
            && let Ok(agent_id) = segment.parse::<AgentId>()
            && agent_id.type_tag() == type_id.get()
            && agent_path_segment(&agent_id) == segment
        {
            agents.push(OwnedAgentId::new(*environment_id, &agent_id));
            last_segment = Some(segment);
        }
    }

    let resume = if page.next_cursor.is_some()
        && let Some(last) = page.blobs.last()
    {
        let last_key = normalized_blob_path_text(&last.path).map_err(|error| {
            WorkerExecutorError::runtime(format!("Invalid listed blob oplog path: {error}"))
        })?;
        // Every object of an agent starts with `{agent}/`. The marker `{agent}0`, `0` being the
        // byte after `/`, seeks past all of them without passing another agent's directory.
        let marker = match last_segment {
            Some(agent) => last_key.max(format!("{agent}0")),
            None => last_key,
        };
        Some(ScanResume::Marker(marker))
    } else {
        None
    };
    Ok(ScanPage {
        cursor: next_scan_cursor(state, modes, resume)?,
        agent_ids: agents,
        examined_keys,
    })
}

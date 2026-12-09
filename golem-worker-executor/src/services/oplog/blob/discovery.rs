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

//! Finds the chunks of a blob archive level from the names and sizes a listing gives. A chunk is
//! the object `{agent}/chunk-{first}-{last}-{uuid}`, which holds the entries `first..=last`. A
//! listing never reads an object's bytes: a reservation has zero bytes and a retired reservation
//! has [`RETIRED_RESERVATION`], and every encoded chunk is larger than both. The directory also
//! holds the retention record of a released oplog at [`retention_key`], which is not a chunk.

use super::BlobOplogArchiveService;
use crate::services::oplog::multilayer::{OplogArchiveError, OplogArchiveResult};
use crate::services::oplog::{ScanPage, decode_scan_cursor, next_scan_cursor};
use crate::storage::indexed::ScanResume;
use golem_common::model::agent::AgentMode;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::OplogIndex;
use golem_common::model::type_id::TypeId;
use golem_common::model::{AgentId, OwnedAgentId, ScanCursor};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::storage::blob::{
    BlobListCursor, BlobStorage, BlobStorageLabelledApi, BlobStorageNamespace, ListedBlob,
    agent_path_segment, join_blob_key, normalized_blob_path_text,
};
use std::ops::ControlFlow;
use std::path::Path;
use tracing::warn;
use uuid::Uuid;

const MAX_PAGE_KEYS: u32 = 1000;

/// What a writer that settles a reservation replaces it with. The replacement changes the key's
/// validator, so the replacement of the reservation's writer can no longer land.
pub const RETIRED_RESERVATION: &[u8] = b"r";

/// The key of the retention record that a release of the agent's oplog rows left. Its name is
/// not a chunk name, so the listings of the archive pass over it.
pub fn retention_key(agent: &AgentId) -> String {
    join_blob_key(&agent_path_segment(agent), "retention")
}

/// A fresh key for a chunk holding the entries `first..=last`.
pub fn chunk_key(agent: &AgentId, first: OplogIndex, last: OplogIndex) -> String {
    join_blob_key(
        &agent_path_segment(agent),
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

/// The agent directory and the index range of a listed chunk key, whatever the object holds.
fn chunk_name(blob: &ListedBlob) -> Option<(&str, OplogIndex, OplogIndex)> {
    let (agent, name) = blob.path.to_str()?.split_once('/')?;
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
        agent,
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

/// Visits every object below the agent's directory, page by page, until `visit` breaks.
/// Answers whether it broke.
async fn visit_agent_blobs(
    storage: &dyn BlobStorage,
    namespace: &BlobStorageNamespace,
    agent_id: &AgentId,
    operation: &'static str,
    page_keys: u32,
    mut visit: impl FnMut(ListedBlob) -> ControlFlow<()>,
) -> OplogArchiveResult<bool> {
    let directory = agent_path_segment(agent_id);
    let mut after = None;
    loop {
        let page = storage
            .with("blob_oplog", operation)
            .list_page(
                namespace.clone(),
                Path::new(&directory),
                after.as_ref(),
                page_keys,
            )
            .await
            .map_err(|error| {
                OplogArchiveError::of_blob(
                    &error,
                    format!("failed to list the blob oplog chunks of {agent_id}: {error}"),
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

/// Every object below the agent's directory, whatever it holds.
pub async fn agent_objects(
    storage: &dyn BlobStorage,
    namespace: &BlobStorageNamespace,
    agent_id: &AgentId,
) -> OplogArchiveResult<Vec<std::path::PathBuf>> {
    let mut objects = Vec::new();
    visit_agent_blobs(
        storage,
        namespace,
        agent_id,
        "list_objects",
        MAX_PAGE_KEYS,
        |blob| {
            objects.push(blob.path.to_path_buf());
            ControlFlow::Continue(())
        },
    )
    .await?;
    Ok(objects)
}

/// Visits the published chunks of the agent.
async fn visit_agent_chunks(
    storage: &dyn BlobStorage,
    namespace: &BlobStorageNamespace,
    agent_id: &AgentId,
    operation: &'static str,
    page_keys: u32,
    mut visit: impl FnMut(OplogIndex, OplogIndex, Box<Path>) -> ControlFlow<()>,
) -> OplogArchiveResult<bool> {
    let directory = agent_path_segment(agent_id);
    visit_agent_blobs(
        storage,
        namespace,
        agent_id,
        operation,
        page_keys,
        |blob| match listed_chunk(&blob) {
            Some((agent, first, last)) if agent == directory => {
                visit(first, last, blob.path.clone())
            }
            _ => ControlFlow::Continue(()),
        },
    )
    .await
}

pub async fn exists(
    storage: &dyn BlobStorage,
    namespace: &BlobStorageNamespace,
    agent_id: &AgentId,
) -> OplogArchiveResult<bool> {
    visit_agent_chunks(storage, namespace, agent_id, "exists", 1, |_, _, _| {
        ControlFlow::Break(())
    })
    .await
}

/// The published chunks whose index ranges satisfy `select`, in listing order.
pub async fn list_chunks(
    storage: &dyn BlobStorage,
    namespace: &BlobStorageNamespace,
    agent_id: &AgentId,
    operation: &'static str,
    mut select: impl FnMut(OplogIndex, OplogIndex) -> bool,
) -> OplogArchiveResult<Vec<(OplogIndex, OplogIndex, Box<Path>)>> {
    let mut chunks = Vec::new();
    visit_agent_chunks(
        storage,
        namespace,
        agent_id,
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

/// The published chunks that hold the `Create` entry alone: the anchor of the agent's existence
/// in this level. A repeated transfer can publish more than one.
pub async fn anchor_chunks(
    storage: &dyn BlobStorage,
    namespace: &BlobStorageNamespace,
    agent_id: &AgentId,
) -> OplogArchiveResult<Vec<Box<Path>>> {
    Ok(
        list_chunks(storage, namespace, agent_id, "anchor", |first, last| {
            first == OplogIndex::INITIAL && last == OplogIndex::INITIAL
        })
        .await?
        .into_iter()
        .map(|(_, _, path)| path)
        .collect(),
    )
}

/// The last index any published chunk of the agent holds, or `OplogIndex::NONE`.
pub async fn last_index(
    storage: &dyn BlobStorage,
    namespace: &BlobStorageNamespace,
    agent_id: &AgentId,
) -> OplogArchiveResult<OplogIndex> {
    let mut last_index = OplogIndex::NONE;
    visit_agent_chunks(
        storage,
        namespace,
        agent_id,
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

/// Settles the reservations of earlier writers of the agent, for a writer that has just recorded
/// its epoch. A reservation that still holds zero bytes is retired, so the replacement its writer
/// may still send cannot land; a reservation whose chunk landed is a published chunk and stays.
/// Retired reservations are then removed. A writer whose epoch check passed reserved its key
/// before this writer recorded its epoch, so this listing sees the key.
pub async fn settle(
    storage: &dyn BlobStorage,
    namespace: &BlobStorageNamespace,
    agent_id: &AgentId,
) -> OplogArchiveResult<()> {
    let mut pending = Vec::new();
    visit_agent_blobs(
        storage,
        namespace,
        agent_id,
        "settle",
        MAX_PAGE_KEYS,
        |blob| {
            if blob.size <= RETIRED_RESERVATION.len() as u64 && chunk_name(&blob).is_some() {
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
                            "failed to settle the blob oplog reservation {} of {agent_id}: {error}",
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
                agent_id = %agent_id,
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
        if let Some((segment, _, _)) = listed_chunk(blob)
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

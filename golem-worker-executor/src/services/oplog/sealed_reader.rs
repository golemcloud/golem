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

use super::blob::{BlobChunkReader, ChunkManifest};
use super::reader::{OplogRead, OplogReadError, OplogReadSource, checked_range_end};
use super::seal::SealRecord;
use golem_common::model::OwnedAgentId;
use golem_common::model::oplog::{OplogEntry, OplogIndex};
use golem_service_base::storage::blob::BlobStorage;
use std::collections::BTreeMap;

mod handle;
pub(crate) use handle::SealedOplog;

/// Reads the physically present suffix ending at the requested end. A range beyond the end of
/// history has no such suffix. The exact reader still validates every entry inside the suffix.
pub(crate) async fn read_sealed_source(
    storage: &dyn BlobStorage,
    owned_agent_id: &OwnedAgentId,
    record: &SealRecord,
    start: OplogIndex,
    count: u64,
) -> Result<BTreeMap<OplogIndex, OplogEntry>, OplogReadError> {
    let Some(end) = checked_range_end(start, count)? else {
        return Ok(BTreeMap::new());
    };
    if end > record.metadata.last_known_status.oplog_idx {
        return Ok(BTreeMap::new());
    }
    let mut first = None;
    for (&level, manifest) in &record.manifest {
        if let Some((&last, chunk)) = manifest.first_key_value() {
            let beginning = chunk
                .count
                .checked_sub(1)
                .and_then(|span| last.as_u64().checked_sub(span))
                .map(OplogIndex::from_u64)
                .ok_or_else(|| {
                    OplogReadError::corruption(
                        OplogReadSource::Archive(level),
                        "invalid sealed chunk range",
                    )
                })?;
            first = Some(first.map_or(beginning, |first: OplogIndex| first.min(beginning)));
        }
    }
    let Some(first) = first else {
        return Ok(BTreeMap::new());
    };
    let start = start.max(first);
    if start > end {
        return Ok(BTreeMap::new());
    }
    read_sealed(
        storage,
        owned_agent_id,
        record,
        start,
        end.as_u64() - start.as_u64() + 1,
    )
    .await
}

/// Reads a frozen manifest without opening an indexed stream or recording an epoch. The exact
/// range merger is the same one used for resident multi-layer oplogs.
pub(crate) async fn read_sealed(
    storage: &dyn BlobStorage,
    owned_agent_id: &OwnedAgentId,
    record: &SealRecord,
    start: OplogIndex,
    count: u64,
) -> Result<BTreeMap<OplogIndex, OplogEntry>, OplogReadError> {
    let mut read = OplogRead::new(start, count)?;
    for (&level, manifest) in &record.manifest {
        let source = OplogReadSource::Archive(level);
        let chunks = BlobChunkReader {
            storage,
            id: owned_agent_id,
            mode: record.metadata.agent_mode,
            level,
            manifest: ChunkManifest::Frozen(manifest),
        };
        let mut entries = BTreeMap::new();
        if let Some((start, count)) = read.next_range() {
            let mut end = start.range_end(count);
            while let Some(suffix) = chunks.fetch_range(start, end, |_| {}).await? {
                let Some((first, _)) = suffix.first() else {
                    break;
                };
                let first = *first;
                entries.extend(suffix);
                if first == start {
                    break;
                }
                end = first.previous();
            }
        }
        read.add_source(source, entries)?;
    }
    read.finish()
}

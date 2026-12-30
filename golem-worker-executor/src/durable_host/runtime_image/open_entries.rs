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

//! The entries before a runtime image that a start from it still replays: those of the
//! invocations and the durable calls that were in flight.

use crate::durable_host::rdbms::run_again::reads_result_stream;
use crate::services::oplog::{Oplog, UnreadableOplog};
use golem_common::base_model::oplog::RuntimeImageOpenEntries;
use golem_common::model::InvocationId;
use golem_common::model::oplog::{OplogEntry, OplogIndex, SnapshotState};
use golem_common::model::regions::DeletedRegions;
use std::collections::{BTreeMap, BTreeSet};

/// Reads the entries that `open` names, the open entries of the image at `record`, and checks
/// that replay can start from them. The inner error says why it cannot; no start can use such a
/// record.
pub(crate) async fn read(
    oplog: &dyn Oplog,
    record: OplogIndex,
    open: &RuntimeImageOpenEntries,
) -> Result<Result<BTreeMap<OplogIndex, OplogEntry>, String>, UnreadableOplog> {
    let ascending = |indexes: &[OplogIndex]| indexes.windows(2).all(|pair| pair[0] < pair[1]);
    if !ascending(&open.invocations) || !ascending(&open.calls) {
        return Ok(Err(
            "the open entries are not unique and ascending".to_string()
        ));
    }
    let mut entries = BTreeMap::new();
    for index in open.invocations.iter().chain(&open.calls).copied() {
        if index <= OplogIndex::INITIAL || index >= record {
            return Ok(Err(format!(
                "the open entry {index} is not in the history before the image"
            )));
        }
        entries.insert(index, oplog.read(index).await?);
    }
    Ok(check(open, &entries).map(|()| entries))
}

/// The indexes of the open entries of the record at `record`: none for a record that is not a
/// runtime image, and none when they do not read or replay cannot start from them. The restore of
/// the image then finds that replay skips them, and decides about the record.
pub(crate) async fn of_record(oplog: &dyn Oplog, record: OplogIndex) -> Vec<OplogIndex> {
    let open = async {
        let OplogEntry::Snapshot {
            state: SnapshotState::RuntimeImage { open_entries, .. },
            ..
        } = oplog.read(record).await?
        else {
            return Ok(Ok(BTreeMap::new()));
        };
        read(oplog, record, &open_entries).await
    };
    match open.await {
        Ok(Ok(entries)) => entries.into_keys().collect(),
        Ok(Err(reason)) => {
            tracing::warn!(%record, reason, "Replay cannot start from the open entries of an image");
            Vec::new()
        }
        Err(error) => {
            tracing::warn!(%record, %error, "The open entries of an image cannot be read");
            Vec::new()
        }
    }
}

/// The entries from `first` to the end of the oplog that replay sees: those outside `skipped`.
pub(crate) async fn since(
    oplog: &dyn Oplog,
    first: OplogIndex,
    skipped: &DeletedRegions,
) -> Result<BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
    let last = oplog.current_oplog_index().await;
    let count = u64::from(last).saturating_sub(u64::from(first)) + 1;
    let mut entries = oplog.read_exact(first, count).await?;
    entries.retain(|index, _| !skipped.is_in_deleted_region(*index));
    Ok(entries)
}

/// The first entry of a durable call after `through` and before `record`.
pub(crate) async fn late_call(
    oplog: &dyn Oplog,
    through: OplogIndex,
    record: OplogIndex,
) -> Result<Option<OplogIndex>, UnreadableOplog> {
    let first = through.next();
    if first >= record {
        return Ok(None);
    }
    let count = u64::from(record) - u64::from(first);
    Ok(oplog
        .read_exact(first, count)
        .await?
        .into_iter()
        .find(|(_, entry)| {
            matches!(
                entry,
                OplogEntry::Start { .. } | OplogEntry::End { .. } | OplogEntry::Cancelled { .. }
            )
        })
        .map(|(index, _)| index))
}

/// The invocation whose result `entry` recorded at the return of its export. Its
/// `AgentInvocationSettled` follows when its background work ended.
pub(crate) fn result_of(entry: &OplogEntry) -> Option<InvocationId> {
    match entry {
        OplogEntry::AgentInvocationFinished {
            invocation_id,
            awaits_settlement: true,
            ..
        }
        | OplogEntry::AgentInvocationFailed {
            entity_parent_start_index: None,
            invocation_id,
            awaits_settlement: true,
            ..
        } => Some(*invocation_id),
        _ => None,
    }
}

/// Checks that replay can start from the entries that `open` names. `entries` holds at least them.
pub(crate) fn check(
    open: &RuntimeImageOpenEntries,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> Result<(), String> {
    let mut starts = BTreeSet::new();
    // The open invocations whose result is not found.
    let mut running = BTreeSet::new();
    for index in &open.invocations {
        let entry = entries.get(index);
        if let Some(OplogEntry::AgentInvocationStarted { invocation_id, .. }) = entry {
            starts.insert(*index);
            running.insert(*invocation_id);
        } else if !entry
            .and_then(result_of)
            .is_some_and(|invocation| running.remove(&invocation))
        {
            return Err(format!(
                "the open entry {index} is neither the start nor the result of an open invocation"
            ));
        }
    }
    // The terminal of each open call, once it is found.
    let mut calls: BTreeMap<OplogIndex, Option<OplogIndex>> = BTreeMap::new();
    for index in &open.calls {
        match entries.get(index) {
            Some(OplogEntry::Start {
                parent_start_index,
                invocation_id,
                function_name,
                ..
            }) => {
                let owned = match parent_start_index {
                    Some(parent) if !reads_result_stream(function_name) => {
                        calls.contains_key(parent)
                    }
                    _ => invocation_id.is_some_and(|id| starts.contains(&id.anchor)),
                };
                if !owned {
                    return Err(format!(
                        "the open call {index} belongs to no open invocation or call"
                    ));
                }
                calls.insert(*index, None);
            }
            Some(
                OplogEntry::End { start_index, .. } | OplogEntry::Cancelled { start_index, .. },
            ) => match calls.get_mut(start_index) {
                Some(terminal @ None) => *terminal = Some(*index),
                Some(Some(first)) => {
                    return Err(format!(
                        "the open entries {first} and {index} both end the call {start_index}"
                    ));
                }
                None => {
                    return Err(format!(
                        "the open entry {index} ends a call that is not open"
                    ));
                }
            },
            _ => {
                return Err(format!("the open entry {index} belongs to no durable call"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests;

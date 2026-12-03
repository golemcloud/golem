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

use super::*;
use crate::services::oplog::retention::{OplogReadBatch, OplogRetention};

/// Number of oplog entries read per backward-scan window. Sized to match the compressed oplog
/// archive's chunk and cache sizes so that each window generally costs a single chunk decompression.
const BACKWARD_OPLOG_SCAN_WINDOW: u64 = 4096;

/// The inclusive backward-scan window that ends at `end`: at most [`BACKWARD_OPLOG_SCAN_WINDOW`]
/// retained entries. `None` when `end` is below the retained start, which ends the scan.
fn backward_scan_window(retention: OplogRetention, end: OplogIndex) -> Option<OplogReadBatch> {
    retention.range(
        OplogIndex::from_u64(end.as_u64().saturating_sub(BACKWARD_OPLOG_SCAN_WINDOW - 1)),
        end,
    )
}

/// Finds the most recent error of the current invocation (if any) together with its retry point and
/// the surrounding stderr logs. A read of the oplog that fails gives its read error: an unreadable
/// history is not a recorded error and not the absence of one.
///
/// A possible future optimization is to maintain the relevant indices (last error, last invocation
/// start) directly in the [`AgentStatusRecord`] so that no backward oplog scan is needed at all.
pub async fn last_error<T: HasOplogService + HasConfig>(
    this: &T,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    latest_worker_status: &AgentStatusRecord,
) -> Result<Option<LastError>, UnreadableOplog> {
    last_error_with_reader(this, owned_agent_id, agent_mode, latest_worker_status, None).await
}

pub async fn last_error_with_reader<T: HasOplogService + HasConfig>(
    this: &T,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    latest_worker_status: &AgentStatusRecord,
    reader: Option<crate::services::oplog::OplogReadContext<'_>>,
) -> Result<Option<LastError>, UnreadableOplog> {
    // Short-circuit: there is nothing to report unless the worker is currently in an error-bearing
    // state. `last_error` otherwise scans backward to the start of the current invocation, which is
    // unbounded for long-running invocations. A failed/retrying worker always has its error near the
    // tail, and a non-empty `current_retry_state` means an `Error` with a tracked retry policy was
    // recorded since the last invocation boundary; in every other case there is no error to find.
    if !matches!(
        latest_worker_status.status,
        AgentStatus::Failed | AgentStatus::Retrying
    ) && latest_worker_status.current_retry_state.is_empty()
    {
        return Ok(None);
    }

    let service = this.oplog_service();
    let receipt = crate::services::oplog::OplogReadReceipt::default();
    let last_index = match reader {
        Some(reader) => {
            reader
                .get_last_index(service.as_ref(), owned_agent_id, agent_mode)
                .await
        }
        None => {
            service
                .get_last_index_with_receipt(owned_agent_id, agent_mode, &receipt)
                .await
        }
    }?;
    if last_index == OplogIndex::NONE {
        return Ok(None);
    }
    let reader = reader.or_else(|| {
        receipt
            .attempt()
            .map(crate::services::oplog::OplogReadContext::Attempt)
    });
    let retention = read_retention(this, owned_agent_id, agent_mode, reader).await?;

    let mut first_error = None;
    let mut first_retry_from = OplogIndex::NONE;
    let mut last_error_index = last_index;

    // Walk the oplog backward in windows, reading each window in a single bulk range read instead of
    // one entry at a time (the latter thrashes the compressed-archive chunk cache).
    let mut window_end = last_index;
    'scan: while let Some(window) = backward_scan_window(retention, window_end) {
        let entries = read_error_range(
            this,
            owned_agent_id,
            agent_mode,
            window.start,
            window.count,
            reader,
        )
        .await?;

        let mut idx = window_end;
        loop {
            if latest_worker_status
                .deleted_regions
                .is_in_deleted_region(idx)
            {
                // Skip entries in deleted regions without consulting the read range.
            } else {
                match entries.get(&idx) {
                    Some(OplogEntry::RecoverySucceeded { .. }) => {
                        break 'scan;
                    }
                    Some(OplogEntry::AgentInvocationFailed { .. }) => {
                        break 'scan;
                    }
                    Some(OplogEntry::Error {
                        error, retry_from, ..
                    }) => {
                        if first_retry_from == OplogIndex::NONE || first_retry_from == *retry_from {
                            last_error_index = idx;
                            if first_error.is_none() {
                                first_error = Some(error.clone());
                                first_retry_from = *retry_from;
                            }
                        } else {
                            // Found an error entry belonging to another retry point
                            break 'scan;
                        }
                    }
                    Some(entry) if entry.is_hint() => {
                        // Skipping hint entries as they can randomly interleave the error entries (such as incoming invocation requests, etc)
                    }
                    Some(
                        OplogEntry::AgentInvocationStarted { .. }
                        | OplogEntry::AgentInvocationFinished { .. },
                    ) => {
                        // Retry counting never gets across invocation boundaries
                        break 'scan;
                    }
                    Some(_) => {
                        // Skipping non-hint entries as well, but only up to the first error entry that's different, or the beginning
                        // of the last invocation
                    }
                    None => {
                        // This is possible if the oplog has been deleted between the get_last_index and the read call
                        break 'scan;
                    }
                }
            }

            if idx == window.start {
                break;
            }
            idx = idx.previous();
        }

        window_end = window.start.previous();
    }

    Ok(match first_error {
        Some(error) => Some(LastError {
            error,
            stderr: recover_stderr_logs_with_reader(
                this,
                owned_agent_id,
                agent_mode,
                last_error_index,
                reader,
            )
            .await,
            retry_from: first_retry_from,
        }),
        None if !retention.retains(window_end)
            && matches!(
                latest_worker_status.status,
                AgentStatus::Failed | AgentStatus::Retrying
            ) =>
        {
            retention.check_agent_from(&owned_agent_id.agent_id, OplogIndex::INITIAL)?;
            None
        }
        None => None,
    })
}

/// Reads back oplog entries starting from `last_oplog_idx` and collects stderr logs, with a maximum
/// number of entries, and at most until the beginning of the last invocation.
#[cfg(test)]
pub async fn recover_stderr_logs<T: HasOplogService + HasConfig>(
    this: &T,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    last_oplog_idx: OplogIndex,
) -> String {
    recover_stderr_logs_with_reader(this, owned_agent_id, agent_mode, last_oplog_idx, None).await
}

impl crate::services::oplog::OplogReadContext<'_> {
    pub(crate) async fn recover_stderr_logs<T: HasOplogService + HasConfig>(
        self,
        this: &T,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        last_oplog_idx: OplogIndex,
    ) -> String {
        recover_stderr_logs_with_reader(
            this,
            owned_agent_id,
            agent_mode,
            last_oplog_idx,
            Some(self),
        )
        .await
    }
}

async fn read_retention<T: HasOplogService>(
    this: &T,
    id: &OwnedAgentId,
    mode: AgentMode,
    reader: Option<crate::services::oplog::OplogReadContext<'_>>,
) -> Result<OplogRetention, UnreadableOplog> {
    let service = this.oplog_service();
    match reader {
        Some(reader) => reader.retention(service.as_ref(), id, mode).await,
        None => service.retention(id, mode, None).await,
    }
}

async fn read_error_range<T: HasOplogService>(
    this: &T,
    id: &OwnedAgentId,
    mode: AgentMode,
    idx: OplogIndex,
    count: u64,
    reader: Option<crate::services::oplog::OplogReadContext<'_>>,
) -> Result<std::collections::BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
    let service = this.oplog_service();
    match reader {
        Some(reader) => {
            reader
                .read_exact(service.as_ref(), id, mode, idx, count)
                .await
        }
        None => service.read_exact(id, mode, idx, count, None).await,
    }
}

async fn recover_stderr_logs_with_reader<T: HasOplogService + HasConfig>(
    this: &T,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    last_oplog_idx: OplogIndex,
    reader: Option<crate::services::oplog::OplogReadContext<'_>>,
) -> String {
    let max_count = this.config().limits.event_history_size;

    // This might overestimate the size of stderr_entries by the size of current_stderr_entries_batch, but fine as we
    // have at most one pending batch we discard.
    let mut collected_count = 0;
    let mut stderr_entries = Vec::new();
    let mut current_stderr_entries_batch = Vec::new();
    let mut first_seen_invocation = None;

    let Ok(retention) = read_retention(this, owned_agent_id, agent_mode, reader).await else {
        return String::new();
    };

    // Walk the oplog backward in windows, reading each window in a single bulk range read instead of
    // one entry at a time.
    let mut window_end = last_oplog_idx;
    'scan: while let Some(window) = backward_scan_window(retention, window_end) {
        // The stderr is the context of an error, so a window that does not read ends it.
        let Ok(entries) = read_error_range(
            this,
            owned_agent_id,
            agent_mode,
            window.start,
            window.count,
            reader,
        )
        .await
        else {
            break 'scan;
        };

        let mut idx = window_end;
        loop {
            // Because of retries we might have multiple invocation start entries.
            // Read until the first invocation start entry which does not belong to the same invocation (using the trace id)
            match entries.get(&idx) {
                Some(OplogEntry::Log {
                    level,
                    message,
                    context,
                    ..
                }) if (level == &LogLevel::Warn
                    || level == &LogLevel::Error
                    || level == &LogLevel::Critical
                    || level == &LogLevel::Stderr)
                    && collected_count < max_count =>
                {
                    if level == &LogLevel::Stderr {
                        current_stderr_entries_batch.push(message.clone());
                    } else {
                        let line = format!(
                            "[{}] [{}] {}\n",
                            format!("{level:?}").to_uppercase(),
                            context,
                            message
                        );
                        current_stderr_entries_batch.push(line);
                    }
                    collected_count += 1;
                }
                Some(OplogEntry::AgentInvocationStarted {
                    invocation_id: idempotency_key,
                    ..
                }) => match &first_seen_invocation {
                    None => {
                        first_seen_invocation = Some(*idempotency_key);
                        stderr_entries.extend(std::mem::take(&mut current_stderr_entries_batch));
                        if stderr_entries.len() >= max_count {
                            break 'scan;
                        };
                    }
                    Some(expected_idempotency_key)
                        if idempotency_key == expected_idempotency_key =>
                    {
                        stderr_entries.extend(std::mem::take(&mut current_stderr_entries_batch));
                        if stderr_entries.len() >= max_count {
                            break 'scan;
                        };
                    }
                    Some(_) => break 'scan,
                },
                _ => {}
            }

            if idx == window.start {
                break;
            }
            idx = idx.previous();
        }

        window_end = window.start.previous();
    }
    stderr_entries.reverse();
    stderr_entries.join("")
}

#[cfg(test)]
mod tests;

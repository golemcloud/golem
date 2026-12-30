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
pub struct StderrRead(());
use std::collections::VecDeque;

pub(crate) async fn last_error<T: HasOplogService + HasConfig>(
    this: &T,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    latest_worker_status: &AgentStatusRecord,
) -> Result<Option<LastError>, UnreadableOplog> {
    let failed = matches!(
        latest_worker_status.status,
        AgentStatus::Failed | AgentStatus::Retrying
    );
    if !failed && latest_worker_status.current_retry_state.is_empty() {
        return Ok(None);
    }

    let retention = this
        .oplog_service()
        .retention(owned_agent_id, agent_mode)
        .await?;
    let history = &latest_worker_status.history.stderr;
    let Some(last) = history
        .last_error
        .as_ref()
        .filter(|last| retention.retains(last.index))
    else {
        if failed
            && !history
                .error_boundary
                .is_some_and(|index| retention.retains(index))
        {
            retention.check_agent_from(&owned_agent_id.agent_id, OplogIndex::INITIAL)?;
        }
        return Ok(None);
    };
    Ok(Some(LastError {
        error: last.error.clone(),
        retry_from: last.retry_from,
        stderr: recover_stderr_logs(this, owned_agent_id, agent_mode, &last.stderr).await,
    }))
}

/// Read only the log records named by the failure. Diagnostics are best effort.
pub(crate) async fn recover_stderr_logs<T: HasOplogService + HasConfig>(
    this: &T,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    logs: &VecDeque<(OplogIndex, OplogIndex)>,
) -> String {
    if logs.is_empty() {
        return String::new();
    }
    let service = this.oplog_service();
    let Ok(retention) = service.retention(owned_agent_id, agent_mode).await else {
        return String::new();
    };
    let mut lines = Vec::new();
    let mut positions = logs
        .iter()
        .rev()
        .copied()
        .take(this.config().limits.event_history_size)
        .peekable();
    while let Some((start, mut first)) = positions.next() {
        if !retention.retains(start) {
            break;
        }
        let mut count = 1;
        while count < 128
            && positions
                .next_if(|(attempt, index)| *attempt == start && index.next() == first)
                .is_some()
        {
            first = first.previous();
            count += 1;
        }
        let Ok(entries) = service
            .read_exact(
                &StderrRead(()).into(),
                owned_agent_id,
                agent_mode,
                first,
                count,
            )
            .await
        else {
            break;
        };
        for entry in entries.into_values().rev() {
            let OplogEntry::Log {
                level,
                context,
                message,
                ..
            } = entry
            else {
                break;
            };
            lines.push(if level == LogLevel::Stderr {
                message
            } else {
                format!(
                    "[{}] [{context}] {message}\n",
                    format!("{level:?}").to_uppercase()
                )
            });
        }
    }
    lines.reverse();
    lines.concat()
}

#[cfg(test)]
mod tests;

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
use crate::services::oplog::{ScanPage, decode_scan_cursor, next_scan_cursor};
use crate::storage::indexed::ScanResume;
use golem_common::model::ScanCursor;
use golem_common::model::type_id::TypeId;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct SealScanResume {
    after: PathBuf,
    pending: Option<PendingAgent>,
}

#[derive(Serialize, Deserialize)]
struct PendingAgent {
    id: AgentId,
    head: Option<PathBuf>,
}

impl PendingAgent {
    fn listed(self, environment_id: EnvironmentId) -> Option<OwnedAgentId> {
        self.head
            .as_deref()
            .and_then(SealRecordKey::parse)
            .filter(|head| matches!(head.kind, SealRecordKind::Sealed { .. }))
            .map(|_| OwnedAgentId::new(environment_id, &self.id))
    }
}

struct FoldedSealPage {
    agent_ids: Vec<OwnedAgentId>,
    resume: Option<SealScanResume>,
    examined_keys: u64,
    malformed_keys: Vec<PathBuf>,
}

fn fold_seal_page(
    environment_id: EnvironmentId,
    type_id: TypeId,
    page: Vec<BlobPageEntry>,
    max_keys: u32,
    resume: Option<SealScanResume>,
) -> FoldedSealPage {
    let examined_keys = page.len() as u64;
    let full_after = page
        .last()
        .filter(|_| page.len() == max_keys as usize)
        .map(|entry| entry.path.to_path_buf());
    let mut previous = resume.as_ref().map(|resume| resume.after.clone());
    let mut pending = resume.and_then(|resume| resume.pending);
    let mut page_agent = None;
    let mut rewind_after = None;
    let mut agent_ids = Vec::new();
    let mut malformed_keys = Vec::new();
    for entry in page {
        let path = entry.path.to_path_buf();
        let before = previous.replace(path.clone());
        let Some(key) = SealRecordKey::parse(&path) else {
            malformed_keys.push(path);
            continue;
        };
        if !key.agent_id.is_issued() || key.agent_id.type_id() != Some(type_id) {
            continue;
        }
        if page_agent != Some(key.agent_id) {
            if page_agent.is_some() {
                rewind_after = before;
            }
            page_agent = Some(key.agent_id);
        }
        let mut agent = match pending.take() {
            Some(agent) if agent.id == key.agent_id => agent,
            previous_agent => {
                if let Some(id) = previous_agent.and_then(|agent| agent.listed(environment_id)) {
                    agent_ids.push(id);
                }
                PendingAgent {
                    id: key.agent_id,
                    head: None,
                }
            }
        };
        let listed = ListedSealRecord { key, entry };
        let head = agent.head.as_deref().and_then(SealRecordKey::parse);
        if listed.admissible() && head.is_none_or(|head| key > head) {
            agent.head = Some(path);
        }
        pending = Some(agent);
    }
    let resume = if let Some(after) = full_after {
        Some(match rewind_after {
            // Revisit the last agent from its first key so a page never reports a prefix.
            Some(after) => SealScanResume {
                after,
                pending: None,
            },
            // A single agent can occupy many pages. Carry only its highest admissible key.
            None => SealScanResume { after, pending },
        })
    } else {
        if let Some(id) = pending.and_then(|agent| agent.listed(environment_id)) {
            agent_ids.push(id);
        }
        None
    };
    FoldedSealPage {
        agent_ids,
        resume,
        examined_keys,
        malformed_keys,
    }
}

impl SealService {
    pub async fn is_marked(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
    ) -> Result<bool, WorkerExecutorError> {
        let observation = self.observe(id).await?;
        Ok(match mode {
            AgentMode::Durable => observation.durable_marker.is_some(),
            AgentMode::Ephemeral => observation.ephemeral_marker.is_some(),
        })
    }

    pub async fn scan_for_type(
        &self,
        environment_id: &EnvironmentId,
        type_id: TypeId,
        modes: Option<AgentMode>,
        cursor: ScanCursor,
        count: u64,
    ) -> Result<ScanPage, WorkerExecutorError> {
        let state = decode_scan_cursor(&cursor, modes)?;
        let resume = match &state.resume {
            None => None,
            Some(ScanResume::Marker(value)) => {
                let resume: SealScanResume = serde_json::from_str(value).map_err(|_| {
                    WorkerExecutorError::invalid_request("Invalid seal scan resume")
                })?;
                if !resume.after.starts_with("seals")
                    || resume.pending.as_ref().is_some_and(|pending| {
                        pending.id.type_id() != Some(type_id)
                            || pending.head.as_deref().is_some_and(|head| {
                                SealRecordKey::parse(head)
                                    .is_none_or(|head| head.agent_id != pending.id)
                            })
                    })
                {
                    return Err(WorkerExecutorError::invalid_request(
                        "Invalid seal scan resume",
                    ));
                }
                Some(resume)
            }
            Some(ScanResume::Cursor(_)) => {
                return Err(WorkerExecutorError::invalid_request(
                    "Invalid seal scan resume",
                ));
            }
        };
        let after = resume.as_ref().map(|resume| resume.after.as_path());
        let max_keys = count.clamp(1, u64::from(SEAL_RECORD_PAGE_SIZE)) as u32;
        let page = self
            .blobs
            .with("oplog_seal", "scan")
            .list_page(
                BlobStorageNamespace::SealRecords {
                    environment_id: *environment_id,
                    type_tag: type_id.get(),
                    agent_mode: state.mode,
                },
                Path::new("seals"),
                after,
                max_keys,
            )
            .await
            .map_err(|error| OplogArchiveError::of_blob(&error, error.to_string()))?;
        let folded = fold_seal_page(*environment_id, type_id, page, max_keys, resume);
        for path in folded.malformed_keys {
            warn!(path = %path.display(), "Ignoring malformed seal record key");
        }
        let next_resume = folded
            .resume
            .map(|resume| {
                serde_json::to_string(&resume)
                    .map(ScanResume::Marker)
                    .map_err(|error| WorkerExecutorError::runtime(error.to_string()))
            })
            .transpose()?;
        Ok(ScanPage {
            cursor: next_scan_cursor(state, modes, next_resume)?,
            agent_ids: folded.agent_ids,
            examined_keys: folded.examined_keys,
        })
    }
}

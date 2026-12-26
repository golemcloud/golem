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

pub struct IdentityRead(());

impl DefaultWorkerService {
    pub(super) async fn read_agent_identity_in_mode(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
    ) -> Result<Option<ResolvedAgentIdentity>, WorkerExecutorError> {
        let entry = self
            .oplog_service
            .read_source(
                &IdentityRead(()).into(),
                owned_agent_id,
                agent_mode,
                OplogIndex::INITIAL,
                1,
            )
            .await?
            .remove(&OplogIndex::INITIAL);
        match entry {
            None => Ok(None),
            Some(ref create_entry @ OplogEntry::Create { ref parameters, .. })
                if parameters.agent_mode == agent_mode =>
            {
                Ok(Some(ResolvedAgentIdentity {
                    agent_mode,
                    fingerprint: AgentFingerprint(parameters.instance_id),
                    create_entry: create_entry.clone(),
                }))
            }
            Some(OplogEntry::Create { .. }) => Err(WorkerExecutorError::runtime(format!(
                "agent {owned_agent_id} has a Create entry in the wrong oplog namespace"
            ))),
            Some(_) => Err(WorkerExecutorError::runtime(format!(
                "agent {owned_agent_id} has a malformed oplog without an initial Create entry"
            ))),
        }
    }

    pub(super) async fn read_agent_identity_for_deletion(
        &self,
        owned_agent_id: &OwnedAgentId,
        deleting_mode: AgentMode,
    ) -> Result<Option<ResolvedAgentIdentity>, WorkerExecutorError> {
        if let Some(identity) = self
            .read_agent_identity_in_mode(owned_agent_id, deleting_mode)
            .await?
        {
            return Ok(Some(identity));
        }
        let alternate_mode = match deleting_mode {
            AgentMode::Durable => AgentMode::Ephemeral,
            AgentMode::Ephemeral => AgentMode::Durable,
        };
        self.read_agent_identity_in_mode(owned_agent_id, alternate_mode)
            .await
    }
}

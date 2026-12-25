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

//! An owner that supplies the creation records of invocations, and the lookups of the records.

use crate::{TestExecutorOverrides, TestWorkerCtx, TestWorkerExecutor};
use golem_common::base_model::InvocationCreationRecord;
use golem_common::model::entity::EntityInvocationId;
use golem_common::model::{InvocationId, OwnedAgentId};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_worker_executor::worker::{AcceptedInvocation, InvocationAcceptance, Worker};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// Supplies a different creation record each time the executor runs the acceptance hook, and
/// keeps every record it supplied. So a second run for an invocation shows as a second record.
#[derive(Default)]
pub struct CreationRecordSupplier {
    agent_invocations: Mutex<Vec<(InvocationId, InvocationCreationRecord)>>,
    tool_invocations: Mutex<Vec<(EntityInvocationId, InvocationCreationRecord)>>,
}

impl CreationRecordSupplier {
    /// The records supplied for the agent invocation `id`, one per run of the hook.
    pub fn supplied_for(&self, id: &InvocationId) -> Vec<InvocationCreationRecord> {
        self.agent_invocations
            .lock()
            .unwrap()
            .iter()
            .filter(|(accepted, _)| accepted == id)
            .map(|(_, record)| record.clone())
            .collect()
    }

    /// The tool invocations the hook ran for, in order, with their records.
    pub fn tool_invocations(&self) -> Vec<(EntityInvocationId, InvocationCreationRecord)> {
        self.tool_invocations.lock().unwrap().clone()
    }

    pub(crate) fn supply(&self, acceptance: &InvocationAcceptance<'_>) -> InvocationCreationRecord {
        let record = InvocationCreationRecord(Uuid::new_v4().as_bytes().to_vec());
        match &acceptance.invocation {
            AcceptedInvocation::Agent { invocation_id, .. } => self
                .agent_invocations
                .lock()
                .unwrap()
                .push((*invocation_id, record.clone())),
            AcceptedInvocation::Tool(invocation) => self
                .tool_invocations
                .lock()
                .unwrap()
                .push(((*invocation).clone(), record.clone())),
        }
        record
    }
}

impl TestExecutorOverrides {
    /// Makes `supplier` the owner of the creation records, on each start including `restart`.
    pub fn with_creation_records(self, supplier: &Arc<CreationRecordSupplier>) -> Self {
        Self {
            creation_records: Some(supplier.clone()),
            ..self
        }
    }
}

impl TestWorkerExecutor {
    /// Looks up the creation record of an agent invocation, without starting the agent.
    pub async fn invocation_creation_record(
        &self,
        agent: &OwnedAgentId,
        id: &InvocationId,
    ) -> Result<Option<InvocationCreationRecord>, WorkerExecutorError> {
        self.unstarted_worker(agent)
            .await?
            .invocation_creation_record(id)
            .await
    }

    /// Looks up the creation record of a tool invocation of `agent`, without starting the agent.
    pub async fn tool_creation_record(
        &self,
        agent: &OwnedAgentId,
        invocation: &EntityInvocationId,
    ) -> Result<Option<InvocationCreationRecord>, WorkerExecutorError> {
        self.unstarted_worker(agent)
            .await?
            .tool_creation_record(invocation)
            .await
    }

    async fn unstarted_worker(
        &self,
        agent: &OwnedAgentId,
    ) -> Result<Arc<Worker<TestWorkerCtx>>, WorkerExecutorError> {
        let services = self
            .services
            .as_ref()
            .expect("test service graph is captured");
        Worker::get_exact_existing_suspended(services, agent).await
    }
}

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

//! The acceptance of an invocation, and the creation record that its hook supplies.
//!
//! [`on_invocation_accepted`] runs right before the durable write that accepts
//! the invocation, after deduplication, and that write stores the record. The status fold keeps the
//! records, so the lookups here do not start the agent and do not read the oplog.
//!
//! [`on_invocation_accepted`]: crate::workerctx::ExternalOperations::on_invocation_accepted

use super::Worker;
use super::status::request_operation;
use crate::services::All;
use crate::workerctx::WorkerCtx;
use golem_common::base_model::InvocationCreationRecord;
use golem_common::model::caller::Caller;
use golem_common::model::entity::EntityInvocationId;
use golem_common::model::oplog::OplogEntry;
use golem_common::model::{AgentFingerprint, InvocationId, InvocationOperation, OwnedAgentId};
use golem_service_base::error::worker_executor::WorkerExecutorError;

/// A new invocation at its acceptance.
pub struct InvocationAcceptance<'a> {
    /// The agent that runs the invocation.
    pub owned_agent_id: &'a OwnedAgentId,
    pub fingerprint: AgentFingerprint,
    pub invocation: AcceptedInvocation<'a>,
    /// Who started the invocation.
    pub caller: &'a Caller,
}

/// The identity by which the creation record of an accepted invocation is looked up.
pub enum AcceptedInvocation<'a> {
    /// An invocation accepted by a `PendingAgentInvocation` entry, also a scheduled one: see
    /// [`Worker::invocation_creation_record`].
    Agent {
        invocation_id: InvocationId,
        operation: &'a InvocationOperation,
    },
    /// An invocation of a tool, or of a middleware layer of it, that the agent hosts, accepted by
    /// its `Start` entry: see [`Worker::tool_creation_record`].
    Tool(&'a EntityInvocationId),
}

/// Runs the acceptance hook for `entry`, the acceptance entry of an invocation that `caller`
/// started, and stores the record in it. The caller runs this only when it writes `entry` next.
///
/// The executor's own work, a webhook delivery and a manual update are not invocations that a
/// caller can address, so they get no record.
pub(in crate::worker) fn accept_pending_invocation<Ctx: WorkerCtx>(
    deps: &All<Ctx>,
    owned_agent_id: &OwnedAgentId,
    fingerprint: AgentFingerprint,
    caller: Option<&Caller>,
    entry: &mut OplogEntry,
) -> Result<(), WorkerExecutorError> {
    let operation = request_operation(entry).filter(InvocationOperation::is_listed);
    if let OplogEntry::PendingAgentInvocation {
        invocation_id,
        creation_record,
        ..
    } = entry
        && let Some(operation) = &operation
        && let Some(caller) = caller
    {
        *creation_record = Ctx::on_invocation_accepted(
            deps,
            &InvocationAcceptance {
                owned_agent_id,
                fingerprint,
                invocation: AcceptedInvocation::Agent {
                    invocation_id: *invocation_id,
                    operation,
                },
                caller,
            },
        )?
        .map(Box::new);
    }
    Ok(())
}

impl<Ctx: WorkerCtx> Worker<Ctx> {
    /// Runs the acceptance hook of the tool invocation `invocation`, whose `Start` is written next.
    pub(crate) fn accept_tool_invocation(
        &self,
        invocation: &EntityInvocationId,
        caller: &Caller,
    ) -> Result<Option<InvocationCreationRecord>, WorkerExecutorError> {
        Ctx::on_invocation_accepted(
            &self.deps,
            &InvocationAcceptance {
                owned_agent_id: &self.owned_agent_id,
                fingerprint: self.initial_worker_metadata.fingerprint,
                invocation: AcceptedInvocation::Tool(invocation),
                caller,
            },
        )
    }

    /// The creation record of the invocation `key`, from the folded status and without starting
    /// the agent. `None` when the agent has no such invocation or its acceptance has no record.
    pub async fn invocation_creation_record(
        &self,
        key: &InvocationId,
    ) -> Result<Option<InvocationCreationRecord>, WorkerExecutorError> {
        Ok(self
            .get_invocation(key)
            .await?
            .and_then(|entry| entry.creation_record))
    }

    /// The creation record of the tool invocation `invocation`, from the folded status and without
    /// starting the agent. `None` when the agent has no such invocation, also because a revert
    /// dropped it, or when its acceptance has no record.
    pub async fn tool_creation_record(
        &self,
        invocation: &EntityInvocationId,
    ) -> Result<Option<InvocationCreationRecord>, WorkerExecutorError> {
        if invocation.owner_id() != &self.owned_agent_id {
            return Ok(None);
        }
        let status = self.state_actor.try_status().await?;
        Ok(status
            .tool_creation_records
            .get(&invocation.start_index())
            .filter(|accepted| &accepted.entity == invocation.entity())
            .map(|accepted| accepted.record.clone()))
    }
}

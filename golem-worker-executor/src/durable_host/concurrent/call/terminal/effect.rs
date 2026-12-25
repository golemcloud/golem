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
use crate::services::oplog::{OplogService, UnreadableOplog};
use crate::services::{HasConfig, HasOplogService};
use golem_common::model::agent::AgentMode;
use golem_common::model::{AgentFingerprint, OwnedAgentId, RetryConfig};
use golem_common::serialization::serialize;

pub struct EffectRead(());

#[cfg(test)]
mod tests;

/// A failed append receipt is ambiguous even when the open oplog still holds the entry.
/// Check only the positions assigned to this effect, against committed storage after settlement.
pub struct EffectPersistenceRecovery {
    service: Arc<dyn OplogService>,
    agent: OwnedAgentId,
    mode: AgentMode,
    fingerprint: AgentFingerprint,
    retry: RetryConfig,
    start: OplogIndex,
    expected_start: Vec<u8>,
}

enum EffectRecoveryError {
    Read(UnreadableOplog),
    Conflict(&'static str),
}

impl EffectPersistenceRecovery {
    pub fn new<Ctx: WorkerCtx>(
        ctx: &DurableWorkerCtx<Ctx>,
        start: RecordedRequest,
    ) -> Result<Self, WorkerExecutorError> {
        Ok(Self {
            service: ctx.state.oplog_service(),
            agent: ctx.owned_agent_id().clone(),
            mode: ctx.agent_mode(),
            fingerprint: ctx
                .public_state
                .worker()
                .get_initial_worker_metadata()
                .fingerprint,
            retry: ctx.state.config().indexed_storage_retry.clone(),
            start: start.index,
            expected_start: serialize(&*start.entry).map_err(WorkerExecutorError::runtime)?,
        })
    }

    async fn stored(&self, index: OplogIndex) -> Result<OplogEntry, EffectRecoveryError> {
        self.service
            .read_exact(&EffectRead(()).into(), &self.agent, self.mode, index, 1)
            .await
            .map_err(EffectRecoveryError::Read)?
            .remove(&index)
            .ok_or(EffectRecoveryError::Conflict(
                "local-effect recovery is missing an exact entry",
            ))
    }

    async fn check(
        &self,
        horizon: &mut Option<OplogIndex>,
        assigned: Option<OplogIndex>,
        expected_end: &[u8],
    ) -> Result<Option<OplogIndex>, EffectRecoveryError> {
        use EffectRecoveryError::{Conflict, Read};
        let create = self.stored(OplogIndex::INITIAL).await?;
        if !matches!(&create, OplogEntry::Create { parameters, .. } if parameters.instance_id == self.fingerprint.0)
        {
            return Err(Conflict(
                "local-effect recovery found another agent incarnation",
            ));
        }
        let horizon = match *horizon {
            Some(index) => index,
            None => {
                let index = self
                    .service
                    .try_get_last_index(&self.agent, self.mode)
                    .await
                    .map_err(Read)?;
                *horizon = Some(index);
                index
            }
        };
        // Compare stored representations: timestamps serialize at millisecond precision.
        let encode = |entry: OplogEntry| {
            serialize(&entry)
                .map_err(|_| Conflict("local-effect recovery could not encode a stored entry"))
        };
        if horizon >= self.start {
            if encode(self.stored(self.start).await?)? != self.expected_start {
                return Err(Conflict("local-effect recovery found a different Start"));
            }
        } else if self.mode == AgentMode::Durable {
            return Err(Conflict("local-effect recovery lost its accepted Start"));
        }
        // A later shard owner can repair the same call. Only our writer's exact slot can
        // acknowledge our reservation, even if another terminal has the same response.
        let terminal = match assigned {
            Some(index) if index <= self.start => {
                return Err(Conflict("local-effect terminal precedes its Start"));
            }
            Some(index)
                if index <= horizon && encode(self.stored(index).await?)? == expected_end =>
            {
                Some(index)
            }
            _ => None,
        };
        if self.stored(OplogIndex::INITIAL).await? != create {
            return Err(Conflict(
                "local-effect recovery crossed an agent replacement",
            ));
        }
        Ok(terminal)
    }

    pub async fn resolve(
        self,
        oplog: Arc<dyn Oplog>,
        assigned: tokio::sync::oneshot::Receiver<OplogIndex>,
        expected_end: OplogEntry,
    ) -> Result<Option<OplogIndex>, String> {
        let expected_end = serialize(&expected_end)?;
        oplog.settle_pending_writes().await?;
        // The append receipt has already failed. A closed assignment means refusal before push.
        let assigned = assigned.await.ok();
        let mut attempts = 0;
        let mut horizon = None;
        loop {
            match self.check(&mut horizon, assigned, &expected_end).await {
                Ok(terminal) => return Ok(terminal),
                Err(EffectRecoveryError::Conflict(error)) => return Err(error.into()),
                Err(EffectRecoveryError::Read(error)) => {
                    attempts += 1;
                    match golem_common::retries::get_delay(&self.retry, attempts) {
                        Some(delay) => tokio::time::sleep(delay).await,
                        None => return Err(error.to_string()),
                    }
                }
            }
        }
    }
}

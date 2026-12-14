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

//! The agents that wait, suspended, on the result of another agent's invocation. A waiter
//! registers with the invocation's owner before it suspends, and the owner records it in its
//! oplog (`RpcWaiterRegistered`); the owner wakes the registered waiters when the invocation has
//! a result, and records that too (`RpcWaitersWoken`). A wake is only a hint: a lost wake delays
//! a waiter until its fallback timer, and never changes what it reads.

use crate::services::HasAll;
use crate::services::promise::DefaultPromiseWorkerAccess;
use crate::workerctx::WorkerCtx;
use golem_common::model::AgentStatus;
use golem_service_base::error::worker_executor::WorkerExecutorError;

pub use golem_common::model::agent::RpcWaiter;

/// Wakes a waiter whose incarnation this executor owns: activates it when it is suspended, or
/// still running on the way to a suspension, and leaves every other agent alone. Never creates
/// an agent and never activates another incarnation. The waiter reconstructs through the
/// ordinary invocation loop and reads the result itself.
pub async fn wake_locally<Ctx: WorkerCtx, T: HasAll<Ctx>>(
    deps: &T,
    waiter: &RpcWaiter,
) -> Result<(), WorkerExecutorError> {
    DefaultPromiseWorkerAccess::new(
        deps.component_service(),
        deps.worker_service(),
        deps.active_agents(),
        deps.oplog_service(),
        deps.config(),
        deps.worker_activator(),
    )
    .activate_exact_existing(&waiter.owned_agent_id, waiter.fingerprint, |status| {
        matches!(status, AgentStatus::Suspended | AgentStatus::Running)
    })
    .await
}

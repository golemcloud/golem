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
//! registers with the invocation's owner before it suspends; the owner wakes the registered
//! waiters when it publishes the invocation's completion. A wake is only a hint, so the registry
//! lives outside the oplog: a lost registration or wake delays a waiter until its fallback
//! timer, and never changes what it reads.

use crate::services::HasAll;
use crate::services::promise::DefaultPromiseWorkerAccess;
use crate::storage::keyvalue::{
    KeyValueStorage, KeyValueStorageLabelledApi, KeyValueStorageNamespace,
};
use crate::workerctx::WorkerCtx;
use desert_rust::BinaryCodec;
use golem_common::model::{AgentFingerprint, AgentStatus, InvocationId, OwnedAgentId};
use golem_common::serialization::{deserialize, serialize};
use golem_service_base::error::worker_executor::WorkerExecutorError;

/// An agent incarnation that waits on an invocation's result.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub struct RpcWaiter {
    pub owned_agent_id: OwnedAgentId,
    pub fingerprint: AgentFingerprint,
}

#[derive(Default, BinaryCodec)]
#[desert(evolution())]
struct RpcWaiters {
    waiters: Vec<RpcWaiter>,
}

/// The registrations of the invocations of one agent incarnation. The incarnation's deletion
/// removes the namespace.
pub fn rpc_waiters_namespace(
    owned_agent_id: &OwnedAgentId,
    fingerprint: AgentFingerprint,
) -> KeyValueStorageNamespace {
    KeyValueStorageNamespace::RpcWaiters {
        owned_agent_id: owned_agent_id.clone(),
        fingerprint,
    }
}

/// Adds `waiter` to the waiters of `invocation`. Under the storage retry decorator a refused
/// compare-and-set may follow an attempt that already applied, so a refusal reads again and
/// stops once the waiter is present.
pub async fn register(
    storage: &(dyn KeyValueStorage + Send + Sync),
    namespace: KeyValueStorageNamespace,
    invocation: &InvocationId,
    waiter: RpcWaiter,
) -> Result<(), WorkerExecutorError> {
    let key = invocation.to_string();
    loop {
        let current = read(storage, &namespace, &key).await?;
        let mut waiters = decode(current.as_deref())?;
        if waiters.waiters.contains(&waiter) {
            return Ok(());
        }
        waiters.waiters.push(waiter.clone());
        let updated = serialize(&waiters).map_err(WorkerExecutorError::runtime)?;
        if storage
            .with_entity("rpc_waiters", "register", "rpc_waiter")
            .compare_and_set_many_raw(
                namespace.clone(),
                &key,
                current.as_deref(),
                &[],
                &[(&key, &updated)],
            )
            .await
            .map_err(WorkerExecutorError::runtime)?
        {
            return Ok(());
        }
    }
}

/// Removes `waiter` from the waiters of `invocation`, if it is there.
pub async fn unregister(
    storage: &(dyn KeyValueStorage + Send + Sync),
    namespace: KeyValueStorageNamespace,
    invocation: &InvocationId,
    waiter: &RpcWaiter,
) -> Result<(), WorkerExecutorError> {
    let key = invocation.to_string();
    loop {
        let current = read(storage, &namespace, &key).await?;
        let mut waiters = decode(current.as_deref())?;
        if !waiters.waiters.contains(waiter) {
            return Ok(());
        }
        waiters.waiters.retain(|registered| registered != waiter);
        let updated = serialize(&waiters).map_err(WorkerExecutorError::runtime)?;
        let (deletes, pairs): (&[&str], &[(&str, &[u8])]) = if waiters.waiters.is_empty() {
            (&[key.as_str()], &[])
        } else {
            (&[], &[(key.as_str(), updated.as_slice())])
        };
        if storage
            .with_entity("rpc_waiters", "unregister", "rpc_waiter")
            .compare_and_set_many_raw(namespace.clone(), &key, current.as_deref(), deletes, pairs)
            .await
            .map_err(WorkerExecutorError::runtime)?
        {
            return Ok(());
        }
    }
}

/// Removes and returns every waiter of `invocation`. The entry is deleted only while it still
/// holds what was read, so a registration that lands meanwhile is returned too, never dropped.
pub async fn take(
    storage: &(dyn KeyValueStorage + Send + Sync),
    namespace: KeyValueStorageNamespace,
    invocation: &InvocationId,
) -> Result<Vec<RpcWaiter>, WorkerExecutorError> {
    let key = invocation.to_string();
    let mut taken: Vec<RpcWaiter> = Vec::new();
    loop {
        let Some(current) = read(storage, &namespace, &key).await? else {
            return Ok(taken);
        };
        for waiter in decode(Some(&current))?.waiters {
            if !taken.contains(&waiter) {
                taken.push(waiter);
            }
        }
        if storage
            .with_entity("rpc_waiters", "take", "rpc_waiter")
            .compare_and_set_many_raw(namespace.clone(), &key, Some(&current), &[&key], &[])
            .await
            .map_err(WorkerExecutorError::runtime)?
        {
            return Ok(taken);
        }
    }
}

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

async fn read(
    storage: &(dyn KeyValueStorage + Send + Sync),
    namespace: &KeyValueStorageNamespace,
    key: &str,
) -> Result<Option<Vec<u8>>, WorkerExecutorError> {
    storage
        .with_entity("rpc_waiters", "read", "rpc_waiter")
        .get_raw(namespace.clone(), key)
        .await
        .map(|bytes| bytes.map(|bytes| bytes.to_vec()))
        .map_err(WorkerExecutorError::runtime)
}

fn decode(bytes: Option<&[u8]>) -> Result<RpcWaiters, WorkerExecutorError> {
    match bytes {
        Some(bytes) => deserialize(bytes).map_err(WorkerExecutorError::runtime),
        None => Ok(RpcWaiters::default()),
    }
}

#[cfg(test)]
mod tests;

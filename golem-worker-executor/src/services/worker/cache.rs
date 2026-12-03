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

use super::status::STATUS_CORE_FIELD;
use super::*;

pub async fn remove_cached_status(
    kv: &(dyn KeyValueStorage + Send + Sync),
    id: &OwnedAgentId,
    fingerprint: AgentFingerprint,
) -> Result<(), WorkerExecutorError> {
    record_worker_call("remove_cached_status");
    remove_all_fields(
        kv,
        id,
        DefaultWorkerService::invocation_result_index_namespace(id, fingerprint),
        "invocation-result index",
    )
    .await?;
    remove_split_status(
        kv,
        id,
        DefaultWorkerService::status_namespace(id, fingerprint),
    )
    .await?;
    remove_split_status(
        kv,
        id,
        DefaultWorkerService::checkpoint_namespace(id, fingerprint),
    )
    .await?;
    remove_cached_agent_mode_if_fingerprint(kv, id, fingerprint).await
}

pub async fn remove_all_fields(
    kv: &(dyn KeyValueStorage + Send + Sync),
    owned_agent_id: &OwnedAgentId,
    namespace: KeyValueStorageNamespace,
    description: &str,
) -> Result<(), WorkerExecutorError> {
    let fields = kv
        .with("worker", "remove")
        .keys(namespace.clone())
        .await
        .map_err(|err| {
            WorkerExecutorError::runtime(format!(
                "failed to list {description} fields for {owned_agent_id}: {err}"
            ))
        })?;
    if !fields.is_empty() {
        kv.with("worker", "remove")
            .del_many(namespace, fields.into())
            .await
            .map_err(|err| {
                WorkerExecutorError::runtime(format!(
                    "failed to remove {description} for {owned_agent_id}: {err}"
                ))
            })?;
    }
    Ok(())
}

/// Deletes every field of a split status hash, guarded by the observed core so a concurrent
/// complete publication is either removed atomically or forces a retry.
pub async fn remove_split_status(
    kv: &(dyn KeyValueStorage + Send + Sync),
    owned_agent_id: &OwnedAgentId,
    namespace: KeyValueStorageNamespace,
) -> Result<(), WorkerExecutorError> {
    loop {
        let snapshot = kv
            .with_entity("worker", "remove", "agent_status")
            .get_all_raw(namespace.clone())
            .await
            .map_err(|err| {
                WorkerExecutorError::runtime(format!(
                    "failed to read cached status for {owned_agent_id} during removal: {err}"
                ))
            })?;
        if snapshot.is_empty() {
            return Ok(());
        }
        let expected_core = snapshot
            .iter()
            .find(|(field, _)| field == STATUS_CORE_FIELD)
            .map(|(_, value)| &value[..]);
        let deletions: Vec<&str> = snapshot.iter().map(|(field, _)| field.as_str()).collect();
        if kv
            .with_entity("worker", "remove", "agent_status")
            .compare_and_mutate_many_raw(
                namespace.clone(),
                STATUS_CORE_FIELD,
                expected_core,
                &[],
                &deletions,
                DERIVED_CACHE_EXPIRY,
            )
            .await
            .map_err(|err| {
                WorkerExecutorError::runtime(format!(
                    "failed to remove cached status for {owned_agent_id}: {err}"
                ))
            })?
        {
            return Ok(());
        }
    }
}

pub async fn remove_cached_agent_mode_if_fingerprint(
    kv: &(dyn KeyValueStorage + Send + Sync),
    owned_agent_id: &OwnedAgentId,
    fingerprint: AgentFingerprint,
) -> Result<(), WorkerExecutorError> {
    let namespace = KeyValueStorageNamespace::Worker {
        owned_agent_id: owned_agent_id.clone(),
    };
    let key = DefaultWorkerService::agent_mode_key(owned_agent_id);
    let current = kv
        .with_entity("worker", "remove_cached_agent_mode", "agent_mode")
        .get_raw(namespace.clone(), &key)
        .await
        .map_err(WorkerExecutorError::runtime)?;
    let Some(current) = current else {
        return Ok(());
    };
    let matches = decode::<CachedAgentMode>(&current)
        .ok()
        .is_some_and(|cached| cached.fingerprint == fingerprint);
    if matches {
        kv.with_entity("worker", "remove_cached_agent_mode", "agent_mode")
            .compare_and_mutate_many_raw(
                namespace,
                &key,
                Some(&current),
                &[],
                &[&key],
                DERIVED_CACHE_EXPIRY,
            )
            .await
            .map_err(WorkerExecutorError::runtime)?;
    }
    Ok(())
}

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
use crate::storage::keyvalue::KeyValueStorageError;
use crate::storage::keyvalue::fault_injecting::{
    FaultInjectingKeyValueStorage, KeyValueStorageFaults,
};
use crate::storage::keyvalue::memory::InMemoryKeyValueStorage;
use golem_common::model::AgentId;
use proptest::prelude::*;
use std::sync::Arc;
use test_r::test;
use tokio::sync::Barrier;
use uuid::Uuid;

test_r::enable!();

struct NoopPromiseWorkerAccess;

#[async_trait::async_trait]
impl PromiseWorkerAccess for NoopPromiseWorkerAccess {
    async fn activate_worker_if_needed(
        &self,
        _environment_id: EnvironmentId,
        _promise_id: &PromiseId,
    ) -> Result<(), WorkerExecutorError> {
        Ok(())
    }

    async fn run_excluding_removal<'a>(
        &self,
        _owned_agent_id: &OwnedAgentId,
        operation: futures::future::BoxFuture<'a, Result<bool, WorkerExecutorError>>,
    ) -> Result<bool, WorkerExecutorError> {
        operation.await
    }
}

fn environment_id() -> EnvironmentId {
    EnvironmentId(Uuid::from_u128(1))
}

fn promise_id() -> PromiseId {
    PromiseId {
        agent_id: AgentId::from_parts(7, Uuid::new_v4().as_u128() >> 38),
        fingerprint: AgentFingerprint::new(),
        oplog_idx: OplogIndex::from_u64(1),
    }
}

#[derive(Default)]
struct RecordedPromiseWorkerAccess {
    completions: Mutex<HashMap<(EnvironmentId, PromiseId), Vec<u8>>>,
    lookups: Mutex<Vec<(EnvironmentId, PromiseId)>>,
    activations: Mutex<Vec<(EnvironmentId, PromiseId)>>,
}

#[async_trait]
impl PromiseWorkerAccess for RecordedPromiseWorkerAccess {
    async fn completed_promise(
        &self,
        environment_id: EnvironmentId,
        promise_id: &PromiseId,
    ) -> Result<Option<Vec<u8>>, WorkerExecutorError> {
        let key = (environment_id, promise_id.clone());
        self.lookups.lock().await.push(key.clone());
        Ok(self.completions.lock().await.get(&key).cloned())
    }

    async fn activate_worker_if_needed(
        &self,
        environment_id: EnvironmentId,
        promise_id: &PromiseId,
    ) -> Result<(), WorkerExecutorError> {
        self.activations
            .lock()
            .await
            .push((environment_id, promise_id.clone()));
        Ok(())
    }

    async fn run_excluding_removal<'a>(
        &self,
        _owned_agent_id: &OwnedAgentId,
        operation: BoxFuture<'a, Result<bool, WorkerExecutorError>>,
    ) -> Result<bool, WorkerExecutorError> {
        operation.await
    }
}

#[test]
async fn recorded_completion_poll_returns_hydrated_handle_without_recreating_cache() {
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let access = Arc::new(RecordedPromiseWorkerAccess::default());
    let id = promise_id();
    access
        .completions
        .lock()
        .await
        .insert((environment_id(), id.clone()), vec![1]);
    let service = DefaultPromiseService::new(storage.clone(), access.clone());

    let handle = service.poll(environment_id(), id.clone()).await.unwrap();
    assert!(handle.is_hydrated());
    assert!(handle.is_ready_now());
    assert_eq!(handle.get().await, Some(vec![1]));
    let again = service.poll(environment_id(), id.clone()).await.unwrap();
    assert!(Arc::ptr_eq(&handle.inner, &again.inner));
    assert_eq!(access.lookups.lock().await.len(), 1);
    assert!(
        storage
            .keys("test", "test", promise_namespace(environment_id(), &id))
            .await
            .unwrap()
            .is_empty()
    );
}

#[test]
async fn pending_handle_is_hydrated_from_recorded_completion_on_repoll() {
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let access = Arc::new(RecordedPromiseWorkerAccess::default());
    let service = DefaultPromiseService::new(storage.clone(), access.clone());
    let id = promise_id();
    service
        .create(
            &OwnedAgentId::new(environment_id(), &id.agent_id),
            id.fingerprint,
            id.oplog_idx,
        )
        .await
        .unwrap();
    let pending = service.poll(environment_id(), id.clone()).await.unwrap();
    assert!(!pending.is_ready().await);
    access
        .completions
        .lock()
        .await
        .insert((environment_id(), id.clone()), vec![1]);
    storage
        .with("test", "test")
        .del(
            promise_namespace(environment_id(), &id),
            &promise_key(environment_id(), &id),
        )
        .await
        .unwrap();
    let completed = service.poll(environment_id(), id).await.unwrap();
    assert!(Arc::ptr_eq(&pending.inner, &completed.inner));
    assert!(completed.is_hydrated());
    assert_eq!(completed.get().await, Some(vec![1]));
}

#[test]
async fn recorded_duplicate_notifies_original_payload_without_recreating_result_cache() {
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let faults = KeyValueStorageFaults::default();
    let access = Arc::new(RecordedPromiseWorkerAccess::default());
    let service = DefaultPromiseService::new(
        Arc::new(FaultInjectingKeyValueStorage::new(
            storage.clone(),
            faults.clone(),
        )),
        access.clone(),
    );
    let id = promise_id();
    service
        .create(
            &OwnedAgentId::new(environment_id(), &id.agent_id),
            id.fingerprint,
            id.oplog_idx,
        )
        .await
        .unwrap();
    let handle = service.poll(environment_id(), id.clone()).await.unwrap();
    access
        .completions
        .lock()
        .await
        .insert((environment_id(), id.clone()), vec![1]);
    storage
        .with("test", "test")
        .del(
            promise_namespace(environment_id(), &id),
            &promise_key(environment_id(), &id),
        )
        .await
        .unwrap();

    let waiting = handle.await_ready();
    tokio::pin!(waiting);
    assert!(futures::FutureExt::now_or_never(waiting.as_mut()).is_none());
    let calls_before = faults.calls("complete");
    assert!(
        !service
            .complete_without_wakeup(environment_id(), id.clone(), vec![2])
            .await
            .unwrap()
    );
    tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
        .await
        .unwrap();
    assert_eq!(handle.get().await, Some(vec![1]));
    assert!(access.activations.lock().await.is_empty());
    assert!(
        !service
            .complete(environment_id(), id.clone(), vec![3])
            .await
            .unwrap()
    );
    assert_eq!(
        *access.activations.lock().await,
        vec![(environment_id(), id.clone())]
    );
    // The label covers the base-key existence read as well as any result write.
    assert_eq!(faults.calls("complete") - calls_before, 2);
    assert_eq!(handle.get().await, Some(vec![1]));
    assert!(
        storage
            .keys("test", "test", promise_namespace(environment_id(), &id))
            .await
            .unwrap()
            .is_empty()
    );
}

#[test]
async fn orphan_result_is_ignored_in_favor_of_recorded_completion() {
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let access = Arc::new(RecordedPromiseWorkerAccess::default());
    let id = promise_id();
    storage
        .with_entity("test", "test", "promise")
        .set_if_not_exists(
            promise_namespace(environment_id(), &id),
            &promise_result_key(environment_id(), &id),
            &RedisPromiseState::Complete(vec![99]),
        )
        .await
        .unwrap();
    let service = DefaultPromiseService::new(storage.clone(), access.clone());
    assert!(matches!(
        service.poll(environment_id(), id.clone()).await,
        Err(WorkerExecutorError::PromiseNotFound { .. })
    ));
    assert!(matches!(
        service
            .complete(environment_id(), id.clone(), vec![2])
            .await,
        Err(WorkerExecutorError::PromiseNotFound { .. })
    ));
    access
        .completions
        .lock()
        .await
        .insert((environment_id(), id.clone()), vec![1]);
    let handle = service.poll(environment_id(), id.clone()).await.unwrap();
    assert_eq!(handle.get().await, Some(vec![1]));
    assert!(
        !service
            .complete(environment_id(), id.clone(), vec![2])
            .await
            .unwrap()
    );
    assert_eq!(
        service.completed_data(environment_id(), &id).await.unwrap(),
        Some(vec![99])
    );
    assert!(!service.exists(environment_id(), &id).await.unwrap());
}

#[test]
async fn recorded_completion_lookup_is_isolated_by_fingerprint_and_environment() {
    let access = Arc::new(RecordedPromiseWorkerAccess::default());
    let id = promise_id();
    let other = PromiseId {
        fingerprint: AgentFingerprint::new(),
        ..id.clone()
    };
    let other_environment = EnvironmentId(Uuid::from_u128(2));
    access
        .completions
        .lock()
        .await
        .insert((environment_id(), id.clone()), vec![1]);
    access
        .completions
        .lock()
        .await
        .insert((environment_id(), other.clone()), vec![2]);
    let service =
        DefaultPromiseService::new(Arc::new(InMemoryKeyValueStorage::new()), access.clone());
    for (promise, payload) in [(id.clone(), vec![1]), (other.clone(), vec![2])] {
        assert_eq!(
            service
                .poll(environment_id(), promise.clone())
                .await
                .unwrap()
                .get()
                .await,
            Some(payload)
        );
        assert!(
            !service
                .complete_without_wakeup(environment_id(), promise, vec![3])
                .await
                .unwrap()
        );
    }
    assert!(matches!(
        service.poll(other_environment, id.clone()).await,
        Err(WorkerExecutorError::PromiseNotFound { .. })
    ));
    assert!(matches!(
        service
            .complete_without_wakeup(other_environment, other.clone(), vec![3])
            .await,
        Err(WorkerExecutorError::PromiseNotFound { .. })
    ));
    assert!(
        access
            .lookups
            .lock()
            .await
            .contains(&(other_environment, id))
    );
    assert!(
        access
            .lookups
            .lock()
            .await
            .contains(&(other_environment, other))
    );
}

#[test]
async fn seal_between_poll_base_and_result_reads_returns_original_completion() {
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let faults = KeyValueStorageFaults::default();
    let access = Arc::new(RecordedPromiseWorkerAccess::default());
    let service = DefaultPromiseService::new(
        Arc::new(FaultInjectingKeyValueStorage::new(
            storage.clone(),
            faults.clone(),
        )),
        access.clone(),
    );
    let id = promise_id();
    service
        .create(
            &OwnedAgentId::new(environment_id(), &id.agent_id),
            id.fingerprint,
            id.oplog_idx,
        )
        .await
        .unwrap();
    storage
        .with_entity("test", "test", "promise")
        .set_if_not_exists(
            promise_namespace(environment_id(), &id),
            &promise_result_key(environment_id(), &id),
            &RedisPromiseState::Complete(vec![1]),
        )
        .await
        .unwrap();

    let gate = faults.gate_next_pass("get-completed");
    let poll = service.poll(environment_id(), id.clone());
    tokio::pin!(poll);
    assert!(futures::FutureExt::now_or_never(poll.as_mut()).is_none());
    gate.entered().await;
    access
        .completions
        .lock()
        .await
        .insert((environment_id(), id.clone()), vec![1]);
    storage
        .with("test", "test")
        .del_many(
            promise_namespace(environment_id(), &id),
            Arc::from([
                promise_key(environment_id(), &id),
                promise_result_key(environment_id(), &id),
            ]),
        )
        .await
        .unwrap();
    gate.release();

    let handle = poll.await.unwrap();
    assert!(handle.is_hydrated());
    assert!(handle.is_ready_now());
    assert_eq!(handle.get().await, Some(vec![1]));
    assert_eq!(access.lookups.lock().await.len(), 1);
}

#[test]
async fn seal_racing_completion_preserves_original_payload_and_duplicate_result() {
    // Exercise both a stale successful insert and a duplicate whose result disappears
    // between its insert attempt and result read.
    for seal_before_write in [true, false] {
        let storage = Arc::new(InMemoryKeyValueStorage::new());
        let faults = KeyValueStorageFaults::default();
        let access = Arc::new(RecordedPromiseWorkerAccess::default());
        let service = DefaultPromiseService::new(
            Arc::new(FaultInjectingKeyValueStorage::new(
                storage.clone(),
                faults.clone(),
            )),
            access.clone(),
        );
        let id = promise_id();
        service
            .create(
                &OwnedAgentId::new(environment_id(), &id.agent_id),
                id.fingerprint,
                id.oplog_idx,
            )
            .await
            .unwrap();
        let handle = service.poll(environment_id(), id.clone()).await.unwrap();
        storage
            .with_entity("test", "test", "promise")
            .set_if_not_exists(
                promise_namespace(environment_id(), &id),
                &promise_result_key(environment_id(), &id),
                &RedisPromiseState::Complete(vec![1]),
            )
            .await
            .unwrap();

        let first_gate = if seal_before_write {
            faults.gate_next_pass("complete")
        } else {
            faults.gate_next_pass("get-completed")
        };
        let completion = service.complete(environment_id(), id.clone(), vec![99]);
        tokio::pin!(completion);
        assert!(futures::FutureExt::now_or_never(completion.as_mut()).is_none());
        first_gate.entered().await;
        let write_gate = if seal_before_write {
            // The first gate stops the existence read. The next stops the insert, after
            // that existence read has observed the base key.
            let gate = faults.gate_next_pass("complete");
            first_gate.release();
            assert!(futures::FutureExt::now_or_never(completion.as_mut()).is_none());
            gate.entered().await;
            Some(gate)
        } else {
            None
        };
        access
            .completions
            .lock()
            .await
            .insert((environment_id(), id.clone()), vec![1]);
        storage
            .with("test", "test")
            .del_many(
                promise_namespace(environment_id(), &id),
                Arc::from([
                    promise_key(environment_id(), &id),
                    promise_result_key(environment_id(), &id),
                ]),
            )
            .await
            .unwrap();
        if let Some(gate) = write_gate {
            gate.release();
        } else {
            first_gate.release();
        }

        assert!(!completion.await.unwrap());
        assert!(handle.is_hydrated());
        assert_eq!(handle.get().await, Some(vec![1]));
        assert_eq!(access.lookups.lock().await.len(), 1);
        assert_eq!(
            *access.activations.lock().await,
            vec![(environment_id(), id.clone())]
        );
        assert!(!service.exists(environment_id(), &id).await.unwrap());
        assert_eq!(
            service.completed_data(environment_id(), &id).await.unwrap(),
            if seal_before_write {
                Some(vec![99])
            } else {
                None
            }
        );
    }
}

#[test]
async fn base_key_keeps_pending_and_completed_promises_kv_first() {
    let access = Arc::new(RecordedPromiseWorkerAccess::default());
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let service = DefaultPromiseService::new(storage.clone(), access.clone());
    let id = promise_id();
    access
        .completions
        .lock()
        .await
        .insert((environment_id(), id.clone()), vec![99]);
    service
        .create(
            &OwnedAgentId::new(environment_id(), &id.agent_id),
            id.fingerprint,
            id.oplog_idx,
        )
        .await
        .unwrap();
    let handle = service.poll(environment_id(), id.clone()).await.unwrap();
    assert!(!handle.is_ready().await);
    assert!(
        service
            .complete(environment_id(), id.clone(), vec![1])
            .await
            .unwrap()
    );
    assert!(
        !service
            .complete(environment_id(), id.clone(), vec![2])
            .await
            .unwrap()
    );
    assert_eq!(handle.get().await, Some(vec![1]));
    let cold = DefaultPromiseService::new(storage, access.clone());
    assert_eq!(
        cold.poll(environment_id(), id).await.unwrap().get().await,
        Some(vec![1])
    );
    assert!(access.lookups.lock().await.is_empty());
    assert_eq!(access.activations.lock().await.len(), 2);
}

#[test]
async fn create_leaves_registration_to_poll() {
    let service = DefaultPromiseService::new(
        Arc::new(InMemoryKeyValueStorage::new()),
        Arc::new(NoopPromiseWorkerAccess),
    );
    let expected_id = promise_id();
    let id = service
        .create(
            &OwnedAgentId::new(environment_id(), &expected_id.agent_id),
            expected_id.fingerprint,
            expected_id.oplog_idx,
        )
        .await
        .unwrap();

    assert_eq!(id, expected_id);
    assert!(service.registry.lock().await.handles.is_empty());

    let payload = vec![3, 17, 42];
    assert!(
        service
            .complete(environment_id(), id.clone(), payload.clone())
            .await
            .unwrap()
    );
    assert!(service.registry.lock().await.handles.is_empty());

    let handle = service.poll(environment_id(), id.clone()).await.unwrap();
    assert_eq!(handle.get().await, Some(payload));
    let second_handle = service.poll(environment_id(), id.clone()).await.unwrap();
    assert!(Arc::ptr_eq(&handle.inner, &second_handle.inner));

    let weak = handle.downgrade();
    drop(handle);
    service.cleanup().await;
    assert!(
        service
            .registry
            .lock()
            .await
            .get(&(environment_id(), id.clone()))
            .is_some()
    );

    drop(second_handle);
    assert!(weak.upgrade().is_none());
    service.cleanup().await;
    assert!(service.registry.lock().await.handles.is_empty());
}

/// A re-created agent keeps its agent ID and starts its oplog again, so its promises reuse
/// the oplog indexes of the deleted incarnation. Only the fingerprint tells them apart.
#[test]
async fn promises_of_two_incarnations_or_environments_are_separate() {
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let service = DefaultPromiseService::new(storage.clone(), Arc::new(NoopPromiseWorkerAccess));
    let current = promise_id();
    let deleted = PromiseId {
        fingerprint: AgentFingerprint::new(),
        ..current.clone()
    };
    assert_ne!(
        promise_namespace(environment_id(), &current),
        promise_namespace(environment_id(), &deleted)
    );

    let current = service
        .create(
            &OwnedAgentId::new(environment_id(), &current.agent_id),
            current.fingerprint,
            current.oplog_idx,
        )
        .await
        .unwrap();

    assert!(matches!(
        service.poll(environment_id(), deleted.clone()).await,
        Err(WorkerExecutorError::PromiseNotFound { .. })
    ));
    let other_environment = EnvironmentId(Uuid::from_u128(2));
    assert!(matches!(
        service.poll(other_environment, current.clone()).await,
        Err(WorkerExecutorError::PromiseNotFound { .. })
    ));
    assert!(matches!(
        service
            .complete(other_environment, current.clone(), vec![1])
            .await,
        Err(WorkerExecutorError::PromiseNotFound { .. })
    ));
    assert!(matches!(
        service
            .complete(environment_id(), deleted.clone(), vec![1])
            .await,
        Err(WorkerExecutorError::PromiseNotFound { .. })
    ));
    assert!(
        storage
            .keys(
                "test",
                "test",
                promise_namespace(environment_id(), &deleted)
            )
            .await
            .unwrap()
            .is_empty()
    );

    let handle = service
        .poll(environment_id(), current.clone())
        .await
        .unwrap();
    assert!(!handle.is_ready().await);
    assert!(
        service
            .complete(environment_id(), current, vec![2])
            .await
            .unwrap()
    );
    assert_eq!(handle.get().await, Some(vec![2]));
}

#[test]
async fn local_completion_updates_handle_before_returning() {
    let promise_id = promise_id();
    let mut registry = PromiseRegistry::new();
    let handle = registry.get_or_insert(&(environment_id(), promise_id.clone()));

    let completion_handle = registry
        .get(&(environment_id(), promise_id.clone()))
        .unwrap();
    let _ = completion_handle.complete(vec![1]).await;

    assert_eq!(handle.get().await, Some(vec![1]));
}

#[test]
async fn promise_handle_keeps_first_completion_payload() {
    let handle = PromiseHandle::new();

    handle.complete(vec![1]).await;
    handle.complete(vec![2]).await;

    assert_eq!(handle.get().await, Some(vec![1]));
}

#[test]
async fn duplicate_completion_wakes_local_handle_with_original_payload() {
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let service_a = DefaultPromiseService::new(storage.clone(), Arc::new(NoopPromiseWorkerAccess));
    let service_b = DefaultPromiseService::new(storage, Arc::new(NoopPromiseWorkerAccess));
    let id = promise_id();
    let id = service_a
        .create(
            &OwnedAgentId::new(environment_id(), &id.agent_id),
            id.fingerprint,
            id.oplog_idx,
        )
        .await
        .unwrap();
    let handle = service_b.poll(environment_id(), id.clone()).await.unwrap();

    assert!(
        service_a
            .complete(environment_id(), id.clone(), vec![1])
            .await
            .unwrap()
    );
    assert!(
        !service_b
            .complete(environment_id(), id, vec![2])
            .await
            .unwrap()
    );
    assert_eq!(handle.get().await, Some(vec![1]));
}

struct RefusePromiseActivation;

#[async_trait]
impl PromiseWorkerAccess for RefusePromiseActivation {
    async fn activate_worker_if_needed(
        &self,
        _environment_id: EnvironmentId,
        _promise_id: &PromiseId,
    ) -> Result<(), WorkerExecutorError> {
        Err(WorkerExecutorError::runtime("activation refused"))
    }

    async fn run_excluding_removal<'a>(
        &self,
        _owned_agent_id: &OwnedAgentId,
        operation: futures::future::BoxFuture<'a, Result<bool, WorkerExecutorError>>,
    ) -> Result<bool, WorkerExecutorError> {
        operation.await
    }
}

#[test]
async fn no_wakeup_completion_notifies_duplicate_with_original_payload_without_activation() {
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let service_a = DefaultPromiseService::new(storage.clone(), Arc::new(RefusePromiseActivation));
    let service_b = DefaultPromiseService::new(storage, Arc::new(RefusePromiseActivation));
    let id = promise_id();
    let id = service_a
        .create(
            &OwnedAgentId::new(environment_id(), &id.agent_id),
            id.fingerprint,
            id.oplog_idx,
        )
        .await
        .unwrap();
    let handle_a = service_a.poll(environment_id(), id.clone()).await.unwrap();
    let handle_b = service_b.poll(environment_id(), id.clone()).await.unwrap();
    assert!(
        service_a
            .complete_without_wakeup(environment_id(), id.clone(), vec![1])
            .await
            .unwrap()
    );
    assert_eq!(handle_a.get().await, Some(vec![1]));
    assert!(!handle_b.is_ready().await);
    let waiting = handle_b.await_ready();
    tokio::pin!(waiting);
    assert!(futures::FutureExt::now_or_never(waiting.as_mut()).is_none());
    assert!(
        !service_b
            .complete_without_wakeup(environment_id(), id.clone(), vec![2])
            .await
            .unwrap()
    );
    tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
        .await
        .unwrap();
    assert_eq!(handle_b.get().await, Some(vec![1]));
    // Ordinary completion still propagates activation failures, including on duplicates.
    assert!(
        service_b
            .complete(environment_id(), id, vec![3])
            .await
            .is_err()
    );
    assert_eq!(handle_b.get().await, Some(vec![1]));
}

/// A poll that finds a handle another poll has registered but not yet hydrated must read
/// storage itself. Otherwise, if that other poll's read then fails, the handle it retained
/// is one nothing will ever hydrate: every later poll takes the fast path, and a completion
/// that was already durable never reaches the waiter.
#[test]
async fn concurrent_poll_survives_a_failed_initial_result_read() {
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let faults = KeyValueStorageFaults::default();
    let service = Arc::new(DefaultPromiseService::new(
        Arc::new(FaultInjectingKeyValueStorage::new(
            storage.clone(),
            faults.clone(),
        )),
        Arc::new(NoopPromiseWorkerAccess),
    ));
    // Completes through the same storage but its own registry, so the completion is durable
    // and nothing local has been woken - the shape of a completion from another executor.
    let completer = DefaultPromiseService::new(storage, Arc::new(NoopPromiseWorkerAccess));

    let id = promise_id();
    let id = service
        .create(
            &OwnedAgentId::new(environment_id(), &id.agent_id),
            id.fingerprint,
            id.oplog_idx,
        )
        .await
        .unwrap();
    assert!(
        completer
            .complete(environment_id(), id.clone(), vec![1])
            .await
            .unwrap()
    );

    // The first poll registers the handle, then pauses in its result read, which will fail.
    let gate = faults.gate_next(
        "get-completed",
        KeyValueStorageError::Transient("redis failover".to_string()),
    );
    let first = tokio::spawn({
        let service = service.clone();
        let id = id.clone();
        async move { service.poll(environment_id(), id).await }
    });
    gate.entered().await;

    // The second poll finds the registered handle. It must not stop there.
    let second = service.poll(environment_id(), id.clone()).await.unwrap();
    assert!(
        second.is_ready().await,
        "a poll that found an unhydrated handle returned it without reading storage"
    );

    gate.release();
    assert!(first.await.unwrap().is_err());

    // And the failure left nothing behind that a later poll would trust.
    let third = service.poll(environment_id(), id).await.unwrap();
    assert_eq!(third.get().await, Some(vec![1]));
}

#[test]
async fn completion_does_not_miss_waiter_between_state_check_and_wait() {
    let handle = PromiseHandle::new();
    let entered = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let hook: AwaitReadyInterleaveHook = {
        let entered = entered.clone();
        let resume = resume.clone();
        Arc::new(move || {
            let entered = entered.clone();
            let resume = resume.clone();
            Box::pin(async move {
                entered.notify_one();
                resume.notified().await;
            })
        })
    };
    handle.set_await_ready_interleave(hook);

    let waiter = tokio::spawn({
        let handle = handle.clone();
        async move {
            handle.await_ready().await;
            handle.get().await
        }
    });
    entered.notified().await;
    assert!(handle.complete(vec![1]).await);
    resume.notify_one();

    let received = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
        .await
        .expect("waiter missed completion between state check and wait")
        .unwrap();
    assert_eq!(received, Some(vec![1]));
}

proptest! {
    #[test]
    fn concurrent_completions_keep_exactly_one_payload(
        payloads in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..64), 1..32),
    ) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let handle = PromiseHandle::new();
            let barrier = Arc::new(Barrier::new(payloads.len()));
            let completions = payloads.iter().cloned().map(|payload| {
                let handle = handle.clone();
                let barrier = barrier.clone();
                tokio::spawn(async move {
                    barrier.wait().await;
                    handle.complete(payload).await
                })
            });
            let results = futures::future::join_all(completions)
                .await
                .into_iter()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let stored = handle.get().await.unwrap();

            prop_assert_eq!(results.into_iter().filter(|completed| *completed).count(), 1);
            prop_assert!(payloads.contains(&stored));
            Ok(())
        }).unwrap();
    }

}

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
use crate::storage::keyvalue::fault_injecting::{
    FaultInjectingKeyValueStorage, KeyValueStorageFaults,
};
use crate::storage::keyvalue::memory::InMemoryKeyValueStorage;
use golem_common::model::AgentId;
use golem_common::model::environment::EnvironmentId;
use std::sync::Arc;
use test_r::test;
use uuid::Uuid;

fn waiter(n: u128) -> RpcWaiter {
    RpcWaiter {
        owned_agent_id: OwnedAgentId::new(
            EnvironmentId(Uuid::from_u128(1)),
            &AgentId::from_parts(7, n),
        ),
        fingerprint: AgentFingerprint::new(),
    }
}

fn target() -> KeyValueStorageNamespace {
    rpc_waiters_namespace(&waiter(100).owned_agent_id, AgentFingerprint::new())
}

#[test]
async fn take_returns_each_waiter_of_the_invocation_once_and_clears_it() {
    let storage = InMemoryKeyValueStorage::new();
    let namespace = target();
    let invocation = InvocationId(Uuid::new_v4());
    let other_invocation = InvocationId(Uuid::new_v4());
    let (first, second, elsewhere) = (waiter(1), waiter(2), waiter(3));

    for (invocation, waiter) in [
        (&invocation, &first),
        (&invocation, &second),
        (&invocation, &first),
        (&other_invocation, &elsewhere),
    ] {
        register(&storage, namespace.clone(), invocation, waiter.clone())
            .await
            .unwrap();
    }

    assert_eq!(
        take(&storage, namespace.clone(), &invocation)
            .await
            .unwrap(),
        vec![first, second],
        "a repeated registration is stored once"
    );
    assert!(
        take(&storage, namespace.clone(), &invocation)
            .await
            .unwrap()
            .is_empty(),
        "taking the waiters removes them"
    );
    assert_eq!(
        take(&storage, namespace, &other_invocation).await.unwrap(),
        vec![elsewhere],
        "another invocation's waiters are kept"
    );
}

#[test]
async fn unregister_removes_only_its_waiter() {
    let storage = InMemoryKeyValueStorage::new();
    let namespace = target();
    let invocation = InvocationId(Uuid::new_v4());
    let (staying, leaving) = (waiter(1), waiter(2));
    register(&storage, namespace.clone(), &invocation, staying.clone())
        .await
        .unwrap();
    register(&storage, namespace.clone(), &invocation, leaving.clone())
        .await
        .unwrap();

    unregister(&storage, namespace.clone(), &invocation, &leaving)
        .await
        .unwrap();

    assert_eq!(
        take(&storage, namespace, &invocation).await.unwrap(),
        vec![staying]
    );
}

/// The owner's publish reads the waiters, then deletes the entry. A registration that lands in
/// between must reach the waiters that the publish returns, whether or not the publish was the
/// invocation's terminal, so that no registration disappears without a wake.
#[test]
async fn registration_between_the_read_and_the_delete_of_take_is_taken_too() {
    let faults = KeyValueStorageFaults::default();
    let storage = Arc::new(FaultInjectingKeyValueStorage::new(
        Arc::new(InMemoryKeyValueStorage::new()),
        faults.clone(),
    ));
    let namespace = target();
    let invocation = InvocationId(Uuid::new_v4());
    let (early, late) = (waiter(1), waiter(2));
    register(
        storage.as_ref(),
        namespace.clone(),
        &invocation,
        early.clone(),
    )
    .await
    .unwrap();

    let delete = faults.pause_next("take");
    let taking = tokio::spawn({
        let storage = storage.clone();
        let namespace = namespace.clone();
        async move { take(storage.as_ref(), namespace, &invocation).await }
    });
    delete.entered().await;
    register(
        storage.as_ref(),
        namespace.clone(),
        &invocation,
        late.clone(),
    )
    .await
    .unwrap();
    delete.release();

    assert_eq!(taking.await.unwrap().unwrap(), vec![early, late]);
    assert!(
        take(storage.as_ref(), namespace, &invocation)
            .await
            .unwrap()
            .is_empty(),
        "the late registration is not left behind for a publish that never comes"
    );
}

/// Under the retry decorator, a compare-and-set whose answer was lost may already have applied.
/// The registration must then stop, not add its waiter a second time.
#[test]
async fn registration_whose_answer_was_lost_is_stored_once() {
    let faults = KeyValueStorageFaults::default();
    let storage = crate::storage::keyvalue::retrying::RetryingKeyValueStorage::new(
        Arc::new(FaultInjectingKeyValueStorage::new(
            Arc::new(InMemoryKeyValueStorage::new()),
            faults.clone(),
        )),
        golem_common::model::RetryConfig {
            max_attempts: 3,
            min_delay: std::time::Duration::from_millis(1),
            max_delay: std::time::Duration::from_millis(1),
            multiplier: 1.0,
            max_jitter_factor: None,
        },
    );
    let namespace = target();
    let invocation = InvocationId(Uuid::new_v4());
    let registered = waiter(1);
    faults.apply_before_failing();
    faults.fail(
        "register",
        1,
        crate::storage::keyvalue::KeyValueStorageError::Transient("lost".to_string()),
    );

    register(&storage, namespace.clone(), &invocation, registered.clone())
        .await
        .unwrap();

    assert_eq!(
        take(&storage, namespace, &invocation).await.unwrap(),
        vec![registered]
    );
}

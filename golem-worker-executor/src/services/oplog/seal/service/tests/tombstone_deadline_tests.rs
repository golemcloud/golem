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
use test_r::test;

#[test]
#[test_r::timeout("30s")]
async fn delayed_tombstone_before_send_or_server_commit_never_deletes_indexed_state() {
    for (inside_request, cleanup_failure) in [
        (false, None),
        (true, None),
        (true, Some(false)),
        (true, Some(true)),
    ] {
        let indexed = Arc::new(crate::services::oplog::tests::ReadCountingIndexedStorage::new());
        let mut f = Fixture::new(indexed.clone()).await;
        mature_collections(&mut f);
        f.config.seal_put_timeout = Duration::from_secs(5);
        let deadline = SystemTime::now() + Duration::from_millis(100);
        f.shard.register(
            1,
            &HashMap::from([(ShardId::new(0), ShardEpoch(6))]),
            Some(ShardLeaseClock {
                sent_at: Instant::now(),
                wall_anchor: SystemTime::now(),
                ttl: Duration::from_millis(100),
            }),
            ShardLeaseRevision {
                incarnation: Uuid::new_v4(),
                number: 1,
            },
            std::num::NonZeroUsize::MIN,
        );
        let service = Arc::new(f.oplog_service().await);
        let before = f
            .indexed
            .observe_agent("test", "before", &f.id())
            .await
            .unwrap();
        let attempts = f.blobs.put_attempts();
        let (waiting, resume) = if inside_request {
            f.blobs.pause_next_conditional_put(false)
        } else {
            f.blobs.pause_next_put()
        };
        let deleting = {
            let service = service.clone();
            let id = f.id();
            let fingerprint = f.metadata.fingerprint;
            tokio::spawn(async move {
                service
                    .delete(
                        &mut service.lock_lifecycle(&id.agent_id).await,
                        &id,
                        AgentMode::Durable,
                        fingerprint,
                        Some(ShardEpoch(6)),
                    )
                    .await
            })
        };
        waiting.await.unwrap();
        assert_eq!(
            f.scheduler.actions.lock().unwrap().len(),
            1,
            "the durable obligation must exist before the request can land"
        );
        tokio::time::sleep(
            deadline
                .duration_since(SystemTime::now())
                .unwrap_or_default()
                + Duration::from_millis(10),
        )
        .await;
        // A distinct executor can acknowledge the first action while no object is visible.
        f.shard = Arc::new(ShardServiceDefault::new());
        f.register(7, true);
        f.oplog_service()
            .await
            .collect_tombstone(&f.id(), AgentMode::Durable)
            .await
            .unwrap();
        match cleanup_failure {
            Some(false) => f.blobs.fail_next_delete(),
            Some(true) => f.blobs.fail_delete_after_commit(0),
            None => {}
        }
        resume.send(()).unwrap();
        let error = deleting.await.unwrap().unwrap_err();
        assert!(matches!(error, OplogError::Unavailable(_)));
        assert!(matches!(
            WorkerExecutorError::from(error),
            WorkerExecutorError::OplogUnavailable { .. }
        ));
        assert_eq!(f.blobs.put_attempts(), attempts + 1);
        assert_eq!(f.scheduler.actions.lock().unwrap().len(), 1);
        assert!(
            !indexed
                .lifecycle_calls
                .lock()
                .unwrap()
                .contains(&"delete_agent")
        );
        let records = list_records(f.blobs.as_ref(), &f.id(), AgentMode::Durable, "test")
            .await
            .unwrap();
        assert_eq!(records.len(), usize::from(cleanup_failure == Some(false)));
        assert!(records.iter().all(|record| !record.admissible()));
        assert!(service.exists(&f.id(), AgentMode::Durable).await.unwrap());
        assert_eq!(
            f.indexed
                .observe_agent("test", "after", &f.id())
                .await
                .unwrap(),
            before
        );
        assert_eq!(
            service
                .read_source(&f.id(), AgentMode::Durable, OplogIndex::INITIAL, 9, None)
                .await
                .unwrap(),
            f.original
        );
    }
}

#[test]
async fn unknown_tombstone_put_outcome_keeps_indexed_authority_and_collection_obligation() {
    let f = Fixture::new(Arc::new(InMemoryIndexedStorage::new())).await;
    let service = f.oplog_service().await;
    let before = f
        .indexed
        .observe_agent("test", "before", &f.id())
        .await
        .unwrap();
    let attempts = f.blobs.put_attempts();
    f.blobs.fail_conditional_put_after_commit();
    let error = service
        .delete(
            &mut service.lock_lifecycle(&f.id().agent_id).await,
            &f.id(),
            AgentMode::Durable,
            f.metadata.fingerprint,
            Some(ShardEpoch(6)),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, OplogError::Unavailable(_)));
    assert!(matches!(
        WorkerExecutorError::from(error),
        WorkerExecutorError::OplogUnavailable { .. }
    ));
    assert_eq!(f.blobs.put_attempts(), attempts + 1);
    assert_eq!(f.scheduler.actions.lock().unwrap().len(), 1);
    let records = list_records(f.blobs.as_ref(), &f.id(), AgentMode::Durable, "test")
        .await
        .unwrap();
    assert_eq!(records.len(), 1);
    assert!(records[0].admissible());
    assert!(matches!(
        records[0].key.kind,
        SealRecordKind::Deleted { .. }
    ));
    assert_eq!(
        f.indexed
            .observe_agent("test", "after", &f.id())
            .await
            .unwrap(),
        before
    );
    assert_eq!(
        service
            .read_source(&f.id(), AgentMode::Durable, OplogIndex::INITIAL, 9, None)
            .await
            .unwrap(),
        f.original
    );
}

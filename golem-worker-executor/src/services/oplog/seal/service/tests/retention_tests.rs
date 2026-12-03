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
use crate::services::oplog::retention::{OplogRetention, RetentionOplogService};
use crate::services::oplog::{OplogReadContext, OplogReadError};
use crate::storage::keyvalue::fault_injecting::{
    FaultInjectingKeyValueStorage, KeyValueStorageFaults,
};
use crate::storage::keyvalue::{KeyValueStorage, KeyValueStorageError};
use golem_common::model::component::ComponentRevision;
use test_r::test;

fn boundary(start: u64, revision: u64) -> OplogRetention {
    OplogRetention::at_boundary(
        OplogIndex::from_u64(start),
        ComponentRevision::new(revision).unwrap(),
    )
}

fn retention_namespace(f: &Fixture) -> KeyValueStorageNamespace {
    KeyValueStorageNamespace::AgentOplogRetention {
        owned_agent_id: f.id(),
    }
}

async fn put_retention(f: &Fixture, mode: AgentMode, value: OplogRetention) {
    let field = match mode {
        AgentMode::Durable => "Durable",
        AgentMode::Ephemeral => "Ephemeral",
    };
    f.kv.with_entity("test", "retention", "retention")
        .set(retention_namespace(f), field, &value)
        .await
        .unwrap();
}

async fn put_pair(f: &Fixture) {
    put_retention(f, AgentMode::Durable, boundary(4, 91)).await;
    put_retention(f, AgentMode::Ephemeral, boundary(7, 12)).await;
}

async fn rows(f: &Fixture) -> BTreeMap<String, OplogRetention> {
    f.kv.with_entity("test", "retention_rows", "retention")
        .get_all_raw(retention_namespace(f))
        .await
        .unwrap()
        .into_iter()
        .map(|(key, value)| {
            (
                key,
                golem_common::serialization::deserialize(&value).unwrap(),
            )
        })
        .collect()
}

async fn retained_service(f: &Fixture) -> RetentionOplogService {
    RetentionOplogService::new(Arc::new(f.oplog_service().await), f.kv.clone())
}

async fn assert_pair(service: &dyn OplogService, f: &Fixture) {
    for (mode, expected) in [
        (AgentMode::Durable, boundary(4, 91)),
        (AgentMode::Ephemeral, boundary(7, 12)),
    ] {
        assert_eq!(
            service.retention(&f.id(), mode, None).await.unwrap(),
            expected
        );
    }
}

#[test]
async fn seal_captures_both_retention_pairs_and_reads_without_repair_after_cleanup() {
    let root = tempfile::TempDir::new().unwrap();
    for indexed in storages(&root).await {
        for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
            let f = Fixture::with_mode(indexed.clone(), mode).await;
            put_pair(&f).await;
            let seal = f.service();
            let pending = seal
                .prepare(f.metadata.clone(), ShardEpoch(6))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(pending.record.durable_retention, Some(boundary(4, 91)));
            assert_eq!(pending.record.ephemeral_retention, Some(boundary(7, 12)));
            seal.remove_moved_copies(&pending).await.unwrap();
            assert!(rows(&f).await.is_empty());

            // A restart here leaves a marked-present oplog with no retention KV copies.
            let service = retained_service(&f).await;
            assert_pair(&service, &f).await;
            assert_eq!(
                service
                    .read_exact(&f.id(), mode, OplogIndex::INITIAL, 2, None)
                    .await
                    .unwrap_err()
                    .error,
                OplogReadError::Expired {
                    retained_start: pending.record.retention(mode).start()
                }
            );
            assert!(rows(&f).await.is_empty());
            assert!(seal.release(&pending).await.unwrap());
            let service = retained_service(&f).await;
            assert_pair(&service, &f).await;
            let start = pending.record.retention(mode).start();
            assert_eq!(
                service
                    .read_exact(&f.id(), mode, OplogIndex::INITIAL, 2, None)
                    .await
                    .unwrap_err()
                    .error,
                OplogReadError::Expired {
                    retained_start: start
                }
            );
            assert_eq!(
                service
                    .read_exact(&f.id(), mode, OplogIndex::INITIAL, 1, None)
                    .await
                    .unwrap(),
                BTreeMap::from([(
                    OplogIndex::INITIAL,
                    f.original[&OplogIndex::INITIAL].clone()
                )])
            );
            assert_eq!(
                service
                    .read_source(&f.id(), mode, start, 3, None)
                    .await
                    .unwrap(),
                f.original
                    .range(start..=OplogIndex::from_u64(start.as_u64() + 2))
                    .map(|(index, entry)| (*index, entry.clone()))
                    .collect()
            );
            let cold = f.service();
            let attempt = cold.begin_read_attempt(&f.id(), Some(mode)).await.unwrap();
            attempt
                .get_last_index(&service, &f.id(), mode)
                .await
                .unwrap();
            assert!(attempt.record().is_some());
            assert_eq!(
                attempt
                    .read_exact(&service, &f.id(), mode, OplogIndex::INITIAL, 2)
                    .await
                    .unwrap_err()
                    .error,
                OplogReadError::Expired {
                    retained_start: start
                }
            );
            assert_eq!(
                attempt
                    .read_source(&service, &f.id(), mode, OplogIndex::from_u64(2), 1)
                    .await
                    .unwrap_err()
                    .error,
                OplogReadError::Expired {
                    retained_start: start
                }
            );
            assert_eq!(
                attempt
                    .read_exact(&service, &f.id(), mode, OplogIndex::INITIAL, 1)
                    .await
                    .unwrap(),
                BTreeMap::from([(
                    OplogIndex::INITIAL,
                    f.original[&OplogIndex::INITIAL].clone()
                )])
            );
            assert!(rows(&f).await.is_empty());
            assert!(
                !f.indexed
                    .observe_agent("test", "retention_read", &f.id())
                    .await
                    .unwrap()
                    .has_data
            );
            f.assert_epoch(&pending.state, None).await;
        }
    }
}

#[test]
async fn retention_kv_row_overrides_sealed_pair_including_selected_attempt() {
    let root = tempfile::TempDir::new().unwrap();
    for indexed in storages(&root).await {
        for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
            let f = Fixture::with_mode(indexed.clone(), mode).await;
            put_pair(&f).await;
            let seal = f.service();
            let pending = seal
                .prepare(f.metadata.clone(), ShardEpoch(6))
                .await
                .unwrap()
                .unwrap();
            seal.remove_moved_copies(&pending).await.unwrap();
            assert!(seal.release(&pending).await.unwrap());
            let override_pair = boundary(3, 207);
            put_retention(&f, mode, override_pair).await;
            let service = retained_service(&f).await;
            let attempt = seal.begin_read_attempt(&f.id(), Some(mode)).await.unwrap();
            attempt
                .get_last_index(&service, &f.id(), mode)
                .await
                .unwrap();
            assert_eq!(
                service.retention(&f.id(), mode, None).await.unwrap(),
                override_pair
            );
            assert_eq!(
                service
                    .retention(&f.id(), mode, Some(OplogReadContext::Attempt(&attempt)))
                    .await
                    .unwrap(),
                override_pair
            );
            assert_eq!(
                attempt
                    .read_exact(&service, &f.id(), mode, OplogIndex::from_u64(3), 1)
                    .await
                    .unwrap(),
                BTreeMap::from([(
                    OplogIndex::from_u64(3),
                    f.original[&OplogIndex::from_u64(3)].clone()
                )])
            );
            assert_eq!(rows(&f).await.len(), 1);
        }
    }
}

#[test]
async fn delayed_seal_cleanup_compares_the_whole_retention_pair() {
    let root = tempfile::TempDir::new().unwrap();
    for indexed in storages(&root).await {
        for changed_mode in [AgentMode::Durable, AgentMode::Ephemeral] {
            let f = Fixture::new(indexed.clone()).await;
            put_pair(&f).await;
            let seal = f.service();
            let pending = seal
                .prepare(f.metadata.clone(), ShardEpoch(6))
                .await
                .unwrap()
                .unwrap();
            // The start is unchanged: comparing only the start would erase this new revision.
            let updated = OplogRetention::at_boundary(
                pending.record.retention(changed_mode).start(),
                ComponentRevision::new(300).unwrap(),
            );
            put_retention(&f, changed_mode, updated).await;
            seal.remove_moved_copies(&pending).await.unwrap();
            seal.remove_moved_copies(&pending).await.unwrap();
            assert_eq!(
                rows(&f).await.values().copied().collect::<Vec<_>>(),
                vec![updated]
            );
            assert_eq!(
                retained_service(&f)
                    .await
                    .retention(&f.id(), changed_mode, None)
                    .await
                    .unwrap(),
                updated
            );
        }
    }
}

#[test]
async fn cleanup_of_absent_snapshot_and_unsealed_restore_preserve_new_retention_rows() {
    let root = tempfile::TempDir::new().unwrap();
    for indexed in storages(&root).await {
        for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
            let f = Fixture::with_mode(indexed.clone(), mode).await;
            let seal = f.service();
            let absent = seal
                .prepare(f.metadata.clone(), ShardEpoch(6))
                .await
                .unwrap()
                .unwrap();
            put_pair(&f).await;
            seal.remove_moved_copies(&absent).await.unwrap();
            assert_eq!(rows(&f).await.len(), 2);
            let pending = seal
                .prepare(f.metadata.clone(), ShardEpoch(6))
                .await
                .unwrap()
                .unwrap();
            seal.remove_moved_copies(&pending).await.unwrap();
            assert!(seal.release(&pending).await.unwrap());
            put_retention(&f, mode, boundary(9, 701)).await;
            seal.unseal_record(
                &f.id(),
                ShardEpoch(6),
                &pending.record,
                OplogOpenPurpose::Delete,
            )
            .await
            .unwrap();
            let service = retained_service(&f).await;
            assert_eq!(
                service.retention(&f.id(), mode, None).await.unwrap(),
                boundary(9, 701)
            );
            let other_mode = match mode {
                AgentMode::Durable => AgentMode::Ephemeral,
                AgentMode::Ephemeral => AgentMode::Durable,
            };
            assert_eq!(
                service.retention(&f.id(), other_mode, None).await.unwrap(),
                pending.record.retention(other_mode)
            );
            assert_eq!(rows(&f).await.len(), 2);
        }
    }
}

#[test]
async fn restore_rehydrates_both_pairs_and_already_present_retry_preserves_new_rows() {
    let root = tempfile::TempDir::new().unwrap();
    for indexed in storages(&root).await {
        for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
            let f = Fixture::with_mode(indexed.clone(), mode).await;
            put_pair(&f).await;
            let seal = f.service();
            let pending = seal
                .prepare(f.metadata.clone(), ShardEpoch(6))
                .await
                .unwrap()
                .unwrap();
            seal.remove_moved_copies(&pending).await.unwrap();
            assert!(seal.release(&pending).await.unwrap());
            seal.unseal_record(
                &f.id(),
                ShardEpoch(6),
                &pending.record,
                OplogOpenPurpose::Delete,
            )
            .await
            .unwrap();
            assert_eq!(
                rows(&f).await,
                BTreeMap::from([
                    ("Durable".to_string(), boundary(4, 91)),
                    ("Ephemeral".to_string(), boundary(7, 12)),
                ])
            );
            // Retry after indexed restoration but before retention restoration has completed.
            let (missing_field, advanced_field, missing_value) = match mode {
                AgentMode::Durable => ("Ephemeral", "Durable", boundary(7, 12)),
                AgentMode::Ephemeral => ("Durable", "Ephemeral", boundary(4, 91)),
            };
            f.kv.with("test", "crash")
                .del(retention_namespace(&f), missing_field)
                .await
                .unwrap();
            put_retention(&f, mode, boundary(8, 401)).await;
            seal.unseal_record(
                &f.id(),
                ShardEpoch(6),
                &pending.record,
                OplogOpenPurpose::Delete,
            )
            .await
            .unwrap();
            assert_eq!(
                rows(&f).await,
                BTreeMap::from([
                    (advanced_field.to_string(), boundary(8, 401)),
                    (missing_field.to_string(), missing_value),
                ])
            );
            assert_eq!(
                retained_service(&f)
                    .await
                    .retention(&f.id(), mode, None)
                    .await
                    .unwrap(),
                boundary(8, 401)
            );
        }
    }
}

#[test]
async fn reseal_merges_each_start_with_its_own_revision_and_cleans_only_current_copy() {
    let root = tempfile::TempDir::new().unwrap();
    for indexed in storages(&root).await {
        for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
            let f = Fixture::with_mode(indexed.clone(), mode).await;
            put_pair(&f).await;
            let seal = f.service();
            let first = seal
                .prepare(f.metadata.clone(), ShardEpoch(6))
                .await
                .unwrap()
                .unwrap();
            seal.remove_moved_copies(&first).await.unwrap();
            // Reseal the marked-present state after a crash. A high revision does not
            // make a lower retained start replace the previous boundary.
            put_retention(&f, AgentMode::Durable, boundary(3, 999)).await;
            put_retention(&f, AgentMode::Ephemeral, boundary(8, 2)).await;
            let second = f
                .service()
                .prepare(f.metadata.clone(), ShardEpoch(6))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(second.record.durable_retention, Some(boundary(4, 91)));
            assert_eq!(second.record.ephemeral_retention, Some(boundary(8, 2)));
            seal.remove_moved_copies(&second).await.unwrap();
            assert!(rows(&f).await.is_empty());
            assert!(seal.release(&second).await.unwrap());
            let service = retained_service(&f).await;
            assert_eq!(
                service
                    .retention(&f.id(), AgentMode::Durable, None)
                    .await
                    .unwrap(),
                boundary(4, 91)
            );
            assert_eq!(
                service
                    .retention(&f.id(), AgentMode::Ephemeral, None)
                    .await
                    .unwrap(),
                boundary(8, 2)
            );
            assert!(rows(&f).await.is_empty());
        }
    }
}

#[test]
async fn absent_retention_pairs_remain_full_without_creating_rows() {
    let root = tempfile::TempDir::new().unwrap();
    for indexed in storages(&root).await {
        for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
            let f = Fixture::with_mode(indexed.clone(), mode).await;
            let seal = f.service();
            let pending = seal
                .prepare(f.metadata.clone(), ShardEpoch(6))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(pending.record.durable_retention, None);
            assert_eq!(pending.record.ephemeral_retention, None);
            seal.remove_moved_copies(&pending).await.unwrap();
            assert!(seal.release(&pending).await.unwrap());
            let service = retained_service(&f).await;
            for retention_mode in [AgentMode::Durable, AgentMode::Ephemeral] {
                assert_eq!(
                    service
                        .retention(&f.id(), retention_mode, None)
                        .await
                        .unwrap(),
                    OplogRetention::FULL
                );
            }
            assert_eq!(
                service
                    .read_exact(&f.id(), mode, OplogIndex::INITIAL, 9, None)
                    .await
                    .unwrap(),
                f.original
            );
            assert!(rows(&f).await.is_empty());
        }
    }
}

#[test]
async fn public_seal_record_read_rejects_malformed_retention_in_either_mode() {
    let root = tempfile::TempDir::new().unwrap();
    for indexed in storages(&root).await {
        for invalid_mode in [AgentMode::Durable, AgentMode::Ephemeral] {
            for invalid in [boundary(0, 0), boundary(1, 3)] {
                let f = Fixture::new(indexed.clone()).await;
                put_pair(&f).await;
                let seal = f.service();
                let pending = seal
                    .prepare(f.metadata.clone(), ShardEpoch(6))
                    .await
                    .unwrap()
                    .unwrap();
                let mut record = pending.record.clone();
                match invalid_mode {
                    AgentMode::Durable => record.durable_retention = Some(invalid),
                    AgentMode::Ephemeral => record.ephemeral_retention = Some(invalid),
                }
                f.blobs
                    .with("test", "invalid_retention")
                    .put_raw(
                        seal_namespace(&f.id(), f.metadata.agent_mode),
                        &pending.key.path(),
                        &serialize(&record).unwrap(),
                    )
                    .await
                    .unwrap();
                assert!(f.service().record(&f.id()).await.is_err());
                // A corrupt seal must not replace the valid KV authority.
                assert_pair(&retained_service(&f).await, &f).await;
                assert_eq!(rows(&f).await.len(), 2);
            }
        }
    }
}

fn seal_with_kv(f: &Fixture, kv: Arc<dyn KeyValueStorage + Send + Sync>) -> SealService {
    let scheduler: Arc<dyn SchedulerService> = f.scheduler.clone();
    SealService::new(
        f.indexed.clone(),
        f.blobs.clone(),
        kv,
        f.shard.clone(),
        Arc::downgrade(&scheduler),
        f.config.clone(),
        Default::default(),
    )
}

#[test]
async fn logical_delete_clears_both_restored_pairs_before_gc_and_recreation() {
    use crate::services::oplog::CommitLevel;
    use crate::services::oplog::tests::{default_execution_status, default_last_known_status};

    let root = tempfile::TempDir::new().unwrap();
    for indexed in storages(&root).await {
        for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
            for fail_cleanup in [false, true] {
                let mut f = Fixture::with_mode(indexed.clone(), mode).await;
                put_pair(&f).await;
                let seal = f.service();
                let pending = seal
                    .prepare(f.metadata.clone(), ShardEpoch(6))
                    .await
                    .unwrap()
                    .unwrap();
                seal.remove_moved_copies(&pending).await.unwrap();
                assert!(seal.release(&pending).await.unwrap());
                seal.unseal_record(
                    &f.id(),
                    ShardEpoch(6),
                    &pending.record,
                    OplogOpenPurpose::Delete,
                )
                .await
                .unwrap();
                assert_eq!(rows(&f).await.len(), 2);

                // The test controls tombstone maturity without sleeping or changing the lease.
                f.config.shard_lease_max_ttl = Duration::ZERO;
                f.config.seal_put_timeout = Duration::ZERO;
                f.config.server_commit_bound = Duration::ZERO;
                f.config.skew_margin = Duration::ZERO;
                let faults = KeyValueStorageFaults::default();
                let kv = Arc::new(FaultInjectingKeyValueStorage::new(
                    f.kv.clone(),
                    faults.clone(),
                ));
                let service = RetentionOplogService::new(Arc::new(f.oplog_service().await), kv);
                assert!(
                    service
                        .delete(
                            &mut service.lock_lifecycle(&f.id().agent_id).await,
                            &f.id(),
                            mode,
                            f.metadata.fingerprint,
                            Some(ShardEpoch(5)),
                        )
                        .await
                        .is_err()
                );
                assert_pair(&service, &f).await;
                assert_eq!(
                    rows(&f).await.len(),
                    2,
                    "refused deletion must preserve both fields"
                );

                if fail_cleanup {
                    faults.fail(
                        "remove_retention",
                        1,
                        KeyValueStorageError::other("retention cleanup unavailable"),
                    );
                    assert!(
                        service
                            .delete(
                                &mut service.lock_lifecycle(&f.id().agent_id).await,
                                &f.id(),
                                mode,
                                f.metadata.fingerprint,
                                Some(ShardEpoch(6)),
                            )
                            .await
                            .is_err()
                    );
                    assert!(!service.exists(&f.id(), mode).await.unwrap());
                    assert_eq!(rows(&f).await.len(), 2);
                    assert_pair(&service, &f).await;
                }
                service
                    .delete(
                        &mut service.lock_lifecycle(&f.id().agent_id).await,
                        &f.id(),
                        mode,
                        f.metadata.fingerprint,
                        Some(ShardEpoch(6)),
                    )
                    .await
                    .unwrap();
                assert!(rows(&f).await.is_empty());
                assert!(!service.exists(&f.id(), mode).await.unwrap());
                service.collect_tombstone(&f.id(), mode).await.unwrap();
                assert!(
                    list_records(f.blobs.as_ref(), &f.id(), mode, "retention_gc")
                        .await
                        .unwrap()
                        .is_empty()
                );
                f.assert_epoch(&pending.state, None).await;
                for field_mode in [AgentMode::Durable, AgentMode::Ephemeral] {
                    assert_eq!(
                        service.retention(&f.id(), field_mode, None).await.unwrap(),
                        OplogRetention::FULL
                    );
                }

                f.register(7, true);
                f.metadata.fingerprint = AgentFingerprint::new();
                f.metadata.last_known_status.oplog_idx = OplogIndex::INITIAL;
                let initial = Fixture::initial_entry(&f.metadata);
                let oplog = service
                    .create_fresh(
                        &mut service.lock_lifecycle(&f.id().agent_id).await,
                        &mut OpenContext::default(),
                        &f.id(),
                        mode,
                        initial.clone(),
                        f.metadata.clone(),
                        default_last_known_status(),
                        default_execution_status(mode),
                        Some(ShardEpoch(7)),
                    )
                    .await
                    .unwrap();
                let next = OplogEntry::Suspend {
                    timestamp: Timestamp::from(17000),
                };
                oplog.add(next.clone()).await.unwrap();
                oplog.commit(CommitLevel::Always).await.unwrap();
                assert_eq!(
                    oplog.read_exact(OplogIndex::INITIAL, 2).await.unwrap(),
                    BTreeMap::from([
                        (OplogIndex::INITIAL, initial.clone()),
                        (OplogIndex::from_u64(2), next.clone()),
                    ])
                );
                oplog.stop_and_wait().await.unwrap();
                assert_eq!(
                    service
                        .read_exact(&f.id(), mode, OplogIndex::INITIAL, 2, None)
                        .await
                        .unwrap(),
                    BTreeMap::from([
                        (OplogIndex::INITIAL, initial),
                        (OplogIndex::from_u64(2), next),
                    ])
                );
                for field_mode in [AgentMode::Durable, AgentMode::Ephemeral] {
                    assert_eq!(
                        service.retention(&f.id(), field_mode, None).await.unwrap(),
                        OplogRetention::FULL
                    );
                }
                assert!(rows(&f).await.is_empty());
            }
        }
    }
}

#[test]
async fn failed_restore_cas_returns_error_and_marker_retains_both_boundaries_until_retry() {
    let root = tempfile::TempDir::new().unwrap();
    for indexed in storages(&root).await {
        for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
            let purpose = match mode {
                AgentMode::Durable => OplogOpenPurpose::Activation,
                AgentMode::Ephemeral => OplogOpenPurpose::Delete,
            };
            for restored_before_failure in [0, 1] {
                let f = Fixture::with_mode(indexed.clone(), mode).await;
                put_pair(&f).await;
                let faults = KeyValueStorageFaults::default();
                let kv = Arc::new(FaultInjectingKeyValueStorage::new(
                    f.kv.clone(),
                    faults.clone(),
                ));
                let seal = Arc::new(seal_with_kv(&f, kv.clone()));
                let pending = seal
                    .prepare(f.metadata.clone(), ShardEpoch(6))
                    .await
                    .unwrap()
                    .unwrap();
                seal.remove_moved_copies(&pending).await.unwrap();
                assert!(seal.release(&pending).await.unwrap());
                let inner = f.oplog_service().await;
                let service = RetentionOplogService::new(Arc::new(inner), kv);
                faults.fail_after(
                    "restore_retention",
                    restored_before_failure,
                    1,
                    KeyValueStorageError::other("retention restore unavailable"),
                );
                assert!(
                    seal.unseal_record(&f.id(), ShardEpoch(6), &pending.record, purpose)
                        .await
                        .is_err()
                );
                assert!(
                    f.indexed
                        .observe_agent("test", "partially_restored", &f.id())
                        .await
                        .unwrap()
                        .has_data
                );
                assert_eq!(rows(&f).await.len(), restored_before_failure);
                assert_pair(&service, &f).await;
                assert_eq!(
                    service
                        .read_exact(&f.id(), mode, OplogIndex::INITIAL, 2, None)
                        .await
                        .unwrap_err()
                        .error,
                    OplogReadError::Expired {
                        retained_start: pending.record.retention(mode).start()
                    }
                );
                assert_eq!(
                    rows(&f).await.len(),
                    restored_before_failure,
                    "fallback must not repair KV"
                );
                seal.unseal_record(&f.id(), ShardEpoch(6), &pending.record, purpose)
                    .await
                    .unwrap();
                assert_pair(&service, &f).await;
                assert_eq!(rows(&f).await.len(), 2);
            }
        }
    }
}

#[test]
async fn marked_present_retention_ignores_both_fields_of_another_incarnation() {
    let root = tempfile::TempDir::new().unwrap();
    for indexed in storages(&root).await {
        for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
            let f = Fixture::with_mode(indexed.clone(), mode).await;
            put_pair(&f).await;
            let seal = f.service();
            let pending = seal
                .prepare(f.metadata.clone(), ShardEpoch(6))
                .await
                .unwrap()
                .unwrap();
            seal.remove_moved_copies(&pending).await.unwrap();
            let mut foreign = pending.record.clone();
            foreign.metadata.fingerprint = AgentFingerprint::new();
            foreign.writer_epoch = ShardEpoch(8);
            foreign.durable_retention = Some(boundary(8, 801));
            foreign.ephemeral_retention = Some(boundary(9, 902));
            let foreign_key = SealRecordKey {
                fingerprint: foreign.metadata.fingerprint,
                epoch: foreign.writer_epoch,
                seq: 0,
                kind: SealRecordKind::Sealed {
                    valid_until_ms: u64::MAX,
                },
                ..pending.key
            };
            f.blobs
                .with("test", "foreign_retention")
                .put_raw(
                    seal_namespace(&f.id(), mode),
                    &foreign_key.path(),
                    &serialize(&foreign).unwrap(),
                )
                .await
                .unwrap();
            assert_pair(&retained_service(&f).await, &f).await;
            f.blobs
                .with("test", "remove_matching_retention")
                .delete(seal_namespace(&f.id(), mode), &pending.key.path())
                .await
                .unwrap();
            let service = retained_service(&f).await;
            for field_mode in [AgentMode::Durable, AgentMode::Ephemeral] {
                assert_eq!(
                    service.retention(&f.id(), field_mode, None).await.unwrap(),
                    OplogRetention::FULL
                );
            }
            assert_eq!(
                service
                    .read_exact(&f.id(), mode, OplogIndex::INITIAL, 9, None)
                    .await
                    .unwrap(),
                f.original
            );
            let opposite_mode = match mode {
                AgentMode::Durable => AgentMode::Ephemeral,
                AgentMode::Ephemeral => AgentMode::Durable,
            };
            let mut opposite = pending.record.clone();
            opposite.metadata.agent_mode = opposite_mode;
            opposite.metadata.last_known_status.agent_mode = opposite_mode;
            opposite.metadata.last_known_status.total_linear_memory_size = 9876;
            f.blobs
                .with("test", "opposite_mode_status")
                .put_raw(
                    seal_namespace(&f.id(), opposite_mode),
                    &pending.key.path(),
                    &serialize(&opposite).unwrap(),
                )
                .await
                .unwrap();
            let observation = AgentObservationSink::new();
            observation.observe(
                f.indexed
                    .observe_agent("test", "status_marker", &f.id())
                    .await
                    .unwrap(),
            );
            assert!(
                seal.moved_status_for_observation(
                    &f.id(),
                    mode,
                    f.metadata.fingerprint,
                    &observation
                )
                .await
                .unwrap()
                .is_none(),
                "a marked-present status must not borrow an opposite-mode record"
            );
            assert!(rows(&f).await.is_empty());
        }
    }
}

#[test]
async fn retention_fallback_reuses_unmarked_read_authority_without_indexed_or_blob_queries() {
    use crate::services::oplog::rate_limited::RateLimitedOplogService;
    use crate::services::oplog::tests::ReadCountingIndexedStorage;
    use crate::services::oplog::{OplogReadObservation, OplogReadReceipt};
    use crate::services::resource_limits::ResourceLimitsDisabled;

    for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
        for exact in [false, true] {
            let indexed = Arc::new(ReadCountingIndexedStorage::new());
            let f = Fixture::with_mode(indexed.clone(), mode).await;
            let baseline = f.oplog_service().await;
            let service = RateLimitedOplogService::new(
                Arc::new(retained_service(&f).await),
                Arc::new(ResourceLimitsDisabled),
            );
            let start = OplogIndex::from_u64(2);
            indexed.reset();
            indexed.lifecycle_calls.lock().unwrap().clear();
            f.blobs.reset();
            let expected = if exact {
                baseline.read_exact(&f.id(), mode, start, 3, None).await
            } else {
                baseline.read_source(&f.id(), mode, start, 3, None).await
            }
            .unwrap();
            let baseline_indexed = indexed.reads();
            let baseline_blobs = f.blobs.reads();
            indexed.reset();
            indexed.lifecycle_calls.lock().unwrap().clear();
            f.blobs.reset();
            let receipt = OplogReadReceipt::default();
            let observation = Some(OplogReadObservation::Automatic(&receipt));
            let actual = if exact {
                service
                    .read_exact(&f.id(), mode, start, 3, observation)
                    .await
            } else {
                service
                    .read_source(&f.id(), mode, start, 3, observation)
                    .await
            }
            .unwrap();
            assert_eq!(actual, expected);
            assert_eq!(indexed.reads(), baseline_indexed);
            assert_eq!(f.blobs.reads(), baseline_blobs);
            let context = OplogReadContext::Attempt(receipt.attempt().unwrap());
            assert_eq!(
                service
                    .retention(&f.id(), mode, Some(context))
                    .await
                    .unwrap(),
                OplogRetention::FULL
            );
            assert_eq!(
                indexed.reads(),
                baseline_indexed,
                "retention reuses authority"
            );
            assert_eq!(f.blobs.reads(), baseline_blobs);
            assert!(indexed.lifecycle_calls.lock().unwrap().is_empty());
            assert!(f.blobs.seal_lists().is_empty());
            assert!(rows(&f).await.is_empty());

            indexed.reset();
            f.blobs.reset();
            let expected_tail = baseline.get_last_index(&f.id(), mode, None).await.unwrap();
            let baseline_indexed = indexed.reads();
            let baseline_blobs = f.blobs.reads();
            indexed.reset();
            f.blobs.reset();
            let tail_receipt = OplogReadReceipt::default();
            assert_eq!(
                service
                    .get_last_index_with_receipt(&f.id(), mode, &tail_receipt)
                    .await
                    .unwrap(),
                expected_tail
            );
            let context = OplogReadContext::Attempt(tail_receipt.attempt().unwrap());
            assert_eq!(
                service
                    .retention(&f.id(), mode, Some(context))
                    .await
                    .unwrap(),
                OplogRetention::FULL
            );
            assert_eq!(
                indexed.reads(),
                baseline_indexed,
                "tail receipt survives wrappers"
            );
            assert_eq!(f.blobs.reads(), baseline_blobs);
            assert!(f.blobs.seal_lists().is_empty());
        }
    }
}

#[test]
async fn retention_preserves_an_early_source_failure_without_another_authority_lookup() {
    use crate::services::oplog::tests::ReadCountingIndexedStorage;
    use crate::services::oplog::{OplogReadObservation, OplogReadReceipt};

    for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
        let indexed = Arc::new(ReadCountingIndexedStorage::new());
        let f = Fixture::with_mode(indexed.clone(), mode).await;
        let baseline = f.oplog_service().await;
        let service = retained_service(&f).await;
        indexed.set_read_error(Some(IndexedStorageError::Other(
            "source failed first".into(),
        )));
        for (start, count) in [(OplogIndex::INITIAL, 1), (OplogIndex::from_u64(2), 3)] {
            indexed.reset();
            let expected = baseline
                .read_exact(&f.id(), mode, start, count, None)
                .await
                .unwrap_err();
            let baseline_reads = indexed.reads();
            indexed.reset();
            indexed.lifecycle_calls.lock().unwrap().clear();
            f.blobs.reset();
            let receipt = OplogReadReceipt::default();
            let actual = service
                .read_exact(
                    &f.id(),
                    mode,
                    start,
                    count,
                    Some(OplogReadObservation::Automatic(&receipt)),
                )
                .await
                .unwrap_err();
            assert_eq!(actual.error, expected.error);
            assert!(receipt.attempt().is_none());
            assert_eq!(indexed.reads(), baseline_reads);
            assert!(indexed.lifecycle_calls.lock().unwrap().is_empty());
            assert_eq!(f.blobs.reads(), 0);
            assert!(f.blobs.seal_lists().is_empty());
        }
    }
}

#[test]
#[test_r::timeout("60s")]
async fn dependent_frozen_history_failures_confirm_authority_even_when_stderr_is_best_effort() {
    use crate::durable_host::last_error_with_reader;
    use crate::services::golem_config::GolemConfig;
    use crate::services::{HasConfig, HasOplogService};
    use golem_common::model::{AgentStatus, AgentStatusRecord};

    struct History {
        service: Arc<dyn OplogService>,
    }

    impl HasOplogService for History {
        fn oplog_service(&self) -> Arc<dyn OplogService> {
            self.service.clone()
        }
    }

    impl HasConfig for History {
        fn config(&self) -> Arc<GolemConfig> {
            Arc::new(GolemConfig::default())
        }
    }

    for restore in [false, true] {
        for stderr in [false, true] {
            let f = Fixture::new(Arc::new(InMemoryIndexedStorage::new())).await;
            put_pair(&f).await;
            let seal = f.service();
            let pending = seal
                .prepare(f.metadata.clone(), ShardEpoch(6))
                .await
                .unwrap()
                .unwrap();
            seal.remove_moved_copies(&pending).await.unwrap();
            assert!(seal.release(&pending).await.unwrap());
            let history = History {
                service: Arc::new(retained_service(&f).await),
            };
            let attempt = seal
                .begin_read_attempt(&f.id(), Some(AgentMode::Durable))
                .await
                .unwrap();
            let context = OplogReadContext::Attempt(&attempt);
            assert_eq!(
                context
                    .get_last_index(history.service.as_ref(), &f.id(), AgentMode::Durable)
                    .await
                    .unwrap(),
                OplogIndex::from_u64(9)
            );
            assert!(attempt.record().is_some());
            let (waiting, resume) =
                f.blobs
                    .pause_next_read_in(BlobStorageNamespace::CompressedOplog {
                        environment_id: f.id().environment_id(),
                        type_tag: f.id().agent_id.type_tag(),
                        agent_mode: AgentMode::Durable,
                        level: 0,
                    });
            let id = f.id();
            let reader = tokio::spawn(async move {
                let context = OplogReadContext::Attempt(&attempt);
                if stderr {
                    assert!(
                        context
                            .recover_stderr_logs(
                                &history,
                                &id,
                                AgentMode::Durable,
                                OplogIndex::from_u64(9),
                            )
                            .await
                            .is_empty()
                    );
                } else {
                    let status = AgentStatusRecord {
                        status: AgentStatus::Failed,
                        ..Default::default()
                    };
                    assert!(
                        last_error_with_reader(
                            &history,
                            &id,
                            AgentMode::Durable,
                            &status,
                            Some(context),
                        )
                        .await
                        .is_err()
                    );
                }
                attempt
            });
            waiting.await.unwrap();
            if restore {
                seal.unseal(&f.id(), ShardEpoch(6)).await.unwrap();
            }
            f.blobs.fail_next_read();
            resume.send(()).unwrap();
            let attempt = reader.await.unwrap();
            assert_eq!(
                seal.validate_read_attempt(&f.id(), &attempt).await.unwrap(),
                !restore,
                "a stable failure keeps its existing error/best-effort result; movement retries"
            );
        }
    }
}

fn cache_namespaces(f: &Fixture, fingerprint: AgentFingerprint) -> [KeyValueStorageNamespace; 4] {
    [
        KeyValueStorageNamespace::AgentStatus {
            owned_agent_id: f.id(),
            fingerprint,
        },
        KeyValueStorageNamespace::AgentStatusCheckpoint {
            owned_agent_id: f.id(),
            fingerprint,
        },
        KeyValueStorageNamespace::AgentInvocationResultIndex {
            owned_agent_id: f.id(),
            fingerprint,
        },
        KeyValueStorageNamespace::AgentDurableStreamSessionIndex {
            owned_agent_id: f.id(),
            fingerprint,
        },
    ]
}

async fn inject_late_caches(f: &Fixture, fingerprint: AgentFingerprint) {
    for namespace in cache_namespaces(f, fingerprint) {
        f.kv.with_entity("test", "late_cache", "cache")
            .set_raw(namespace, "core", b"late derived field")
            .await
            .unwrap();
    }
}

async fn assert_late_caches(f: &Fixture, fingerprint: AgentFingerprint, expected: [bool; 4]) {
    for (namespace, present) in cache_namespaces(f, fingerprint).into_iter().zip(expected) {
        assert_eq!(
            f.kv.with_entity("test", "late_cache", "cache")
                .get_raw(namespace, "core")
                .await
                .unwrap()
                .is_some(),
            present
        );
    }
}

#[test]
async fn unseal_collects_late_caches_and_retries_cleanup_after_its_indexed_commit() {
    let root = tempfile::TempDir::new().unwrap();
    for indexed in storages(&root).await {
        for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
            for direct_restore in [false, true] {
                for (label, skip, remaining) in [
                    ("remove", 0, [true; 4]),
                    ("remove", 3, [true, true, false, true]),
                    ("remove", 5, [false, true, false, true]),
                    ("clear", 0, [false, false, false, true]),
                ] {
                    let f = Fixture::with_mode(indexed.clone(), mode).await;
                    put_pair(&f).await;
                    let faults = KeyValueStorageFaults::default();
                    let kv = Arc::new(FaultInjectingKeyValueStorage::new(
                        f.kv.clone(),
                        faults.clone(),
                    ));
                    let seal = seal_with_kv(&f, kv);
                    let pending = seal
                        .prepare(f.metadata.clone(), ShardEpoch(6))
                        .await
                        .unwrap()
                        .unwrap();
                    seal.remove_moved_copies(&pending).await.unwrap();
                    assert!(seal.release(&pending).await.unwrap());
                    seal.claim_for_acquisition(&f.id(), mode, ShardEpoch(6))
                        .await
                        .unwrap();
                    let other = AgentFingerprint::new();
                    inject_late_caches(&f, f.metadata.fingerprint).await;
                    inject_late_caches(&f, other).await;
                    faults.fail_after(
                        label,
                        skip,
                        1,
                        KeyValueStorageError::other("cache removal unavailable"),
                    );
                    assert!(
                        seal.restore_record(
                            &f.id(),
                            ShardEpoch(6),
                            &pending.record,
                            OplogOpenPurpose::Delete
                        )
                        .await
                        .is_err()
                    );
                    assert!(
                        f.indexed
                            .observe_agent("test", "committed_restore", &f.id())
                            .await
                            .unwrap()
                            .has_data
                    );
                    assert_late_caches(&f, f.metadata.fingerprint, remaining).await;
                    assert!(
                        rows(&f).await.is_empty(),
                        "failed cleanup must precede retention restoration"
                    );
                    if direct_restore {
                        seal.restore_record(
                            &f.id(),
                            ShardEpoch(6),
                            &pending.record,
                            OplogOpenPurpose::Delete,
                        )
                        .await
                        .unwrap();
                    } else {
                        seal.unseal_record(
                            &f.id(),
                            ShardEpoch(6),
                            &pending.record,
                            OplogOpenPurpose::Delete,
                        )
                        .await
                        .unwrap();
                    }
                    assert_late_caches(&f, f.metadata.fingerprint, [false; 4]).await;
                    assert_late_caches(&f, other, [true; 4]).await;
                    assert_eq!(rows(&f).await.len(), 2);
                    assert_pair(&retained_service(&f).await, &f).await;
                }
            }
        }
    }
}

#[test]
async fn sealed_deletion_collects_late_caches_and_preserves_retry_after_cleanup_failure() {
    let root = tempfile::TempDir::new().unwrap();
    for indexed in storages(&root).await {
        for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
            for (label, skip, remaining) in [
                ("remove", 0, [true; 4]),
                ("remove", 3, [true, true, false, true]),
                ("remove", 5, [false, true, false, true]),
                ("clear", 0, [false, false, false, true]),
            ] {
                let f = Fixture::with_mode(indexed.clone(), mode).await;
                let faults = KeyValueStorageFaults::default();
                let kv = Arc::new(FaultInjectingKeyValueStorage::new(
                    f.kv.clone(),
                    faults.clone(),
                ));
                let seal = seal_with_kv(&f, kv);
                let pending = seal
                    .prepare(f.metadata.clone(), ShardEpoch(6))
                    .await
                    .unwrap()
                    .unwrap();
                seal.remove_moved_copies(&pending).await.unwrap();
                assert!(seal.release(&pending).await.unwrap());
                let other = AgentFingerprint::new();
                inject_late_caches(&f, f.metadata.fingerprint).await;
                inject_late_caches(&f, other).await;
                let oplog = f.oplog_service().await;
                let mut lifecycle = oplog.lock_lifecycle(&f.id().agent_id).await;
                faults.fail_after(
                    label,
                    skip,
                    1,
                    KeyValueStorageError::other("cache removal unavailable"),
                );
                assert!(
                    seal.delete_with_tombstone(
                        &mut lifecycle,
                        &f.id(),
                        mode,
                        f.metadata.fingerprint,
                        Some(ShardEpoch(6))
                    )
                    .await
                    .is_err()
                );
                assert_late_caches(&f, f.metadata.fingerprint, remaining).await;
                assert_eq!(
                    seal.delete_with_tombstone(
                        &mut lifecycle,
                        &f.id(),
                        mode,
                        f.metadata.fingerprint,
                        Some(ShardEpoch(6))
                    )
                    .await
                    .unwrap(),
                    DeletionOutcome::Completed
                );
                assert_late_caches(&f, f.metadata.fingerprint, [false; 4]).await;
                assert_late_caches(&f, other, [true; 4]).await;
            }
        }
    }
}

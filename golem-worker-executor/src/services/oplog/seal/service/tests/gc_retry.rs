use super::*;
use crate::services::oplog::tests::ReadCountingIndexedStorage;
use test_r::test;

#[test]
#[test_r::timeout("60s")]
async fn higher_epoch_gc_fences_a_published_delete_without_erasing_present_data() {
    use crate::services::oplog::OplogOpenPurpose;

    for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
        for previously_sealed in [false, true] {
            let indexed = Arc::new(ReadCountingIndexedStorage::new());
            let mut f = Fixture::with_mode(indexed.clone(), mode).await;
            let pending = if previously_sealed {
                Some(seal_fixture(&f).await)
            } else {
                None
            };
            f.register(7, true);
            if let Some(pending) = &pending {
                f.service()
                    .unseal_record(
                        &f.id(),
                        ShardEpoch(7),
                        &pending.record,
                        OplogOpenPurpose::Delete,
                    )
                    .await
                    .unwrap();
            } else {
                match mode {
                    AgentMode::Durable => {
                        f.service().claim(&f.id(), ShardEpoch(7)).await.unwrap();
                    }
                    AgentMode::Ephemeral => {
                        f.service()
                            .claim_ephemeral(&f.id(), ShardEpoch(7))
                            .await
                            .unwrap();
                    }
                }
            }
            let stale = f.service();
            f.scheduler.actions.lock().unwrap().clear();
            mature_collections(&mut f);
            let deleting = Arc::new(f.oplog_service().await);
            let (started, resume) = indexed.pause_next_delete_agent(false);
            let deletion = {
                let oplog = deleting.clone();
                let id = f.id();
                let fingerprint = f.metadata.fingerprint;
                tokio::spawn(async move {
                    oplog
                        .delete(
                            &mut oplog.lock_lifecycle(&id.agent_id).await,
                            &id,
                            mode,
                            fingerprint,
                            Some(ShardEpoch(7)),
                        )
                        .await
                })
            };
            started.await.unwrap();
            let records = list_records(f.blobs.as_ref(), &f.id(), mode, "test")
                .await
                .unwrap();
            let tombstone = records
                .iter()
                .find(|record| matches!(record.key.kind, SealRecordKind::Deleted { .. }))
                .unwrap();
            assert!(tombstone.admissible());
            assert_eq!(f.scheduler.actions.lock().unwrap().len(), 2);
            let before = indexed
                .observe_agent("test", "before_gc", &f.id())
                .await
                .unwrap();
            assert!(before.has_data);
            put_chunk_sentinel(&f, f.metadata.fingerprint).await;
            let seals: Vec<_> = records
                .iter()
                .filter(|record| matches!(record.key.kind, SealRecordKind::Sealed { .. }))
                .map(|record| record.key)
                .collect();
            let mut seal_bytes = Vec::new();
            for key in seals {
                seal_bytes.push((key, record_bytes(&f, &key.path()).await.unwrap()));
            }

            // A different executor has its own lifecycle gate and lease clock.
            f.shard = Arc::new(ShardServiceDefault::new());
            f.register(8, true);
            let collector = f.oplog_service().await;
            collector.collect_tombstone(&f.id(), mode).await.unwrap();
            assert!(record_bytes(&f, &tombstone.key.path()).await.is_none());
            let state = f
                .service()
                .indexed_state(&f.id(), mode, &SealManifest::new())
                .unwrap();
            assert_fence(&f, state.fence_namespace(), Some(ShardEpoch(8))).await;
            resume.send(()).unwrap();
            assert!(matches!(
                deletion.await.unwrap(),
                Err(OplogError::Fenced(_))
            ));
            assert_eq!(
                indexed
                    .observe_agent("test", "after_stale_delete", &f.id())
                    .await
                    .unwrap(),
                before
            );
            assert_eq!(
                collector
                    .read_source(&f.id(), mode, OplogIndex::INITIAL, 9)
                    .await
                    .unwrap(),
                f.original
            );
            assert_chunk_sentinel(&f, f.metadata.fingerprint, true).await;
            for (key, bytes) in seal_bytes {
                assert_eq!(record_bytes(&f, &key.path()).await, Some(bytes));
            }
            if let Some(pending) = pending {
                assert!(stale.deadline(&f.id(), ShardEpoch(7)).is_some());
                assert!(matches!(
                    stale
                        .unseal_record(
                            &f.id(),
                            ShardEpoch(7),
                            &pending.record,
                            OplogOpenPurpose::Delete,
                        )
                        .await,
                    Err(WorkerExecutorError::OplogFenced { .. })
                ));
                assert_eq!(
                    collector
                        .read_source(&f.id(), mode, OplogIndex::INITIAL, 9)
                        .await
                        .unwrap(),
                    f.original
                );
            }
            assert_fence(&f, state.fence_namespace(), Some(ShardEpoch(8))).await;
        }
    }
}

#[test]
async fn same_epoch_cancelled_delete_after_commit_is_collected_normally() {
    for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
        let indexed = Arc::new(ReadCountingIndexedStorage::new());
        let mut f = Fixture::with_mode(indexed.clone(), mode).await;
        let pending = seal_fixture(&f).await;
        mature_collections(&mut f);
        let oplog = Arc::new(f.oplog_service().await);
        let (committed, resume) = indexed.pause_next_delete_agent(true);
        let deleting = {
            let oplog = oplog.clone();
            let id = f.id();
            let fingerprint = f.metadata.fingerprint;
            tokio::spawn(async move {
                oplog
                    .delete(
                        &mut oplog.lock_lifecycle(&id.agent_id).await,
                        &id,
                        mode,
                        fingerprint,
                        Some(ShardEpoch(6)),
                    )
                    .await
            })
        };
        committed.await.unwrap();
        deleting.abort();
        assert!(deleting.await.unwrap_err().is_cancelled());
        drop(resume);
        assert!(
            !indexed
                .observe_agent("test", "committed", &f.id())
                .await
                .unwrap()
                .has_data
        );
        assert!(record_bytes(&f, &pending.key.path()).await.is_some());
        put_chunk_sentinel(&f, f.metadata.fingerprint).await;
        oplog.collect_tombstone(&f.id(), mode).await.unwrap();
        assert!(
            list_records(f.blobs.as_ref(), &f.id(), mode, "test")
                .await
                .unwrap()
                .is_empty()
        );
        assert_chunk_sentinel(&f, f.metadata.fingerprint, false).await;
        f.assert_epoch(&pending.state, None).await;
        assert!(!oplog.exists(&f.id(), mode).await.unwrap());
    }
}

#[test]
async fn stale_gc_claim_retries_without_deleting_objects_when_another_layer_has_a_higher_epoch() {
    let root = tempfile::TempDir::new().unwrap();
    for indexed in storages(&root).await {
        for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
            let mut f = Fixture::with_mode(indexed.clone(), mode).await;
            let pending = seal_fixture(&f).await;
            let tombstone = put_tombstone(&f, f.metadata.fingerprint, 6, 1).await;
            put_chunk_sentinel(&f, f.metadata.fingerprint).await;
            let namespace = pending
                .state
                .epoch_namespaces()
                .into_iter()
                .find(|namespace| *namespace != pending.state.fence_namespace())
                .unwrap();
            f.indexed
                .set_key_epoch(
                    "test",
                    "higher_other_layer",
                    namespace.clone(),
                    &f.id().storage_key(),
                    ShardEpoch(9),
                    KeyEpochScope::Namespaces(&[]),
                    false,
                )
                .await
                .unwrap();
            mature_collections(&mut f);
            f.register(8, true);
            let seal_bytes = record_bytes(&f, &pending.key.path()).await.unwrap();
            let tombstone_bytes = record_bytes(&f, &tombstone.path()).await.unwrap();
            let oplog = f.oplog_service().await;
            oplog.collect_tombstone(&f.id(), mode).await.unwrap();
            assert_eq!(
                record_bytes(&f, &pending.key.path()).await,
                Some(seal_bytes)
            );
            assert_eq!(
                record_bytes(&f, &tombstone.path()).await,
                Some(tombstone_bytes)
            );
            assert_chunk_sentinel(&f, f.metadata.fingerprint, true).await;
            f.assert_history(&pending.record).await;
            assert_fence(&f, namespace, Some(ShardEpoch(9))).await;
            assert_fence(&f, pending.state.fence_namespace(), None).await;
            assert_eq!(f.scheduler.actions.lock().unwrap().len(), 1);
            assert!(matches!(&f.scheduler.actions.lock().unwrap()[0],
                ScheduledAction::CollectTombstone { owned_agent_id, agent_mode }
                    if *owned_agent_id == f.id() && *agent_mode == mode));
        }
    }
}

#[test]
async fn raised_absent_gc_fence_is_removed_and_old_delete_cannot_reinsert_it() {
    let root = tempfile::TempDir::new().unwrap();
    for indexed in storages(&root).await {
        for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
            let mut f = Fixture::with_mode(indexed.clone(), mode).await;
            let pending = seal_fixture(&f).await;
            mature_collections(&mut f);
            let oplog = f.oplog_service().await;
            oplog
                .delete(
                    &mut oplog.lock_lifecycle(&f.id().agent_id).await,
                    &f.id(),
                    mode,
                    f.metadata.fingerprint,
                    Some(ShardEpoch(6)),
                )
                .await
                .unwrap();
            assert_fence(&f, pending.state.fence_namespace(), Some(ShardEpoch(6))).await;
            f.register(8, true);
            let collector = f.oplog_service().await;
            collector.collect_tombstone(&f.id(), mode).await.unwrap();
            f.assert_epoch(&pending.state, None).await;
            assert!(matches!(
                f.indexed
                    .delete_agent(
                        "test",
                        "old_delete_retry",
                        &pending.state,
                        Some(ShardEpoch(6)),
                        true,
                    )
                    .await,
                Err(IndexedStorageError::Fenced { actual: None, .. })
            ));
            f.assert_epoch(&pending.state, None).await;
            assert!(!collector.exists(&f.id(), mode).await.unwrap());
            assert!(
                list_records(f.blobs.as_ref(), &f.id(), mode, "test")
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
    }
}

#[test]
async fn invalid_tombstone_does_not_delimit_collection_regions() {
    let root = tempfile::TempDir::new().unwrap();
    for indexed in storages(&root).await {
        let mut f = Fixture::new(indexed).await;
        let pending = seal_fixture(&f).await;
        let invalid = SealRecordKey {
            epoch: ShardEpoch(6),
            seq: 1,
            kind: SealRecordKind::Deleted { valid_until_ms: 0 },
            ..pending.key
        };
        put_record(&f, invalid, b"inadmissible deletion").await;
        let valid = put_tombstone(&f, f.metadata.fingerprint, 7, 0).await;
        put_chunk_sentinel(&f, f.metadata.fingerprint).await;
        mature_collections(&mut f);
        f.register(7, true);
        let oplog = f.oplog_service().await;
        oplog
            .collect_tombstone(&f.id(), AgentMode::Durable)
            .await
            .unwrap();
        assert!(record_bytes(&f, &pending.key.path()).await.is_none());
        assert!(record_bytes(&f, &valid.path()).await.is_none());
        assert_eq!(
            record_bytes(&f, &invalid.path()).await.unwrap(),
            b"inadmissible deletion"
        );
        assert_chunk_sentinel(&f, f.metadata.fingerprint, false).await;
        f.assert_epoch(&pending.state, None).await;
    }
}

#[test]
async fn ordinary_unmarked_indexed_delete_does_not_list_seals_or_schedule_collection() {
    let root = tempfile::TempDir::new().unwrap();
    for indexed in storages(&root).await {
        for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
            let f = Fixture::with_mode(indexed.clone(), mode).await;
            let state = f
                .service()
                .indexed_state(&f.id(), mode, &SealManifest::new())
                .unwrap();
            f.indexed
                .delete_agent(
                    "test",
                    "remove_blob_manifests",
                    &state,
                    Some(ShardEpoch(6)),
                    false,
                )
                .await
                .unwrap();
            write_primary_entry(
                &f,
                &state,
                &create_entry(&f, f.metadata.fingerprint),
                ShardEpoch(6),
            )
            .await;
            f.indexed
                .set_key_epoch(
                    "test",
                    "ordinary_owning_epoch",
                    state.fence_namespace(),
                    &f.id().storage_key(),
                    ShardEpoch(6),
                    KeyEpochScope::Namespaces(&[]),
                    false,
                )
                .await
                .unwrap();
            let oplog = f.oplog_service().await;
            f.blobs.reset();
            oplog
                .delete(
                    &mut oplog.lock_lifecycle(&f.id().agent_id).await,
                    &f.id(),
                    mode,
                    f.metadata.fingerprint,
                    Some(ShardEpoch(6)),
                )
                .await
                .unwrap();
            assert!(f.blobs.seal_lists().is_empty());
            assert!(f.scheduler.actions.lock().unwrap().is_empty());
            assert!(
                !f.indexed
                    .observe_agent("test", "ordinary_deleted", &f.id())
                    .await
                    .unwrap()
                    .has_data
            );
            f.assert_epoch(&state, None).await;
        }
    }
}

#[test]
#[test_r::timeout("60s")]
async fn ordinary_ephemeral_delete_without_a_handle_claims_ownership_even_without_sealing() {
    let root = tempfile::TempDir::new().unwrap();
    for indexed in storages(&root).await {
        for sealing in [false, true] {
            for (stored, other_higher, owned) in [
                (None, false, true),
                (Some(5), false, true),
                (Some(6), false, true),
                (Some(7), false, true),
                (Some(6), true, true),
                (Some(6), false, false),
            ] {
                let mut f = Fixture::with_mode(indexed.clone(), AgentMode::Ephemeral).await;
                let state = f
                    .service()
                    .indexed_state(&f.id(), AgentMode::Ephemeral, &SealManifest::new())
                    .unwrap();
                let key = f.id().storage_key();
                f.indexed
                    .delete_agent("test", "reset", &state, None, false)
                    .await
                    .unwrap();
                let namespace = state.fence_namespace();
                f.indexed
                    .append(
                        "test",
                        "ordinary",
                        "entry",
                        namespace.clone(),
                        &key,
                        1,
                        vec![42],
                        None,
                    )
                    .await
                    .unwrap();
                if let Some(epoch) = stored {
                    f.indexed
                        .set_key_epoch(
                            "test",
                            "stored",
                            namespace.clone(),
                            &key,
                            ShardEpoch(epoch),
                            KeyEpochScope::Namespaces(&[]),
                            false,
                        )
                        .await
                        .unwrap();
                }
                if other_higher {
                    f.indexed
                        .set_key_epoch(
                            "test",
                            "other_mode",
                            IndexedStorageNamespace::CompressedOpLog {
                                owned_agent_id: f.id(),
                                agent_mode: AgentMode::Durable,
                                level: 73,
                            },
                            &key,
                            ShardEpoch(7),
                            KeyEpochScope::Namespaces(&[]),
                            false,
                        )
                        .await
                        .unwrap();
                }
                if !owned {
                    f.shard = Arc::new(ShardServiceDefault::new());
                }
                let memory = Arc::new(CollectionScheduler {
                    memory: (!sealing).then(InMemorySchedulerStorage::new),
                    ..Default::default()
                });
                let scheduler: Arc<dyn SchedulerService> = memory.clone();
                let mut seal = f.service();
                seal.scheduler = Arc::downgrade(&scheduler);
                assert_eq!(seal.enabled(), sealing);
                let oplog = f.oplog_service().await;
                put_chunk_sentinel(&f, f.metadata.fingerprint).await;
                f.blobs.reset();
                let result = seal
                    .delete_with_tombstone(
                        &mut oplog.lock_lifecycle(&f.id().agent_id).await,
                        &f.id(),
                        AgentMode::Ephemeral,
                        f.metadata.fingerprint,
                        None,
                    )
                    .await;
                let refused = stored == Some(7) || other_higher || !owned;
                if refused {
                    assert!(result.is_err(), "stale or unassigned deletion must refuse");
                } else {
                    assert_eq!(result.unwrap(), (true, Some(ShardEpoch(6))));
                }
                assert!(f.blobs.seal_lists().is_empty());
                assert!(memory.times.lock().unwrap().is_empty());
                assert_eq!(
                    f.indexed
                        .read("test", "after", "entry", namespace, &key, 1, 1)
                        .await
                        .unwrap(),
                    if refused { vec![(1, vec![42])] } else { vec![] }
                );
                assert_fence(
                    &f,
                    state.fence_namespace(),
                    if refused {
                        stored.map(ShardEpoch)
                    } else {
                        None
                    },
                )
                .await;
                assert_chunk_sentinel(&f, f.metadata.fingerprint, refused).await;
            }
        }
    }
}

#[test]
#[test_r::timeout("30s")]
async fn deletion_schedules_before_put_and_reschedules_from_the_listed_timestamp() {
    let indexed = Arc::new(ReadCountingIndexedStorage::new());
    let f = Fixture::new(indexed.clone()).await;
    let recording = Arc::new(CollectionScheduler::default());
    let scheduler: Arc<dyn SchedulerService> = recording.clone();
    let mut seal = f.service();
    seal.scheduler = Arc::downgrade(&scheduler);
    let oplog = Arc::new(f.oplog_service().await);
    let (publishing, resume_put) = f.blobs.pause_next_conditional_put(false);
    let (deleting, resume_delete) = indexed.pause_next_delete_agent(false);
    let deletion = {
        let oplog = oplog.clone();
        let id = f.id();
        let fingerprint = f.metadata.fingerprint;
        tokio::spawn(async move {
            seal.delete_with_tombstone(
                &mut oplog.lock_lifecycle(&id.agent_id).await,
                &id,
                AgentMode::Durable,
                fingerprint,
                Some(ShardEpoch(6)),
            )
            .await
        })
    };
    publishing.await.unwrap();
    assert_eq!(recording.times.lock().unwrap().len(), 1);
    assert!(
        list_records(f.blobs.as_ref(), &f.id(), AgentMode::Durable, "test")
            .await
            .unwrap()
            .is_empty()
    );
    resume_put.send(()).unwrap();
    deleting.await.unwrap();
    let records = list_records(f.blobs.as_ref(), &f.id(), AgentMode::Durable, "test")
        .await
        .unwrap();
    assert_eq!(records.len(), 1);
    let tombstone = &records[0];
    let SealRecordKind::Deleted { valid_until_ms } = tombstone.key.kind else {
        panic!("deletion must publish a tombstone");
    };
    let first_safe = UNIX_EPOCH
        + Duration::from_millis(valid_until_ms)
        + f.config.server_commit_bound
        + f.config.skew_margin * 2;
    assert!(tombstone.admissible());
    let timestamp: prost_types::Timestamp = tombstone.entry.last_modified_at.into();
    let modified = UNIX_EPOCH
        + Duration::from_secs(u64::try_from(timestamp.seconds).unwrap())
        + Duration::from_nanos(u64::try_from(timestamp.nanos).unwrap());
    let delay = f.config.shard_lease_max_ttl
        + f.config.seal_put_timeout
        + f.config.server_commit_bound
        + f.config.skew_margin * 2;
    assert_eq!(
        *recording.times.lock().unwrap(),
        vec![
            jiff::Timestamp::try_from(first_safe).unwrap(),
            jiff::Timestamp::try_from(modified + delay).unwrap(),
        ]
    );
    deletion.abort();
    assert!(deletion.await.unwrap_err().is_cancelled());
    drop(resume_delete);
    assert!(
        f.indexed
            .observe_agent("test", "delete_not_committed", &f.id())
            .await
            .unwrap()
            .has_data
    );
}

#[test]
async fn gc_retry_after_recreation_preserves_new_incarnation() {
    let root = tempfile::TempDir::new().unwrap();
    for indexed in storages(&root).await {
        for failure in 0..3 {
            let mut f = Fixture::new(indexed.clone()).await;
            let pending = seal_fixture(&f).await;
            let a = f.metadata.fingerprint;
            mature_collections(&mut f);
            let oplog = f.oplog_service().await;
            oplog
                .delete(
                    &mut oplog.lock_lifecycle(&f.id().agent_id).await,
                    &f.id(),
                    AgentMode::Durable,
                    a,
                    Some(ShardEpoch(6)),
                )
                .await
                .unwrap();
            put_chunk_sentinel(&f, a).await;
            let tombstones = list_records(f.blobs.as_ref(), &f.id(), f.metadata.agent_mode, "test")
                .await
                .unwrap();
            assert_eq!(tombstones.len(), 1);
            assert!(matches!(
                tombstones[0].key.kind,
                SealRecordKind::Deleted { .. }
            ));
            match failure {
                0 => f.blobs.fail_next_delete_dir(),
                1 => f.blobs.fail_next_delete(),
                2 => f.blobs.fail_delete_after_commit(0),
                _ => unreachable!(),
            }
            assert!(matches!(
                oplog
                    .collect_tombstone(&f.id(), f.metadata.agent_mode)
                    .await,
                Err(OplogError::Maintenance(_))
            ));
            assert_eq!(
                record_bytes(&f, &tombstones[0].key.path()).await.is_some(),
                failure != 2,
                "the injected failure must hit the intended GC boundary"
            );

            let b = AgentFingerprint::new();
            f.register(7, true);
            write_primary_entry(&f, &pending.state, &create_entry(&f, b), ShardEpoch(7)).await;
            put_chunk_sentinel(&f, b).await;
            assert_eq!(
                f.service().indexed_identity(&f.id()).await.unwrap(),
                Some(b)
            );

            let restarted = f.oplog_service().await;
            restarted
                .collect_tombstone(&f.id(), f.metadata.agent_mode)
                .await
                .unwrap();
            restarted
                .collect_tombstone(&f.id(), f.metadata.agent_mode)
                .await
                .unwrap();
            assert!(
                list_records(f.blobs.as_ref(), &f.id(), f.metadata.agent_mode, "test")
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert_chunk_sentinel(&f, a, false).await;
            assert_chunk_sentinel(&f, b, true).await;
            assert_eq!(
                f.service().indexed_identity(&f.id()).await.unwrap(),
                Some(b)
            );
            assert!(matches!(
                f.service().state(&f.id()).await.unwrap(),
                AgentSealState::Present
            ));
            assert_fence(&f, pending.state.fence_namespace(), Some(ShardEpoch(7))).await;
            assert_eq!(
                restarted
                    .read_source(&f.id(), AgentMode::Durable, OplogIndex::INITIAL, 1)
                    .await
                    .unwrap(),
                BTreeMap::from([(OplogIndex::INITIAL, create_entry(&f, b))])
            );
        }
    }
}

#[test]
async fn gc_trimmed_marker_pin_preserves_moved_data_in_both_modes() {
    let root = tempfile::TempDir::new().unwrap();
    for indexed in storages(&root).await {
        for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
            let mut f = Fixture::with_mode(indexed.clone(), mode).await;
            f.put_promise(3, Some(vec![17])).await;
            f.archive(1)
                .open(&f.id(), mode, None, f.metadata.fingerprint)
                .await
                .unwrap()
                .drop_prefix(OplogIndex::from_u64(3))
                .await
                .unwrap();
            let seal = f.service();
            let pending = seal
                .prepare(f.metadata.clone(), ShardEpoch(6))
                .await
                .unwrap()
                .unwrap();
            seal.remove_moved_copies(&pending).await.unwrap();
            f.register(7, true);
            match mode {
                AgentMode::Durable => seal.claim(&f.id(), ShardEpoch(7)).await.unwrap().has_data,
                AgentMode::Ephemeral => seal.claim_ephemeral(&f.id(), ShardEpoch(7)).await.unwrap(),
            };
            assert_eq!(f.service().indexed_identity(&f.id()).await.unwrap(), None);
            let before = f
                .indexed
                .observe_agent("test", "before_gc", &f.id())
                .await
                .unwrap();
            let marker = match mode {
                AgentMode::Durable => before.durable_marker,
                AgentMode::Ephemeral => before.ephemeral_marker,
            }
            .unwrap();
            assert_eq!(marker.fingerprint, f.metadata.fingerprint);
            let tombstone = put_tombstone(&f, f.metadata.fingerprint, 7, 0).await;
            let foreign = SealRecordKey {
                fingerprint: AgentFingerprint::new(),
                epoch: ShardEpoch(8),
                seq: 0,
                kind: SealRecordKind::Sealed { valid_until_ms: 0 },
                ..pending.key
            };
            put_record(&f, foreign, b"inadmissible foreign seal").await;
            put_chunk_sentinel(&f, f.metadata.fingerprint).await;
            let original = record_bytes(&f, &pending.key.path()).await.unwrap();
            mature_collections(&mut f);
            let restarted = f.oplog_service().await;
            restarted
                .collect_tombstone(&f.id(), f.metadata.agent_mode)
                .await
                .unwrap();
            restarted
                .collect_tombstone(&f.id(), f.metadata.agent_mode)
                .await
                .unwrap();
            assert!(record_bytes(&f, &tombstone.path()).await.is_none());
            assert_eq!(record_bytes(&f, &pending.key.path()).await, Some(original));
            assert_eq!(
                record_bytes(&f, &foreign.path()).await.unwrap(),
                b"inadmissible foreign seal"
            );
            assert_chunk_sentinel(&f, f.metadata.fingerprint, true).await;
            assert_eq!(
                f.indexed
                    .observe_agent("test", "after_gc", &f.id())
                    .await
                    .unwrap(),
                before
            );
            assert_fence(&f, pending.state.fence_namespace(), Some(ShardEpoch(7))).await;
            assert_eq!(
                f.service()
                    .completed_promise(f.id().environment_id(), &f.promise(3))
                    .await
                    .unwrap(),
                Some(vec![17])
            );
        }
    }
}

#[test]
async fn same_epoch_marker_replacement_rejects_obsolete_proof() {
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
            let before = indexed
                .observe_agent("test", "original", &f.id())
                .await
                .unwrap();
            let original = match mode {
                AgentMode::Durable => before.durable_marker,
                AgentMode::Ephemeral => before.ephemeral_marker,
            }
            .unwrap();
            let winner = AgentFingerprint::new();
            indexed
                .mark_sealed(
                    "test",
                    "winner",
                    &pending.state,
                    ShardEpoch(6),
                    winner,
                    Some(original),
                )
                .await
                .unwrap();
            let committed = indexed
                .observe_agent("test", "winner", &f.id())
                .await
                .unwrap();
            indexed
                .mark_sealed(
                    "test",
                    "winner_retry",
                    &pending.state,
                    ShardEpoch(6),
                    winner,
                    Some(original),
                )
                .await
                .unwrap();
            for stale_target in [f.metadata.fingerprint, AgentFingerprint::new()] {
                assert!(
                    indexed
                        .mark_sealed(
                            "test",
                            "obsolete_proof",
                            &pending.state,
                            ShardEpoch(6),
                            stale_target,
                            Some(original)
                        )
                        .await
                        .is_err()
                );
                assert_eq!(
                    indexed
                        .observe_agent("test", "unchanged", &f.id())
                        .await
                        .unwrap(),
                    committed
                );
            }
        }
    }
}

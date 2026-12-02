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
use crate::storage::indexed::{AgentObservationSink, KeyEpochScope, ObservedRead};
use golem_common::model::agent::AgentMode;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::{AgentId, OwnedAgentId};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{Connection, Executor};
use test_r::test;

fn oplog_namespace(agent_id: &str) -> IndexedStorageNamespace {
    IndexedStorageNamespace::OpLog {
        owned_agent_id: OwnedAgentId::new(
            EnvironmentId(uuid::Uuid::from_u128(1)),
            &crate::test_agent_id(agent_id),
        ),
        agent_mode: AgentMode::Durable,
    }
}

async fn sqlite_storage(database: String) -> SqliteIndexedStorage {
    SqliteIndexedStorage::configured(
        &DbSqliteConfig {
            database,
            max_connections: 1,
            foreign_keys: false,
        },
        3,
        3,
    )
    .await
    .unwrap()
}

fn sealed_fingerprint() -> golem_common::model::AgentFingerprint {
    golem_common::model::AgentFingerprint(uuid::Uuid::from_u128(42))
}

async fn claim_unseal_epoch(storage: &dyn IndexedStorage, state: &AgentIndexedState, epoch: u64) {
    storage
        .set_key_epoch(
            "test",
            "claim_unseal",
            state.fence_namespace(),
            &state.owned_agent_id.storage_key(),
            ShardEpoch(epoch),
            crate::storage::indexed::KeyEpochScope::Namespaces(&[]),
            false,
        )
        .await
        .unwrap();
}

fn sealed_state(agent_mode: AgentMode) -> AgentIndexedState {
    AgentIndexedState {
        owned_agent_id: OwnedAgentId::new(
            EnvironmentId(uuid::Uuid::from_u128(1)),
            &AgentId::from_parts(7, 1),
        ),
        agent_mode,
        compressed_layers: 1,
        manifests: BTreeMap::from([(2, vec![(9, Bytes::from_static(b"manifest"))].into())]),
    }
}

#[test]
async fn agent_lookup_plans_use_primary_key_for_configured_namespaces() {
    let tempdir = tempfile::tempdir().unwrap();
    let storage = sqlite_storage(
        tempdir
            .path()
            .join("agent-plan.db")
            .to_string_lossy()
            .into(),
    )
    .await;
    // Isolate the primary key from the redundant namespace/key secondary index.
    storage
        .pool
        .with_rw("test", "primary_key_only")
        .execute(sqlx::query("DROP INDEX idx_key;"))
        .await
        .unwrap();
    storage.pool.with_rw("test", "seed_plan").execute(sqlx::query(
            "WITH RECURSIVE agents(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM agents WHERE n < 2048), namespaces(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM namespaces WHERE n < 16) INSERT INTO index_storage (namespace, key, id, value) SELECT 'unconfigured-' || namespaces.n, 'other-agent-' || agents.n, 1, x'01' FROM agents CROSS JOIN namespaces;",
        )).await.unwrap();
    let state = sealed_state(AgentMode::Durable);
    let key = state.owned_agent_id.storage_key();
    // Configured rows need no epoch record to participate in agent-wide operations.
    for (namespace, row_key, present) in [
        ("unconfigured-level", key.clone(), false),
        ("durable-worker-staged-oplog", key.clone(), true),
        ("ephemeral-worker-b2-oplog-present", key.clone(), true),
        ("durable-worker-c2-oplog", key.clone(), true),
        ("unconfigured-level", format!("{key}$neighbor"), false),
    ] {
        storage.pool.with_rw("test", "seed_target").execute(sqlx::query(
                "INSERT INTO index_storage (namespace, key, id, value) VALUES (?, ?, 1, x'01');",
            ).bind(namespace).bind(&row_key)).await.unwrap();
        storage
            .pool
            .with_rw("test", "analyze")
            .execute(sqlx::query("ANALYZE index_storage;"))
            .await
            .unwrap();
        for (lookup, expected) in [(key.as_str(), present), ("absent-agent", false)] {
            let (found, durable, ephemeral): (bool, Option<Vec<u8>>, Option<Vec<u8>>) = storage
                .pool
                .with_ro("test", "presence")
                .fetch_one_as(
                    sqlx::query_as(OBSERVE_AGENT_QUERY)
                        .bind(lookup)
                        .bind(&storage.agent_namespaces),
                )
                .await
                .unwrap();
            assert_eq!(found, expected);
            assert_eq!(durable, None);
            assert_eq!(ephemeral, None);
            for query in [
                OBSERVE_AGENT_QUERY,
                AGENT_HAS_DATA_QUERY,
                AGENT_ROWS_QUERY,
                DELETE_AGENT_ROWS_QUERY,
            ] {
                let explain = format!("EXPLAIN QUERY PLAN {query}");
                let plan: Vec<(i64, i64, i64, String)> = storage
                    .pool
                    .with_ro("test", "agent_plan")
                    .fetch_all_as(
                        sqlx::query_as(&explain)
                            .bind(lookup)
                            .bind(&storage.agent_namespaces),
                    )
                    .await
                    .unwrap();
                let details = plan
                    .iter()
                    .map(|row| row.3.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(
                    details.contains("sqlite_autoindex_index_storage_1 (namespace=? AND key=?)"),
                    "{query}: {details}"
                );
                assert!(
                    !details.contains("SCAN index_storage"),
                    "{query}: {details}"
                );
            }
        }
        assert_eq!(
            storage
                .observe_agent("test", "public_presence", &state.owned_agent_id)
                .await
                .unwrap()
                .has_data,
            present
        );
        let rows: Vec<(String, String, i64, Vec<u8>)> = storage
            .pool
            .with_ro("test", "unseal_rows")
            .fetch_all_as(
                sqlx::query_as(AGENT_ROWS_QUERY)
                    .bind(&key)
                    .bind(&storage.agent_namespaces),
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), usize::from(present));
        let deleted = storage
            .pool
            .with_rw("test", "release_delete")
            .execute(
                sqlx::query(DELETE_AGENT_ROWS_QUERY)
                    .bind(&key)
                    .bind(&storage.agent_namespaces),
            )
            .await
            .unwrap();
        assert_eq!(deleted.rows_affected(), u64::from(present));
        storage
            .pool
            .with_rw("test", "cleanup_target")
            .execute(
                sqlx::query("DELETE FROM index_storage WHERE namespace = ? AND key = ?;")
                    .bind(namespace)
                    .bind(row_key),
            )
            .await
            .unwrap();
    }
}

#[test]
async fn manifest_presence_without_epoch_blocks_absence_and_is_cleaned_agent_wide() {
    let tempdir = tempfile::tempdir().unwrap();
    let storage = sqlite_storage(
        tempdir
            .path()
            .join("manifest-presence.db")
            .to_string_lossy()
            .into(),
    )
    .await;
    let mut state = sealed_state(AgentMode::Durable);
    state.manifests.clear();
    let key = state.owned_agent_id.storage_key();
    storage.pool.with_rw("test", "seed_presence").execute(sqlx::query(
            "INSERT INTO index_storage (namespace, key, id, value) VALUES ('ephemeral-worker-b2-oplog-present', ?, 0, x'');",
        ).bind(&key)).await.unwrap();
    let claim = storage
        .set_key_epoch(
            "test",
            "claim",
            state.fence_namespace(),
            &key,
            ShardEpoch(5),
            KeyEpochScope::Agent,
            false,
        )
        .await
        .unwrap();
    assert!(claim.has_data);
    for read in [
        ObservedRead::Exists,
        ObservedRead::Length,
        ObservedRead::Range(0, 9),
        ObservedRead::First,
        ObservedRead::Last,
        ObservedRead::LastId,
        ObservedRead::Closest(1),
    ] {
        let sink = AgentObservationSink::new();
        storage
            .observed_read(
                "test",
                "embedded_presence",
                state.primary_namespace(),
                &key,
                read,
                &sink,
            )
            .await
            .unwrap();
        assert!(sink.first().unwrap().has_data);
    }
    assert!(
        !storage
            .remove_key_epoch_if_empty(
                "test",
                "keep_fence",
                state.fence_namespace(),
                &key,
                ShardEpoch(5)
            )
            .await
            .unwrap()
    );
    assert_eq!(
        storage
            .unseal_agent(
                "test",
                "do_not_overwrite",
                &state,
                ShardEpoch(5),
                ShardEpoch(5),
                SystemTime::now() + Duration::from_secs(60),
                sealed_fingerprint()
            )
            .await
            .unwrap(),
        UnsealAgentResult::AlreadyPresent
    );
    assert_eq!(
        storage
            .release_agent("test", "release_presence", &state, ShardEpoch(5))
            .await
            .unwrap(),
        ReleaseAgentResult::Released
    );
    assert!(
        !storage
            .observe_agent("test", "released", &state.owned_agent_id)
            .await
            .unwrap()
            .has_data
    );
    assert_eq!(
        storage.empty_database_epochs().await.unwrap(),
        Some(Vec::new())
    );
    storage
        .append(
            "test",
            "unfenced",
            "entry",
            state.manifest_namespace(2),
            &key,
            1,
            vec![1],
            WriteFence::Unfenced,
        )
        .await
        .unwrap();
    storage
        .delete_agent("test", "delete_unfenced", &state, DeleteFence::Unfenced)
        .await
        .unwrap();
    assert_eq!(
        storage.empty_database_epochs().await.unwrap(),
        Some(Vec::new())
    );
}

#[test]
async fn committed_unseal_retry_preserves_generation_without_writes_after_deadline() {
    let tempdir = tempfile::tempdir().unwrap();
    let storage = sqlite_storage(
        tempdir
            .path()
            .join("read-only-retry.db")
            .to_string_lossy()
            .into(),
    )
    .await;
    let state = sealed_state(AgentMode::Durable);
    claim_unseal_epoch(&storage, &state, 7).await;
    assert_eq!(
        storage
            .unseal_agent(
                "test",
                "restore",
                &state,
                ShardEpoch(7),
                ShardEpoch(6),
                SystemTime::now() + Duration::from_secs(30),
                sealed_fingerprint(),
            )
            .await
            .unwrap(),
        UnsealAgentResult::Unsealed
    );
    let before = storage
        .observe_agent("test", "before", &state.owned_agent_id)
        .await
        .unwrap();
    assert!(before.has_data && before.durable_marker.is_some());
    for table in ["index_storage", "indexed_key_epoch"] {
        for operation in ["INSERT", "UPDATE", "DELETE"] {
            let sql = format!(
                "CREATE TRIGGER reject_{table}_{operation} BEFORE {operation} ON {table} BEGIN SELECT RAISE(ABORT, 'committed retry must not write'); END;"
            );
            storage
                .pool
                .with_rw("test", "reject_writes")
                .execute(sqlx::query(&sql))
                .await
                .unwrap();
        }
    }
    storage
        .mark_sealed(
            "test",
            "read_only_mark_retry",
            &state,
            ShardEpoch(7),
            sealed_fingerprint(),
            None,
        )
        .await
        .unwrap();
    for deadline in [UNIX_EPOCH, UNIX_EPOCH - Duration::from_secs(1)] {
        assert_eq!(
            storage
                .unseal_agent(
                    "test",
                    "retry",
                    &state,
                    ShardEpoch(7),
                    ShardEpoch(6),
                    deadline,
                    sealed_fingerprint(),
                )
                .await
                .unwrap(),
            UnsealAgentResult::Unsealed
        );
        assert_eq!(
            storage
                .observe_agent("test", "after", &state.owned_agent_id)
                .await
                .unwrap(),
            before
        );
    }
}

#[test]
async fn release_checks_all_modes_and_levels_and_preserves_independent_stages() {
    let tempdir = tempfile::tempdir().unwrap();
    let storage = sqlite_storage(tempdir.path().join("release.db").to_string_lossy().into()).await;
    let state = sealed_state(AgentMode::Durable);
    let key = state.owned_agent_id.storage_key();
    let epoch = ShardEpoch(5);
    for namespace in state.epoch_namespaces() {
        storage
            .set_key_epoch(
                "test",
                "seed",
                namespace,
                &key,
                epoch,
                crate::storage::indexed::KeyEpochScope::Namespaces(&[]),
                false,
            )
            .await
            .unwrap();
    }
    for (level, entries) in &state.manifests {
        storage
            .append_many(
                "test",
                "seed",
                "manifest",
                &state.manifest_namespace(*level),
                &key,
                entries.clone(),
                WriteFence::Epoch(epoch),
            )
            .await
            .unwrap();
    }
    storage
        .mark_sealed("test", "seed", &state, epoch, sealed_fingerprint(), None)
        .await
        .unwrap();
    let extra = IndexedStorageNamespace::CompressedOpLog {
        owned_agent_id: state.owned_agent_id.clone(),
        agent_mode: AgentMode::Ephemeral,
        level: 2,
    };
    storage
        .set_key_epoch(
            "test",
            "epoch",
            extra.clone(),
            &key,
            ShardEpoch(6),
            crate::storage::indexed::KeyEpochScope::Namespaces(&[]),
            false,
        )
        .await
        .unwrap();
    assert!(matches!(
        storage
            .release_agent("test", "release", &state, epoch)
            .await,
        Err(IndexedStorageError::Fenced {
            actual: Some(ShardEpoch(6)),
            ..
        })
    ));
    assert!(
        storage
            .exists("test", "exists", state.marker_namespace(), &key)
            .await
            .unwrap()
    );
    storage
        .delete_with_epoch(
            "test",
            "delete",
            extra.clone(),
            &key,
            DeleteFence::Assert(ShardEpoch(6)),
        )
        .await
        .unwrap();
    storage
        .append(
            "test",
            "append",
            "entry",
            extra.clone(),
            &key,
            1,
            vec![1],
            WriteFence::Unfenced,
        )
        .await
        .unwrap();
    assert_eq!(
        storage
            .release_agent("test", "release", &state, epoch)
            .await
            .unwrap(),
        ReleaseAgentResult::NotReleased
    );
    storage.delete("test", "delete", extra, &key).await.unwrap();

    let extra_manifest = IndexedStorageNamespace::BlobOplogManifest {
        owned_agent_id: state.owned_agent_id.clone(),
        agent_mode: AgentMode::Ephemeral,
        level: 2,
    };
    storage
        .append(
            "test",
            "append",
            "manifest",
            extra_manifest.clone(),
            &key,
            9,
            b"manifest".to_vec(),
            WriteFence::Unfenced,
        )
        .await
        .unwrap();
    assert_eq!(
        storage
            .release_agent("test", "release", &state, epoch)
            .await
            .unwrap(),
        ReleaseAgentResult::NotReleased
    );
    storage
        .delete("test", "delete", extra_manifest, &key)
        .await
        .unwrap();

    let stage = IndexedStorageNamespace::StagedOpLog {
        owned_agent_id: state.owned_agent_id.clone(),
        agent_mode: AgentMode::Ephemeral,
    };
    let stage_key = format!(
        "{}/{}",
        state.owned_agent_id.environment_id,
        uuid::Uuid::from_u128(55)
    );
    storage
        .set_key_epoch(
            "test",
            "epoch",
            stage.clone(),
            &stage_key,
            ShardEpoch(4),
            crate::storage::indexed::KeyEpochScope::Namespaces(&[]),
            false,
        )
        .await
        .unwrap();
    storage
        .append(
            "test",
            "stage",
            "entry",
            stage.clone(),
            &stage_key,
            1,
            vec![1],
            WriteFence::Epoch(ShardEpoch(4)),
        )
        .await
        .unwrap();
    let mut mismatched = state.clone();
    mismatched
        .manifests
        .insert(2, vec![(9, Bytes::from_static(b"wrong"))].into());
    assert_eq!(
        storage
            .release_agent("test", "release", &mismatched, epoch)
            .await
            .unwrap(),
        ReleaseAgentResult::NotReleased
    );
    assert_eq!(
        storage
            .release_agent("test", "release", &state, epoch)
            .await
            .unwrap(),
        ReleaseAgentResult::Released
    );
    assert!(
        storage
            .exists("test", "stage_preserved", stage.clone(), &stage_key)
            .await
            .unwrap()
    );
    storage
        .delete("test", "discard", stage, &stage_key)
        .await
        .unwrap();
    assert!(storage.empty_database_epochs().await.unwrap().is_some());
    assert_eq!(
        storage
            .release_agent("test", "retry_release", &state, epoch)
            .await
            .unwrap(),
        ReleaseAgentResult::Released
    );
}

#[test]
async fn unseal_raises_bare_epochs_and_retained_delete_fences_old_owners() {
    let tempdir = tempfile::tempdir().unwrap();
    let storage = sqlite_storage(tempdir.path().join("unseal.db").to_string_lossy().into()).await;
    let state = sealed_state(AgentMode::Ephemeral);
    let key = state.owned_agent_id.storage_key();
    let old_namespace = IndexedStorageNamespace::CompressedOpLog {
        owned_agent_id: state.owned_agent_id.clone(),
        agent_mode: AgentMode::Durable,
        level: 2,
    };
    storage
        .set_key_epoch(
            "test",
            "epoch",
            old_namespace.clone(),
            &key,
            ShardEpoch(2),
            crate::storage::indexed::KeyEpochScope::Namespaces(&[]),
            false,
        )
        .await
        .unwrap();
    let deadline = SystemTime::now() + Duration::from_secs(60);
    claim_unseal_epoch(&storage, &state, 5).await;
    assert_eq!(
        storage
            .unseal_agent(
                "test",
                "restore",
                &state,
                ShardEpoch(5),
                ShardEpoch(4),
                deadline,
                sealed_fingerprint(),
            )
            .await
            .unwrap(),
        UnsealAgentResult::Unsealed
    );
    storage
        .mark_sealed(
            "test",
            "mark",
            &state,
            ShardEpoch(5),
            sealed_fingerprint(),
            None,
        )
        .await
        .unwrap();
    let (raised,): (i64,) = storage
        .pool
        .with_ro("test", "raised_epoch")
        .fetch_one_as(
            sqlx::query_as("SELECT epoch FROM indexed_key_epoch WHERE namespace = ? AND key = ?;")
                .bind(SqliteIndexedStorage::namespace(old_namespace.clone()))
                .bind(&key),
        )
        .await
        .unwrap();
    assert_eq!(raised, 5);
    assert!(matches!(
        storage
            .mark_sealed(
                "test",
                "mark",
                &state,
                ShardEpoch(4),
                sealed_fingerprint(),
                None
            )
            .await,
        Err(IndexedStorageError::Fenced { .. })
    ));
    assert_eq!(
        storage
            .unseal_agent(
                "test",
                "restore",
                &state,
                ShardEpoch(5),
                ShardEpoch(4),
                UNIX_EPOCH,
                sealed_fingerprint(),
            )
            .await
            .unwrap(),
        UnsealAgentResult::Unsealed
    );
    assert!(
        !storage
            .remove_key_epoch_if_empty("test", "gc", old_namespace.clone(), &key, ShardEpoch(5))
            .await
            .unwrap()
    );
    storage
        .delete_with_epoch(
            "test",
            "delete_seal",
            state.fence_namespace(),
            &key,
            DeleteFence::RetainFence(ShardEpoch(5)),
        )
        .await
        .unwrap();
    assert!(
        !storage
            .exists("test", "exists", state.marker_namespace(), &key)
            .await
            .unwrap()
    );
    assert_eq!(
        storage
            .unseal_agent(
                "test",
                "changed_rows",
                &state,
                ShardEpoch(5),
                ShardEpoch(4),
                deadline,
                sealed_fingerprint(),
            )
            .await
            .unwrap(),
        UnsealAgentResult::AlreadyPresent
    );
    storage
        .release_agent("test", "release", &state, ShardEpoch(5))
        .await
        .unwrap();
    storage
        .delete_with_epoch(
            "test",
            "delete",
            state.fence_namespace(),
            &key,
            DeleteFence::RetainFence(ShardEpoch(6)),
        )
        .await
        .unwrap();
    storage
        .delete_with_epoch(
            "test",
            "retry",
            state.fence_namespace(),
            &key,
            DeleteFence::RetainFence(ShardEpoch(6)),
        )
        .await
        .unwrap();
    assert!(matches!(
        storage
            .unseal_agent(
                "test",
                "restore",
                &state,
                ShardEpoch(5),
                ShardEpoch(4),
                deadline,
                sealed_fingerprint(),
            )
            .await,
        Err(IndexedStorageError::Fenced {
            actual: Some(ShardEpoch(6)),
            ..
        })
    ));
    assert!(
        !storage
            .remove_key_epoch_if_empty("test", "gc", state.fence_namespace(), &key, ShardEpoch(5))
            .await
            .unwrap()
    );
    assert!(
        storage
            .remove_key_epoch_if_empty("test", "gc", state.fence_namespace(), &key, ShardEpoch(6))
            .await
            .unwrap()
    );
    assert_eq!(storage.empty_database_epochs().await.unwrap(), Some(vec![]));
}

#[test]
#[test_r::timeout("30s")]
async fn unseal_deadline_is_checked_after_waiting_for_the_writer() {
    use golem_service_base::db::{LabelledPoolApi, LabelledPoolTransaction};

    let tempdir = tempfile::tempdir().unwrap();
    let storage = sqlite_storage(tempdir.path().join("deadline.db").to_string_lossy().into()).await;
    let state = sealed_state(AgentMode::Durable);
    let key = state.owned_agent_id.storage_key();
    storage
        .set_key_epoch(
            "test",
            "epoch",
            state.fence_namespace(),
            &key,
            ShardEpoch(5),
            crate::storage::indexed::KeyEpochScope::Namespaces(&[]),
            false,
        )
        .await
        .unwrap();
    let held = storage
        .pool
        .with_rw("test", "hold_writer")
        .begin()
        .await
        .unwrap();
    let deadline = SystemTime::now() + Duration::from_millis(25);
    let (result, ()) = tokio::join!(
        storage.unseal_agent(
            "test",
            "restore",
            &state,
            ShardEpoch(5),
            ShardEpoch(4),
            deadline,
            sealed_fingerprint(),
        ),
        async move {
            tokio::time::sleep(Duration::from_millis(75)).await;
            held.rollback().await.unwrap();
        }
    );
    assert_eq!(result.unwrap(), UnsealAgentResult::Expired);
    assert_eq!(
        storage.empty_database_epochs().await.unwrap(),
        Some(vec![(
            SqliteIndexedStorage::namespace(state.fence_namespace()),
            key,
            5
        )])
    );
}

#[test]
async fn staged_publication_serializes_independent_sqlite_connections() {
    let tempdir = tempfile::tempdir().unwrap();
    let database = tempdir
        .path()
        .join("indexed.db")
        .to_string_lossy()
        .into_owned();
    let mut stores = Vec::new();
    for _ in 0..8 {
        stores.push(sqlite_storage(database.clone()).await);
    }
    let agent = OwnedAgentId::new(
        EnvironmentId(uuid::Uuid::from_u128(1)),
        &AgentId::from_parts(7, 1),
    );
    let mode = AgentMode::Durable;
    let staged = IndexedStorageNamespace::StagedOpLog {
        owned_agent_id: agent.clone(),
        agent_mode: mode,
    };
    let visible = IndexedStorageNamespace::OpLog {
        owned_agent_id: agent.clone(),
        agent_mode: mode,
    };
    for same_target in [true, false] {
        let mut requests = Vec::new();
        for (index, store) in stores.iter().enumerate() {
            let owned = OwnedAgentId::new(
                EnvironmentId(uuid::Uuid::new_v4()),
                &AgentId::from_parts(7, 1),
            );
            let stage_id = uuid::Uuid::new_v4();
            let stage = format!("{}/{stage_id}", owned.environment_id);
            let target = format!(
                "target-{same_target}-{}",
                if same_target { 0 } else { index }
            );
            store
                .append(
                    "test",
                    "stage",
                    "entry",
                    staged.clone(),
                    &stage,
                    1,
                    vec![index as u8],
                    WriteFence::Unfenced,
                )
                .await
                .unwrap();
            requests.push((store, stage, target));
        }
        let results = futures::future::join_all(requests.iter().map(|(store, stage, target)| {
            store.move_if_absent(
                "test",
                "publish",
                staged.clone(),
                stage,
                visible.clone(),
                target,
                1,
                WriteFence::Unfenced,
            )
        }))
        .await;
        let mut winners = 0;
        for (index, (result, (store, stage, target))) in
            results.into_iter().zip(&requests).enumerate()
        {
            if result.unwrap() {
                winners += 1;
                assert_eq!(
                    store
                        .read("test", "read", "entry", visible.clone(), target, 1, 1)
                        .await
                        .unwrap(),
                    vec![(1, vec![index as u8])]
                );
            } else {
                assert_eq!(
                    store
                        .read("test", "read", "entry", staged.clone(), stage, 1, 1)
                        .await
                        .unwrap(),
                    vec![(1, vec![index as u8])]
                );
            }
        }
        assert_eq!(winners, if same_target { 1 } else { stores.len() });
    }
}

#[test]
async fn append_many_writes_the_complete_batch() {
    let tempdir = tempfile::tempdir().unwrap();
    let storage = sqlite_storage(
        tempdir
            .path()
            .join("indexed.db")
            .to_string_lossy()
            .into_owned(),
    )
    .await;
    let namespace = oplog_namespace("sqlite-batch");

    storage
        .append_many(
            "test",
            "append_many",
            "entry",
            &namespace,
            "oplog",
            vec![
                (1, Bytes::from_static(b"first")),
                (2, Bytes::from_static(b"second")),
            ]
            .into(),
            WriteFence::Unfenced,
        )
        .await
        .unwrap();

    let mut actual = storage
        .read("test", "read", "entry", namespace, "oplog", 1, 2)
        .await
        .unwrap();
    actual.sort_unstable_by_key(|(id, _)| *id);
    assert_eq!(
        actual,
        vec![(1, b"first".to_vec()), (2, b"second".to_vec())]
    );
}

#[test]
async fn append_many_rolls_back_the_batch_on_conflict() {
    let tempdir = tempfile::tempdir().unwrap();
    let storage = sqlite_storage(
        tempdir
            .path()
            .join("indexed.db")
            .to_string_lossy()
            .into_owned(),
    )
    .await;
    let namespace = oplog_namespace("sqlite-atomic-batch");

    storage
        .append(
            "test",
            "append",
            "entry",
            namespace.clone(),
            "oplog",
            2,
            b"existing".to_vec(),
            WriteFence::Unfenced,
        )
        .await
        .unwrap();

    let result = storage
        .append_many(
            "test",
            "append_many",
            "entry",
            &namespace,
            "oplog",
            vec![
                (1, Bytes::from_static(b"must-roll-back")),
                (2, Bytes::from_static(b"conflict")),
            ]
            .into(),
            WriteFence::Unfenced,
        )
        .await;

    assert!(matches!(result, Err(IndexedStorageError::Conflict(_))));
    assert_eq!(
        storage
            .read("test", "read", "entry", namespace, "oplog", 1, 2)
            .await
            .unwrap(),
        vec![(2, b"existing".to_vec())]
    );
}

#[test]
async fn set_key_epoch_checks_explicit_presence_and_removes_absent_claims() {
    let tempdir = tempfile::tempdir().unwrap();
    let storage = sqlite_storage(tempdir.path().join("presence.db").to_string_lossy().into()).await;
    let namespace = oplog_namespace("unrelated-owner");
    let extra = sealed_state(AgentMode::Ephemeral).manifest_namespace(2);
    let key = "portable-test-key";
    assert!(
        !storage
            .set_key_epoch(
                "test",
                "claim",
                namespace.clone(),
                key,
                ShardEpoch(1),
                crate::storage::indexed::KeyEpochScope::Namespaces(&[]),
                true
            )
            .await
            .unwrap()
            .has_data
    );
    assert_eq!(storage.empty_database_epochs().await.unwrap(), Some(vec![]));
    assert!(
        !storage
            .set_key_epoch(
                "test",
                "claim",
                namespace.clone(),
                key,
                ShardEpoch(2),
                crate::storage::indexed::KeyEpochScope::Namespaces(&[]),
                false
            )
            .await
            .unwrap()
            .has_data
    );
    assert_eq!(
        storage.empty_database_epochs().await.unwrap(),
        Some(vec![(
            SqliteIndexedStorage::namespace(namespace.clone()),
            key.into(),
            2
        )])
    );
    storage
        .append(
            "test",
            "append",
            "entry",
            extra.clone(),
            key,
            1,
            vec![1],
            WriteFence::Unfenced,
        )
        .await
        .unwrap();
    assert!(
        !storage
            .set_key_epoch(
                "test",
                "claim",
                namespace.clone(),
                key,
                ShardEpoch(3),
                crate::storage::indexed::KeyEpochScope::Namespaces(&[]),
                true
            )
            .await
            .unwrap()
            .has_data
    );
    assert!(
        storage
            .set_key_epoch(
                "test",
                "claim",
                namespace.clone(),
                key,
                ShardEpoch(4),
                crate::storage::indexed::KeyEpochScope::Namespaces(std::slice::from_ref(&extra)),
                true
            )
            .await
            .unwrap()
            .has_data
    );
    storage
        .delete("test", "delete", extra.clone(), key)
        .await
        .unwrap();
    storage
        .pool
        .with_rw("test", "marker")
        .execute(
            sqlx::query(
                "INSERT INTO index_storage (namespace, key, id, value) VALUES (?, ?, 0, x'');",
            )
            .bind(format!(
                "{}-present",
                SqliteIndexedStorage::namespace(extra.clone())
            ))
            .bind(key),
        )
        .await
        .unwrap();
    assert!(
        storage
            .set_key_epoch(
                "test",
                "claim",
                namespace.clone(),
                key,
                ShardEpoch(5),
                crate::storage::indexed::KeyEpochScope::Namespaces(std::slice::from_ref(&extra)),
                true
            )
            .await
            .unwrap()
            .has_data
    );
    assert!(matches!(
        storage
            .set_key_epoch(
                "test",
                "old_claim",
                namespace.clone(),
                key,
                ShardEpoch(4),
                crate::storage::indexed::KeyEpochScope::Namespaces(&[]),
                true
            )
            .await,
        Err(IndexedStorageError::Fenced {
            actual: Some(ShardEpoch(5)),
            ..
        })
    ));
    storage
        .delete("test", "delete", extra.clone(), key)
        .await
        .unwrap();
    storage
        .append(
            "test",
            "append",
            "entry",
            namespace.clone(),
            key,
            1,
            vec![1],
            WriteFence::Epoch(ShardEpoch(5)),
        )
        .await
        .unwrap();
    assert!(
        storage
            .set_key_epoch(
                "test",
                "claim",
                namespace,
                key,
                ShardEpoch(6),
                crate::storage::indexed::KeyEpochScope::Namespaces(&[extra]),
                true
            )
            .await
            .unwrap()
            .has_data
    );
}

#[test]
// The column is `i64`-bound (see `to_i64`'s doc). An epoch that does not fit it must be
// rejected here rather than silently wrapped to a negative value that a later `epoch as u64`
// read turns into a spuriously huge one.
async fn set_key_epoch_rejects_an_epoch_that_does_not_fit_i64() {
    let tempdir = tempfile::tempdir().unwrap();
    let storage = sqlite_storage(
        tempdir
            .path()
            .join("indexed.db")
            .to_string_lossy()
            .into_owned(),
    )
    .await;
    let namespace = oplog_namespace("sqlite-epoch-overflow");

    let result = storage
        .set_key_epoch(
            "test",
            "set_key_epoch",
            namespace,
            "oplog",
            ShardEpoch(u64::MAX),
            crate::storage::indexed::KeyEpochScope::Namespaces(&[]),
            false,
        )
        .await;

    assert!(
        matches!(result, Err(IndexedStorageError::Other(_))),
        "an epoch above i64::MAX must be a rejected write, not a wrapped negative one, got {result:?}"
    );
}

#[test]
// The largest value that does fit is the boundary right below the rejected one, and must
// still succeed - a regression here would mean the checked conversion rejects valid input.
async fn set_key_epoch_accepts_the_largest_epoch_that_fits_i64() {
    let tempdir = tempfile::tempdir().unwrap();
    let storage = sqlite_storage(
        tempdir
            .path()
            .join("indexed.db")
            .to_string_lossy()
            .into_owned(),
    )
    .await;
    let namespace = oplog_namespace("sqlite-epoch-boundary");

    storage
        .set_key_epoch(
            "test",
            "set_key_epoch",
            namespace,
            "oplog",
            ShardEpoch(i64::MAX as u64),
            crate::storage::indexed::KeyEpochScope::Namespaces(&[]),
            false,
        )
        .await
        .unwrap();
}

#[test]
async fn bounded_scan_merges_presence_and_data_without_duplicates_or_budget_overrun() {
    let tempdir = tempfile::tempdir().unwrap();
    let storage = sqlite_storage(tempdir.path().join("scan.db").to_string_lossy().into()).await;
    for (namespace, key, id) in [
        ("durable-worker-oplog", "component:a", 1_i64),
        ("durable-worker-oplog", "component:a", 2),
        ("durable-worker-oplog-present", "component:a", 0),
        ("durable-worker-oplog-present", "component:b", 0),
        ("durable-worker-oplog", "component:c", 1),
        ("durable-worker-oplog-present", "component:c", 0),
        ("durable-worker-oplog-present", "component:d", 0),
        ("durable-worker-oplog-present", "component;outside", 0),
        ("ephemeral-worker-oplog-present", "component:e", 0),
    ] {
        storage
            .pool
            .with_rw("test", "seed_scan")
            .execute(
                sqlx::query(
                    "INSERT INTO index_storage (namespace, key, id, value) VALUES (?, ?, ?, x'');",
                )
                .bind(namespace)
                .bind(key)
                .bind(id),
            )
            .await
            .unwrap();
    }
    let mut resume = None;
    let mut keys = Vec::new();
    for page_index in 0..3 {
        let (next, page) = storage
            .scan_stable(
                "test",
                "scan",
                IndexedStorageMetaNamespace::Oplog {
                    agent_mode: AgentMode::Durable,
                },
                Some("component:"),
                resume,
                2,
            )
            .await
            .unwrap();
        assert!(page.len() <= 2);
        assert_eq!(next.is_some(), page_index < 2);
        keys.extend(page);
        resume = next;
    }
    assert_eq!(
        keys,
        vec!["component:a", "component:b", "component:c", "component:d"]
    );
}

#[test]
async fn bounded_scan_uses_binary_covering_index_range() {
    let tempdir = tempfile::tempdir().unwrap();
    let storage = sqlite_storage(
        tempdir
            .path()
            .join("indexed.db")
            .to_string_lossy()
            .into_owned(),
    )
    .await;
    let explain = format!("EXPLAIN QUERY PLAN {SCAN_INCLUSIVE_BOUNDED_QUERY}");
    let query = sqlx::query_as::<_, (i64, i64, i64, String)>(&explain)
        .bind("durable-worker-oplog")
        .bind("component:")
        .bind("component;")
        .bind("durable-worker-oplog-present")
        .bind("component:")
        .bind("component;")
        .bind(sqlx::types::Json(50_u64));
    let plan = storage
        .pool
        .with_ro("test", "scan_query_plan")
        .fetch_all_as(query)
        .await
        .unwrap();
    let details = plan
        .into_iter()
        .map(|(_, _, _, detail)| detail)
        .collect::<Vec<_>>()
        .join("\n");

    assert!(details.contains("COVERING INDEX"), "{details}");
    assert!(details.contains("namespace=?"), "{details}");
    assert!(
        details.contains("key>?") && details.contains("key<?"),
        "{details}"
    );
    assert!(!details.contains("TEMP B-TREE"), "{details}");

    let collation = sqlx::query_as::<_, (String,)>(
        "SELECT coll FROM pragma_index_xinfo('idx_key') WHERE name = 'key';",
    );
    assert_eq!(
        storage
            .pool
            .with_ro("test", "scan_index_collation")
            .fetch_one_as(collation)
            .await
            .unwrap()
            .0,
        "BINARY"
    );
}

#[test]
async fn migration_rejects_non_utf8_database() {
    let tempdir = tempfile::tempdir().unwrap();
    let database = tempdir.path().join("utf16.db");
    let options = SqliteConnectOptions::new()
        .filename(&database)
        .create_if_missing(true);
    let mut connection = sqlx::SqliteConnection::connect_with(&options)
        .await
        .unwrap();
    connection
        .execute("PRAGMA encoding = 'UTF-16';")
        .await
        .unwrap();
    connection
        .execute("CREATE TABLE encoding_marker (value TEXT);")
        .await
        .unwrap();
    drop(connection);

    let result = SqliteIndexedStorage::migrate(&DbSqliteConfig {
        database: database.to_string_lossy().into_owned(),
        max_connections: 1,
        foreign_keys: false,
    })
    .await;
    assert!(result.is_err());
}

mod agent_transition_contracts {
    use super::*;
    use crate::storage::indexed::IndexedStorageLabelledApi;
    use crate::storage::indexed::memory::InMemoryIndexedStorage;
    use test_r::test;

    async fn backends(
        directory: &std::path::Path,
    ) -> Vec<(&'static str, Box<dyn IndexedStorage + Send + Sync>)> {
        vec![
            (
                "sqlite",
                Box::new(sqlite_storage(directory.join("probe.db").to_string_lossy().into()).await),
            ),
            ("memory", Box::new(InMemoryIndexedStorage::new())),
        ]
    }

    #[test]
    async fn agent_observation_ignores_epochs_and_covers_all_agent_data() {
        let tempdir = tempfile::tempdir().unwrap();
        for (backend, storage) in backends(tempdir.path()).await {
            let state = sealed_state(AgentMode::Ephemeral);
            let agent = &state.owned_agent_id;
            let key = agent.storage_key();
            let lookup = storage.with("test", "authority_lookup");
            assert!(
                !lookup.observe_agent(agent).await.unwrap().has_data,
                "{backend}"
            );

            let other = OwnedAgentId::new(agent.environment_id, &AgentId::from_parts(7, 2));
            storage
                .append(
                    "test",
                    "other_agent",
                    "entry",
                    IndexedStorageNamespace::OpLog {
                        owned_agent_id: other.clone(),
                        agent_mode: AgentMode::Durable,
                    },
                    &other.storage_key(),
                    1,
                    vec![1],
                    WriteFence::Unfenced,
                )
                .await
                .unwrap();
            assert!(
                lookup.observe_agent(&other).await.unwrap().has_data,
                "{backend}"
            );
            assert!(
                !lookup.observe_agent(agent).await.unwrap().has_data,
                "{backend}"
            );

            let staged = IndexedStorageNamespace::StagedOpLog {
                owned_agent_id: agent.clone(),
                agent_mode: AgentMode::Durable,
            };
            let stage_key = format!("{}/{}", agent.environment_id, uuid::Uuid::from_u128(42));
            for (namespace, epoch_key) in [
                (state.fence_namespace(), key.as_str()),
                (staged.clone(), stage_key.as_str()),
            ] {
                storage
                    .set_key_epoch(
                        "test",
                        "bare_epoch",
                        namespace,
                        epoch_key,
                        ShardEpoch(5),
                        crate::storage::indexed::KeyEpochScope::Namespaces(&[]),
                        false,
                    )
                    .await
                    .unwrap();
            }
            assert!(
                !lookup.observe_agent(agent).await.unwrap().has_data,
                "{backend}: bare epochs"
            );

            storage
                .append(
                    "test",
                    "staged_row",
                    "entry",
                    staged.clone(),
                    &stage_key,
                    1,
                    vec![1],
                    WriteFence::Epoch(ShardEpoch(5)),
                )
                .await
                .unwrap();
            assert!(
                !lookup.observe_agent(agent).await.unwrap().has_data,
                "{backend}: independent staged row must stay hidden"
            );
            storage
                .delete("test", "remove_stage", staged, &stage_key)
                .await
                .unwrap();
            assert!(
                !lookup.observe_agent(agent).await.unwrap().has_data,
                "{backend}"
            );

            storage
                .mark_sealed(
                    "test",
                    "seal",
                    &state,
                    ShardEpoch(5),
                    sealed_fingerprint(),
                    None,
                )
                .await
                .unwrap();
            assert!(
                lookup.observe_agent(agent).await.unwrap().has_data,
                "{backend}: seal marker alone"
            );
            storage
                .delete("test", "remove_marker", state.marker_namespace(), &key)
                .await
                .unwrap();
            assert!(
                !lookup.observe_agent(agent).await.unwrap().has_data,
                "{backend}"
            );

            storage
                .append(
                    "test",
                    "configured_level",
                    "entry",
                    state.manifest_namespace(2),
                    &key,
                    1,
                    vec![1],
                    WriteFence::Unfenced,
                )
                .await
                .unwrap();
            assert!(
                lookup.observe_agent(agent).await.unwrap().has_data,
                "{backend}: configured namespace without an epoch"
            );
        }
    }

    #[test]
    async fn retained_deletion_checks_exact_target_epoch_on_first_attempt_and_retry() {
        let tempdir = tempfile::tempdir().unwrap();
        for (backend, storage) in backends(tempdir.path()).await {
            let state = sealed_state(AgentMode::Durable);
            let key = state.owned_agent_id.storage_key();
            let target = state.fence_namespace();
            let other = state.manifest_namespace(2);
            storage
                .set_key_epoch(
                    "test",
                    "claim_target",
                    target.clone(),
                    &key,
                    ShardEpoch(5),
                    crate::storage::indexed::KeyEpochScope::Namespaces(&[]),
                    false,
                )
                .await
                .unwrap();
            storage
                .mark_sealed(
                    "test",
                    "mark",
                    &state,
                    ShardEpoch(5),
                    sealed_fingerprint(),
                    None,
                )
                .await
                .unwrap();
            storage
                .append(
                    "test",
                    "append",
                    "entry",
                    target.clone(),
                    &key,
                    1,
                    vec![1],
                    WriteFence::Epoch(ShardEpoch(5)),
                )
                .await
                .unwrap();
            storage
                .set_key_epoch(
                    "test",
                    "claim_other",
                    other.clone(),
                    &key,
                    ShardEpoch(6),
                    crate::storage::indexed::KeyEpochScope::Namespaces(&[]),
                    false,
                )
                .await
                .unwrap();
            for api in ["delete", "retry"] {
                storage
                    .delete_with_epoch(
                        "test",
                        api,
                        target.clone(),
                        &key,
                        DeleteFence::RetainFence(ShardEpoch(5)),
                    )
                    .await
                    .unwrap_or_else(|error| {
                        panic!("{backend}: exact target epoch must permit {api}: {error}")
                    });
                assert!(
                    !storage
                        .exists("test", "exists", target.clone(), &key)
                        .await
                        .unwrap()
                );
                assert!(
                    !storage
                        .exists("test", "exists", state.marker_namespace(), &key)
                        .await
                        .unwrap()
                );
            }
            assert!(
                matches!(
                    storage
                        .set_key_epoch(
                            "test",
                            "check_other",
                            other,
                            &key,
                            ShardEpoch(5),
                            crate::storage::indexed::KeyEpochScope::Namespaces(&[]),
                            false
                        )
                        .await,
                    Err(IndexedStorageError::Fenced {
                        actual: Some(ShardEpoch(6)),
                        ..
                    })
                ),
                "{backend}: deletion must preserve other epochs"
            );
            storage
                .append(
                    "test",
                    "append",
                    "entry",
                    target.clone(),
                    &key,
                    1,
                    vec![1],
                    WriteFence::Epoch(ShardEpoch(5)),
                )
                .await
                .unwrap();
            storage
                .delete_with_epoch(
                    "test",
                    "remove_target",
                    target.clone(),
                    &key,
                    DeleteFence::Assert(ShardEpoch(5)),
                )
                .await
                .unwrap();
            assert!(
                matches!(
                    storage
                        .delete_with_epoch(
                            "test",
                            "recover_missing",
                            target,
                            &key,
                            DeleteFence::RetainFence(ShardEpoch(5))
                        )
                        .await,
                    Err(IndexedStorageError::Fenced {
                        actual: Some(ShardEpoch(6)),
                        ..
                    })
                ),
                "{backend}: missing-row recovery must respect other epochs"
            );
        }
    }

    #[test]
    async fn staged_epoch_collection_is_independent_of_target_primary_data() {
        // Authority: remove_key_epoch_if_empty requires no data anywhere for the agent.
        let tempdir = tempfile::tempdir().unwrap();
        for (backend, storage) in backends(tempdir.path()).await {
            let state = sealed_state(AgentMode::Durable);
            let key = state.owned_agent_id.storage_key();
            let staged_key = format!(
                "{}/{}",
                state.owned_agent_id.environment_id,
                uuid::Uuid::from_u128(123)
            );
            let staged = IndexedStorageNamespace::StagedOpLog {
                owned_agent_id: state.owned_agent_id.clone(),
                agent_mode: state.agent_mode,
            };
            storage
                .set_key_epoch(
                    "test",
                    "claim",
                    staged.clone(),
                    &staged_key,
                    ShardEpoch(5),
                    crate::storage::indexed::KeyEpochScope::Namespaces(&[]),
                    false,
                )
                .await
                .unwrap();
            storage
                .append(
                    "test",
                    "seed",
                    "entry",
                    state.primary_namespace(),
                    &key,
                    1,
                    vec![7],
                    WriteFence::Unfenced,
                )
                .await
                .unwrap();
            let removed = storage
                .remove_key_epoch_if_empty("test", "collect", staged, &staged_key, ShardEpoch(5))
                .await
                .unwrap();
            assert!(
                removed,
                "{backend}: target data must not prevent staged epoch collection"
            );
        }
    }

    #[test]
    async fn retained_staged_deletion_preserves_target_seal_marker() {
        // Authority: delete_with_epoch(retain_epoch=true) removes the seal marker atomically.
        let tempdir = tempfile::tempdir().unwrap();
        for (backend, storage) in backends(tempdir.path()).await {
            let state = sealed_state(AgentMode::Durable);
            let key = state.owned_agent_id.storage_key();
            let staged_key = format!(
                "{}/{}",
                state.owned_agent_id.environment_id,
                uuid::Uuid::from_u128(123)
            );
            let staged = IndexedStorageNamespace::StagedOpLog {
                owned_agent_id: state.owned_agent_id.clone(),
                agent_mode: state.agent_mode,
            };
            storage
                .set_key_epoch(
                    "test",
                    "claim",
                    state.fence_namespace(),
                    &key,
                    ShardEpoch(5),
                    crate::storage::indexed::KeyEpochScope::Namespaces(&[]),
                    false,
                )
                .await
                .unwrap();
            storage
                .mark_sealed(
                    "test",
                    "mark",
                    &state,
                    ShardEpoch(5),
                    sealed_fingerprint(),
                    None,
                )
                .await
                .unwrap();
            storage
                .set_key_epoch(
                    "test",
                    "claim",
                    staged.clone(),
                    &staged_key,
                    ShardEpoch(5),
                    crate::storage::indexed::KeyEpochScope::Namespaces(&[]),
                    false,
                )
                .await
                .unwrap();
            storage
                .delete_with_epoch(
                    "test",
                    "delete",
                    staged,
                    &staged_key,
                    DeleteFence::RetainFence(ShardEpoch(5)),
                )
                .await
                .unwrap();
            assert!(
                storage
                    .exists("test", "exists", state.marker_namespace(), &key)
                    .await
                    .unwrap(),
                "{backend}: retained staged deletion must preserve the target seal marker"
            );
        }
    }

    #[test]
    async fn unsealed_primary_is_visible_to_stable_scan() {
        // Authority: scan_stable returns a key present for the whole walk at least once.
        let tempdir = tempfile::tempdir().unwrap();
        for (backend, storage) in backends(tempdir.path()).await.into_iter().rev() {
            let state = sealed_state(AgentMode::Durable);
            let key = state.owned_agent_id.storage_key();
            claim_unseal_epoch(storage.as_ref(), &state, 5).await;
            assert_eq!(
                storage
                    .unseal_agent(
                        "test",
                        "restore",
                        &state,
                        ShardEpoch(5),
                        ShardEpoch(5),
                        SystemTime::now() + Duration::from_secs(60),
                        sealed_fingerprint(),
                    )
                    .await
                    .unwrap(),
                UnsealAgentResult::Unsealed
            );
            assert!(
                storage
                    .exists("test", "exists", state.primary_namespace(), &key)
                    .await
                    .unwrap()
            );
            let mut resume = None;
            let mut keys = Vec::new();
            loop {
                let (next, page) = storage
                    .scan_stable(
                        "test",
                        "scan",
                        IndexedStorageMetaNamespace::Oplog {
                            agent_mode: state.agent_mode,
                        },
                        None,
                        resume,
                        10,
                    )
                    .await
                    .unwrap();
                keys.extend(page);
                if next.is_none() {
                    break;
                }
                resume = next;
            }
            assert!(
                keys.contains(&key),
                "{backend}: the restored primary is present throughout the scan"
            );
        }
    }
}

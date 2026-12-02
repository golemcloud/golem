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

use super::{
    AgentDataObservation, AgentIndexedState, DeleteFence, FencedTxError, IndexedStorage,
    IndexedStorageError, IndexedStorageMetaNamespace, IndexedStorageNamespace, KeyEpochChange,
    KeyEpochClaim, ReleaseAgentResult, ScanResume, UnsealAgentResult, WriteFence,
};
use async_trait::async_trait;
use bytes::Bytes;
use futures::FutureExt;
use golem_common::SafeDisplay;
use golem_common::config::DbSqliteConfig;
use golem_common::metrics::db::record_db_serialized_size;
use golem_common::model::{OwnedAgentId, ShardEpoch};
use golem_service_base::db::sqlite::{SqliteLabelledTransaction, SqlitePool};
use golem_service_base::db::{Pool, PoolApi};
use golem_service_base::migration::{IncludedMigrationsDir, Migrations};
use golem_service_base::repo::RepoError;
use include_dir::include_dir;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DB_TYPE: &str = "sqlite";
const OBSERVE_AGENT_QUERY: &str = "SELECT EXISTS(SELECT 1 FROM index_storage WHERE namespace IN (SELECT value FROM json_each(?2)) AND key = ?1), (SELECT value FROM index_storage WHERE namespace = 'durable-worker-sealed-present' AND key = ?1 AND id = 0), (SELECT value FROM index_storage WHERE namespace = 'ephemeral-worker-sealed-present' AND key = ?1 AND id = 0);";
const AGENT_HAS_DATA_QUERY: &str = "SELECT EXISTS(SELECT 1 FROM index_storage WHERE namespace IN (SELECT value FROM json_each(?2)) AND key = ?1);";
const AGENT_ROWS_QUERY: &str = "SELECT namespace, key, id, value FROM index_storage WHERE namespace IN (SELECT value FROM json_each(?2)) AND key = ?1;";
const DELETE_AGENT_ROWS_QUERY: &str =
    "DELETE FROM index_storage WHERE namespace IN (SELECT value FROM json_each(?2)) AND key = ?1;";
const SCAN_INCLUSIVE_BOUNDED_QUERY: &str = "SELECT key FROM index_storage WHERE namespace = ? AND key >= ? AND key < ? UNION SELECT key FROM index_storage WHERE namespace = ? AND key >= ? AND key < ? ORDER BY key LIMIT ?;";
const SCAN_EXCLUSIVE_BOUNDED_QUERY: &str = "SELECT key FROM index_storage WHERE namespace = ? AND key > ? AND key < ? UNION SELECT key FROM index_storage WHERE namespace = ? AND key > ? AND key < ? ORDER BY key LIMIT ?;";
const SCAN_INCLUSIVE_UNBOUNDED_QUERY: &str = "SELECT key FROM index_storage WHERE namespace = ? AND key >= ? UNION SELECT key FROM index_storage WHERE namespace = ? AND key >= ? ORDER BY key LIMIT ?;";
const SCAN_EXCLUSIVE_UNBOUNDED_QUERY: &str = "SELECT key FROM index_storage WHERE namespace = ? AND key > ? UNION SELECT key FROM index_storage WHERE namespace = ? AND key > ? ORDER BY key LIMIT ?;";

static DB_MIGRATIONS: include_dir::Dir = include_dir!("$CARGO_MANIFEST_DIR/db/migration/indexed");

#[derive(Debug)]
enum UnsealTxError {
    Storage(FencedTxError),
    Expired,
}

impl From<RepoError> for UnsealTxError {
    fn from(error: RepoError) -> Self {
        Self::Storage(error.into())
    }
}

impl From<FencedTxError> for UnsealTxError {
    fn from(error: FencedTxError) -> Self {
        Self::Storage(error)
    }
}

#[derive(Debug, Clone)]
pub struct SqliteIndexedStorage {
    pool: SqlitePool,
    agent_namespaces: sqlx::types::Json<Vec<String>>,
}

impl SqliteIndexedStorage {
    async fn observed_read(
        &self,
        svc: &'static str,
        api: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        read: super::ObservedRead,
        sink: &super::AgentObservationSink,
    ) -> Result<Vec<(u64, Vec<u8>)>, IndexedStorageError> {
        use super::ObservedRead;
        let namespace = Self::namespace(namespace);
        let (start, end) = match read {
            ObservedRead::Range(start, end) => (start, end),
            ObservedRead::Closest(start) => (start, super::MAX_INDEXED_ID),
            _ => (0, super::MAX_INDEXED_ID),
        };
        let payload = if matches!(read, ObservedRead::Exists | ObservedRead::LastId) {
            "NULL"
        } else {
            "value"
        };
        let selection = if matches!(read, ObservedRead::Exists) {
            "namespace IN (?2, ?5)"
        } else {
            "namespace = ?2"
        };
        let order = if matches!(read, ObservedRead::Last | ObservedRead::LastId) {
            "DESC"
        } else {
            "ASC"
        };
        let limit = if matches!(read, ObservedRead::Range(..)) {
            ""
        } else {
            "LIMIT 1"
        };
        let selected = if matches!(read, ObservedRead::Length) {
            "SELECT COUNT(*) AS id, NULL AS value FROM index_storage WHERE key = ?1 AND namespace = ?2 AND id BETWEEN ?3 AND ?4".to_string()
        } else {
            format!(
                "SELECT id, {payload} AS value FROM index_storage WHERE key = ?1 AND {selection} AND id BETWEEN ?3 AND ?4 ORDER BY id {order} {limit}"
            )
        };
        let sql = format!(
            "WITH observation AS ({observation}), selected AS ({selected}) SELECT observation.*, selected.id, selected.value FROM observation LEFT JOIN selected ON true ORDER BY selected.id ASC",
            observation = OBSERVE_AGENT_QUERY
                .trim_end_matches(';')
                .replace("?2", "?6"),
        );
        let query = sqlx::query_as(&sql)
            .bind(key)
            .bind(&namespace)
            .bind(sqlx::types::Json(start))
            .bind(sqlx::types::Json(end))
            .bind(format!("{namespace}-present"))
            .bind(&self.agent_namespaces);
        type Row = (
            bool,
            Option<Vec<u8>>,
            Option<Vec<u8>>,
            Option<i64>,
            Option<Vec<u8>>,
        );
        let rows: Vec<Row> = self
            .pool
            .with_ro(svc, api)
            .fetch_all_as(query)
            .await
            .map_err(Self::classify_repo_error)?;
        let mut result = Vec::new();
        for (has_data, durable, ephemeral, id, value) in rows {
            sink.observe(AgentDataObservation::from_raw(
                has_data, durable, ephemeral,
            )?);
            if let Some(id) = id {
                result.push((id as u64, value.unwrap_or_default()));
            }
        }
        Ok(result)
    }

    pub async fn configured_managed(
        config: &DbSqliteConfig,
        indexed_storage_layers: usize,
        blob_storage_layers: usize,
    ) -> Result<Self, IndexedStorageError> {
        let migrations = IncludedMigrationsDir::new(&DB_MIGRATIONS);
        golem_service_base::db::sqlite::migrate_managed(config, migrations.sqlite_migrations())
            .await
            .map_err(|error| {
                IndexedStorageError::initialization_failed("Managed SQLite migration failed", error)
            })?;
        let pool = SqlitePool::configured_managed(config)
            .await
            .map_err(|error| {
                IndexedStorageError::initialization_failed(
                    "Managed SQLite pool initialization failed",
                    error,
                )
            })?;
        Ok(Self::new(pool, indexed_storage_layers, blob_storage_layers))
    }

    pub async fn configured(
        config: &DbSqliteConfig,
        indexed_storage_layers: usize,
        blob_storage_layers: usize,
    ) -> Result<Self, IndexedStorageError> {
        Self::migrate(config).await?;

        let pool = SqlitePool::configured(config).await.map_err(|err| {
            IndexedStorageError::initialization_failed(
                "Sqlite indexed storage pool initialization failed",
                err,
            )
        })?;

        Ok(Self::new(pool, indexed_storage_layers, blob_storage_layers))
    }

    /// Apply the indexed storage migrations on the given sqlite config without
    /// creating a pool.
    pub async fn migrate(config: &DbSqliteConfig) -> Result<(), IndexedStorageError> {
        let migrations = IncludedMigrationsDir::new(&DB_MIGRATIONS);
        golem_service_base::db::sqlite::migrate(config, migrations.sqlite_migrations())
            .await
            .map_err(|err| {
                IndexedStorageError::initialization_failed(
                    "Sqlite indexed storage migration failed",
                    err,
                )
            })
    }

    pub fn new(
        pool: SqlitePool,
        indexed_storage_layers: usize,
        blob_storage_layers: usize,
    ) -> Self {
        Self {
            pool,
            agent_namespaces: sqlx::types::Json(super::agent_namespace_names(
                indexed_storage_layers,
                blob_storage_layers,
            )),
        }
    }

    pub(super) async fn close(&self) {
        self.pool.close().await;
    }

    #[cfg(test)]
    pub(super) async fn hold_connection_for_test(&self) -> SqliteLabelledTransaction {
        use golem_service_base::db::LabelledPoolApi;
        self.pool
            .with_ro("test", "retirement_barrier")
            .begin()
            .await
            .unwrap()
    }

    /// Presence markers and staged entries keep a database alive, even without visible oplogs.
    pub(super) async fn empty_database_epochs(
        &self,
    ) -> Result<Option<Vec<(String, String, i64)>>, IndexedStorageError> {
        // The caller holds exclusive file admission across both reads.
        let mut reader = self.pool.with_ro("multi_sqlite", "empty_database");
        let (present,): (bool,) = reader
            .fetch_one_as(sqlx::query_as(
                "SELECT EXISTS(SELECT 1 FROM index_storage);",
            ))
            .await
            .map_err(Self::classify_repo_error)?;
        if present {
            return Ok(None);
        }
        reader
            .fetch_all_as(sqlx::query_as(
                "SELECT namespace, key, epoch FROM indexed_key_epoch;",
            ))
            .await
            .map(Some)
            .map_err(Self::classify_repo_error)
    }

    pub(super) async fn restore_database_epochs(
        &self,
        epochs: Vec<(String, String, i64)>,
    ) -> Result<(), IndexedStorageError> {
        self.pool
            .with_tx::<_, _>("multi_sqlite", "restore_epochs", |tx| {
                Box::pin(async move {
                    for (namespace, key, epoch) in epochs {
                        tx.execute(
                            sqlx::query(
                                "INSERT INTO indexed_key_epoch (namespace, key, epoch) VALUES (?, ?, ?);",
                            )
                            .bind(namespace)
                            .bind(key)
                            .bind(epoch),
                        )
                        .await?;
                    }
                    Ok(())
                })
            })
            .await
            .map_err(Self::classify_repo_error)
    }

    // A record in the shared metadata database transfers authority away from the per-agent file.
    // Remove it after restoring all writer generations, or after unlink if no generations remain.
    pub(super) async fn database_epoch_snapshot(
        &self,
        file: &str,
    ) -> Result<Option<Vec<(String, String, i64)>>, IndexedStorageError> {
        let row: Option<(Vec<u8>,)> = self.pool.with_ro("multi_sqlite", "epoch_snapshot")
            .fetch_optional_as(sqlx::query_as(
                "SELECT value FROM index_storage WHERE namespace = 'database-epochs' AND key = ? AND id = 0;",
            ).bind(file)).await.map_err(Self::classify_repo_error)?;
        row.map(|(bytes,)| {
            serde_json::from_slice(&bytes).map_err(|error| {
                IndexedStorageError::Other(format!("Invalid epoch snapshot for {file}: {error}"))
            })
        })
        .transpose()
    }

    pub(super) async fn save_database_epoch_snapshot(
        &self,
        file: &str,
        epochs: Vec<(String, String, i64)>,
    ) -> Result<(), IndexedStorageError> {
        let bytes = serde_json::to_vec(&epochs).map_err(|error| {
            IndexedStorageError::Other(format!("Failed to encode epochs for {file}: {error}"))
        })?;
        self.pool.with_rw("multi_sqlite", "save_epochs").execute(sqlx::query(
            "INSERT INTO index_storage (namespace, key, id, value) VALUES ('database-epochs', ?, 0, ?) ON CONFLICT(namespace, key, id) DO UPDATE SET value = excluded.value;",
        ).bind(file).bind(bytes)).await.map(|_| ()).map_err(Self::classify_repo_error)
    }

    pub(super) async fn delete_database_epoch_snapshot(
        &self,
        file: &str,
    ) -> Result<(), IndexedStorageError> {
        self.pool
            .with_rw("multi_sqlite", "delete_epochs")
            .execute(
                sqlx::query(
                    "DELETE FROM index_storage WHERE namespace = 'database-epochs' AND key = ?;",
                )
                .bind(file),
            )
            .await
            .map(|_| ())
            .map_err(Self::classify_repo_error)
    }

    pub fn namespace(namespace: IndexedStorageNamespace) -> String {
        super::indexed_namespace_name(namespace)
    }

    fn meta_namespace(namespace: IndexedStorageMetaNamespace) -> String {
        super::indexed_meta_namespace_name(namespace)
    }

    /// sqlx has no `Encode<Sqlite>` for `u64`, so a value that must stay integer-bound (rather
    /// than go through `Json`, which encodes as TEXT - see [`Self::set_key_epoch`]) has to
    /// cross to `i64` first. Checked, like Postgres's own `to_i64`: an unchecked `as i64` on a
    /// value above `i64::MAX` wraps to negative, and reading that back `as u64` produces a
    /// spuriously huge epoch instead of failing loudly.
    pub(super) fn to_i64(value: u64, field_name: &'static str) -> Result<i64, IndexedStorageError> {
        i64::try_from(value).map_err(|_| {
            IndexedStorageError::Other(format!(
                "SQLite indexed storage cannot represent {field_name}={value} as i64"
            ))
        })
    }

    /// A stored epoch that will not fit a `u64` is corruption, not a fence: `to_i64` refuses to
    /// write one, so a negative column value came from outside this code, and reading it back as
    /// `u64` would wrap it into a spuriously huge epoch.
    pub(super) fn negative_epoch_message(value: i64, key: &str) -> String {
        format!("SQLite indexed storage read a negative epoch {value} for key '{key}'")
    }

    /// The writer generation recorded for `key`, read inside `tx`, which the single-connection write pool keeps current until `tx` ends (see `append_many`).
    async fn stored_epoch(
        tx: &mut SqliteLabelledTransaction,
        namespace: &str,
        key: &str,
    ) -> Result<Option<i64>, RepoError> {
        let stored: Option<(i64,)> = tx
            .fetch_optional_as(
                sqlx::query_as(
                    "SELECT epoch FROM indexed_key_epoch WHERE namespace = ? AND key = ?;",
                )
                .bind(namespace.to_string())
                .bind(key.to_string()),
            )
            .await?;
        Ok(stored.map(|(epoch,)| epoch))
    }

    /// Refuses the write `tx` makes unless `expected` is the generation recorded for `key`.
    async fn check_epoch(
        tx: &mut SqliteLabelledTransaction,
        namespace: &str,
        key: &str,
        expected: ShardEpoch,
    ) -> Result<(), FencedTxError> {
        let stored = Self::stored_epoch(tx, namespace, key).await?;
        FencedTxError::check_record(key, expected, stored, Self::negative_epoch_message)
    }

    async fn agent_epochs(
        tx: &mut SqliteLabelledTransaction,
        key: &str,
        expected: ShardEpoch,
        agent_namespaces: &sqlx::types::Json<Vec<String>>,
    ) -> Result<(), FencedTxError> {
        let rows: Vec<(String, i64)> = tx
            .fetch_all_as(
                sqlx::query_as("SELECT key, epoch FROM indexed_key_epoch WHERE namespace IN (SELECT value FROM json_each(?2)) AND key = ?1;").bind(key).bind(agent_namespaces),
            )
            .await?;
        for (key, stored) in rows {
            if stored < 0 || u64::try_from(stored).is_ok_and(|value| value > expected.0) {
                FencedTxError::check_record(
                    &key,
                    expected,
                    Some(stored),
                    Self::negative_epoch_message,
                )?;
            }
        }
        Ok(())
    }

    async fn agent_has_data_in_tx(
        tx: &mut SqliteLabelledTransaction,
        key: &str,
        agent_namespaces: &sqlx::types::Json<Vec<String>>,
    ) -> Result<bool, RepoError> {
        let (present,): (bool,) = tx
            .fetch_one_as(
                sqlx::query_as(AGENT_HAS_DATA_QUERY)
                    .bind(key)
                    .bind(agent_namespaces),
            )
            .await?;
        Ok(present)
    }

    pub(super) fn classify_repo_error(err: RepoError) -> IndexedStorageError {
        if err.is_transient() {
            IndexedStorageError::Transient(err.to_string())
        } else {
            IndexedStorageError::Other(err.to_safe_string())
        }
    }

    fn classify_repo_error_primary_oplog_insert(err: RepoError) -> IndexedStorageError {
        if err.is_pool_timeout() {
            IndexedStorageError::Transient(err.to_string())
        } else if err.is_transient() {
            IndexedStorageError::Indeterminate(err.to_string())
        } else if err.is_unique_violation() {
            IndexedStorageError::Conflict(format!(
                "possible shard ownership mismatch while writing oplog: {}",
                err.to_safe_string()
            ))
        } else {
            IndexedStorageError::Other(err.to_safe_string())
        }
    }

    /// A blob manifest insert under an index the key already holds is a conflict, which the blob
    /// layer acts on. Its other failures are classified as any other write's are.
    fn classify_repo_error_manifest_insert(err: RepoError) -> IndexedStorageError {
        if err.is_unique_violation() {
            IndexedStorageError::Conflict(format!(
                "the blob oplog manifest already holds the index: {}",
                err.to_safe_string()
            ))
        } else {
            Self::classify_repo_error(err)
        }
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl IndexedStorage for SqliteIndexedStorage {
    fn supports_release(&self) -> bool {
        true
    }

    async fn exists_observed(
        &self,
        svc: &'static str,
        api: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        sink: &super::AgentObservationSink,
    ) -> Result<bool, IndexedStorageError> {
        Ok(!self
            .observed_read(svc, api, namespace, key, super::ObservedRead::Exists, sink)
            .await?
            .is_empty())
    }

    async fn read_observed(
        &self,
        svc: &'static str,
        api: &'static str,
        _entity: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        start: u64,
        end: u64,
        sink: &super::AgentObservationSink,
    ) -> Result<Vec<(u64, Vec<u8>)>, IndexedStorageError> {
        self.observed_read(
            svc,
            api,
            namespace,
            key,
            super::ObservedRead::Range(start, end),
            sink,
        )
        .await
    }

    async fn first_observed(
        &self,
        svc: &'static str,
        api: &'static str,
        _entity: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        sink: &super::AgentObservationSink,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        Ok(self
            .observed_read(svc, api, namespace, key, super::ObservedRead::First, sink)
            .await?
            .into_iter()
            .next())
    }

    async fn last_observed(
        &self,
        svc: &'static str,
        api: &'static str,
        _entity: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        sink: &super::AgentObservationSink,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        Ok(self
            .observed_read(svc, api, namespace, key, super::ObservedRead::Last, sink)
            .await?
            .into_iter()
            .next())
    }

    async fn last_id_observed(
        &self,
        svc: &'static str,
        api: &'static str,
        _entity: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        sink: &super::AgentObservationSink,
    ) -> Result<Option<u64>, IndexedStorageError> {
        Ok(self
            .observed_read(svc, api, namespace, key, super::ObservedRead::LastId, sink)
            .await?
            .into_iter()
            .next()
            .map(|pair| pair.0))
    }

    async fn closest_observed(
        &self,
        svc: &'static str,
        api: &'static str,
        _entity: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        id: u64,
        sink: &super::AgentObservationSink,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        Ok(self
            .observed_read(
                svc,
                api,
                namespace,
                key,
                super::ObservedRead::Closest(id),
                sink,
            )
            .await?
            .into_iter()
            .next())
    }

    async fn claim_key_epoch(
        &self,
        svc: &'static str,
        api: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        new_epoch: ShardEpoch,
    ) -> Result<super::EpochClaimToken, IndexedStorageError> {
        let db_namespace = Self::namespace(namespace.clone());
        let epoch = Self::to_i64(new_epoch.0, "epoch")?;
        let owned_key = key.to_string();
        let inserted = self.pool.with_tx_err::<bool, FencedTxError, _>(svc, api, |tx| {
            async move {
                let stored: Option<(i64,)> = tx.fetch_optional_as(sqlx::query_as(
                    "SELECT epoch FROM indexed_key_epoch WHERE namespace = ? AND key = ?"
                ).bind(&db_namespace).bind(&owned_key)).await?;
                let result = tx.execute(sqlx::query(
                    "INSERT INTO indexed_key_epoch (namespace, key, epoch) VALUES (?, ?, ?) ON CONFLICT(namespace, key) DO UPDATE SET epoch = excluded.epoch WHERE epoch <= excluded.epoch"
                ).bind(&db_namespace).bind(&owned_key).bind(epoch)).await?;
                if result.rows_affected() == 0 {
                    Self::check_epoch(tx, &db_namespace, &owned_key, new_epoch).await?;
                }
                Ok(stored.is_none())
            }.boxed()
        }).await.map_err(|error| error.into_indexed_storage_error(Self::classify_repo_error_primary_oplog_insert))?;
        Ok(super::EpochClaimToken::new(
            namespace, key, new_epoch, inserted,
        ))
    }

    async fn observe_agent(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        owned_agent_id: &OwnedAgentId,
    ) -> Result<AgentDataObservation, IndexedStorageError> {
        let key = owned_agent_id.storage_key();
        self.pool
            .with_ro(svc_name, api_name)
            .fetch_one_as(
                sqlx::query_as::<_, (bool, Option<Vec<u8>>, Option<Vec<u8>>)>(OBSERVE_AGENT_QUERY)
                    .bind(&key)
                    .bind(&self.agent_namespaces),
            )
            .await
            .map_err(Self::classify_repo_error)
            .and_then(|(has_data, durable, ephemeral)| {
                AgentDataObservation::from_raw(has_data, durable, ephemeral)
            })
    }

    async fn mark_sealed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        state: &AgentIndexedState,
        epoch: ShardEpoch,
        fingerprint: golem_common::model::AgentFingerprint,
        superseded_marker: Option<super::SealMarker>,
    ) -> Result<(), IndexedStorageError> {
        let key = state.owned_agent_id.storage_key();
        let fence = Self::namespace(state.fence_namespace());
        let marker = Self::namespace(state.marker_namespace());
        self.pool.with_tx_err::<(), FencedTxError, _>(svc_name, api_name, |tx| {
            Box::pin(async move {
                Self::check_epoch(tx, &fence, &key, epoch).await?;
                let existing: Option<(Vec<u8>,)> = tx.fetch_optional_as(sqlx::query_as(
                    "SELECT value FROM index_storage WHERE namespace = ? AND key = ? AND id = 0;",
                ).bind(&marker).bind(&key)).await?;
                let replacement = match existing {
                    Some((value,)) => super::SealMarker::decode(&value).and_then(|marker| marker.replacement(fingerprint, superseded_marker)).map_err(FencedTxError::Corrupt)?,
                    None => Some(super::SealMarker::fresh(fingerprint)),
                };
                if let Some(replacement) = replacement {
                    tx.execute(sqlx::query("INSERT INTO index_storage (namespace, key, id, value) VALUES (?, ?, 0, ?) ON CONFLICT (namespace, key, id) DO UPDATE SET value = excluded.value;")
                        .bind(&marker).bind(&key).bind(replacement.encode().map_err(FencedTxError::Corrupt)?)).await?;
                }
                Ok(())
            })
        }).await.map_err(|err| err.into_indexed_storage_error(Self::classify_repo_error))
    }

    async fn release_agent(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        state: &AgentIndexedState,
        epoch: ShardEpoch,
    ) -> Result<ReleaseAgentResult, IndexedStorageError> {
        let key = state.owned_agent_id.storage_key();
        let fence = Self::namespace(state.fence_namespace());
        let mut expected = BTreeMap::new();
        let agent_namespaces = self.agent_namespaces.clone();
        for (level, pairs) in &state.manifests {
            let namespace = Self::namespace(state.manifest_namespace(*level));
            for (id, value) in pairs.iter() {
                let id = Self::to_i64(*id, "manifest id")?;
                if expected
                    .insert((namespace.clone(), id), value.to_vec())
                    .is_some()
                {
                    return Ok(ReleaseAgentResult::NotReleased);
                }
            }
        }
        let state = state.clone();
        self.pool
            .with_tx_err::<_, FencedTxError, _>(svc_name, api_name, |tx| {
                Box::pin(async move {
                    if !Self::agent_has_data_in_tx(tx, &key, &agent_namespaces).await? {
                        let (has_epochs,): (bool,) = tx
                            .fetch_one_as(
                                sqlx::query_as(
                                    "SELECT EXISTS(SELECT 1 FROM indexed_key_epoch WHERE namespace IN (SELECT value FROM json_each(?2)) AND key = ?1);",
                                )
                                .bind(&key).bind(&agent_namespaces),
                            )
                            .await?;
                        if !has_epochs {
                            return Ok(ReleaseAgentResult::Released);
                        }
                    }
                    Self::check_epoch(tx, &fence, &key, epoch).await?;
                    Self::agent_epochs(tx, &key, epoch, &agent_namespaces).await?;
                    let rows: Vec<(String, String, i64, Vec<u8>)> = tx
                        .fetch_all_as(sqlx::query_as(AGENT_ROWS_QUERY).bind(&key).bind(&agent_namespaces))
                        .await?;
                    for (namespace, row_key, id, value) in rows {
                        let kind = state.classify_sql_namespace(&namespace, &agent_namespaces.0);
                        if kind == super::AgentIndexedRowKind::SealMarker {
                            super::SealMarker::decode(&value).map_err(FencedTxError::Corrupt)?;
                        }
                        if matches!(kind, super::AgentIndexedRowKind::Other | super::AgentIndexedRowKind::SealMarker) {
                            continue;
                        }
                        if row_key != key
                            || expected.remove(&(namespace, id)).as_ref() != Some(&value)
                        {
                            return Ok(ReleaseAgentResult::NotReleased);
                        }
                    }
                    if !expected.is_empty() {
                        return Ok(ReleaseAgentResult::NotReleased);
                    }
                    tx.execute(sqlx::query(DELETE_AGENT_ROWS_QUERY).bind(&key).bind(&agent_namespaces))
                        .await?;
                    tx.execute(
                        sqlx::query("DELETE FROM indexed_key_epoch WHERE namespace IN (SELECT value FROM json_each(?2)) AND key = ?1;").bind(&key).bind(&agent_namespaces),
                    )
                    .await?;
                    Ok(ReleaseAgentResult::Released)
                })
            })
            .await
            .map_err(|err| err.into_indexed_storage_error(Self::classify_repo_error))
    }

    async fn delete_agent(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        state: &AgentIndexedState,
        fence: DeleteFence,
    ) -> Result<(), IndexedStorageError> {
        let (expected_epoch, retain_epoch) = fence.parts();
        if let Some(epoch) = expected_epoch {
            Self::to_i64(epoch.0, "epoch")?;
        }
        let key = state.owned_agent_id.storage_key();
        let fence = Self::namespace(state.fence_namespace());
        let agent_namespaces = self.agent_namespaces.clone();
        self.pool
            .with_tx_err::<(), FencedTxError, _>(svc_name, api_name, |tx| {
                Box::pin(async move {
                    if let Some(expected) = expected_epoch {
                        Self::agent_epochs(tx, &key, expected, &agent_namespaces).await?;
                        Self::check_epoch(tx, &fence, &key, expected).await?;
                    }
                    tx.execute(sqlx::query(DELETE_AGENT_ROWS_QUERY).bind(&key).bind(&agent_namespaces))
                        .await?;
                    if retain_epoch {
                        tx.execute(
                            sqlx::query(
                                "DELETE FROM indexed_key_epoch WHERE namespace IN (SELECT value FROM json_each(?3)) AND key = ?1 AND namespace <> ?2;",
                            )
                            .bind(&key)
                            .bind(fence).bind(&agent_namespaces),
                        )
                        .await?;
                    } else {
                        tx.execute(
                            sqlx::query("DELETE FROM indexed_key_epoch WHERE namespace IN (SELECT value FROM json_each(?2)) AND key = ?1;").bind(&key).bind(&agent_namespaces),
                        )
                        .await?;
                    }
                    Ok(())
                })
            })
            .await
            .map_err(|err| err.into_indexed_storage_error(Self::classify_repo_error))
    }

    async fn unseal_agent(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        state: &AgentIndexedState,
        epoch: ShardEpoch,
        record_epoch: ShardEpoch,
        valid_until: SystemTime,
        fingerprint: golem_common::model::AgentFingerprint,
    ) -> Result<UnsealAgentResult, IndexedStorageError> {
        let key = state.owned_agent_id.storage_key();
        if epoch < record_epoch {
            return Err(IndexedStorageError::Fenced {
                key,
                expected: epoch,
                actual: Some(record_epoch),
            });
        }
        let epoch_value = Self::to_i64(epoch.0, "epoch")?;
        let write_epoch = epoch_value;
        let agent_namespaces = self.agent_namespaces.clone();
        let deadline = valid_until
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|duration| i64::try_from(duration.as_millis()).ok());
        let fence = Self::namespace(state.fence_namespace());
        let primary = Self::namespace(state.primary_namespace());
        let marker = Self::namespace(state.marker_namespace());
        let namespaces: Vec<_> = state
            .epoch_namespaces()
            .into_iter()
            .map(Self::namespace)
            .collect();
        let mut manifests = Vec::new();
        for (level, pairs) in &state.manifests {
            for (id, value) in pairs.iter() {
                manifests.push((
                    Self::namespace(state.manifest_namespace(*level)),
                    Self::to_i64(*id, "manifest id")?,
                    value.clone(),
                ));
            }
        }
        let state = state.clone();
        let result = self.pool.with_tx_err::<_, UnsealTxError, _>(svc_name, api_name, |tx| {
            Box::pin(async move {
                Self::agent_epochs(tx, &key, epoch, &agent_namespaces).await?;
                let epochs: Vec<(String, String, i64)> = tx.fetch_all_as(sqlx::query_as(
                    "SELECT namespace, key, epoch FROM indexed_key_epoch WHERE namespace IN (SELECT value FROM json_each(?2)) AND key = ?1;",
                ).bind(&key).bind(&agent_namespaces)).await?;
                let stored = epochs.iter().find(|(namespace, row_key, _)| namespace == &fence && row_key == &key)
                    .map(|(_, _, stored)| *stored);
                FencedTxError::check_record(&key, epoch, stored, Self::negative_epoch_message)?;
                if Self::agent_has_data_in_tx(tx, &key, &agent_namespaces).await? {
                    let rows: Vec<(String, String, i64, Vec<u8>)> = tx.fetch_all_as(sqlx::query_as(
                        AGENT_ROWS_QUERY,
                    ).bind(&key).bind(&agent_namespaces)).await?;
                    let mut expected: BTreeMap<_, _> = manifests.iter().map(|(namespace, id, value)| {
                        ((namespace.clone(), *id), value.to_vec())
                    }).collect();
                    expected.insert((format!("{primary}-present"), 0), Vec::new());
                    expected.insert((marker.clone(), 0), Vec::new());
                    for (namespace, row_key, id, value) in &rows {
                        if state.matching_restoration_marker(namespace, *id as u64, value, fingerprint, Self::namespace)
                            .map_err(FencedTxError::Corrupt)?.is_some()
                            && row_key == &key
                        {
                            expected.insert((marker.clone(), 0), value.clone());
                        }
                    }
                    let exact_rows = rows.iter().all(|(_, row_key, _, _)| row_key == &key)
                        && super::indexed_rows_equal(
                            rows.into_iter().map(|(namespace, _, id, value)| ((namespace, id), value)),
                            expected,
                        );
                    if exact_rows {
                        let mut required: BTreeSet<_> = namespaces.iter().cloned().collect();
                        required.insert(fence.clone());
                        let exact_epochs = epochs.into_iter().all(|(namespace, row_key, stored)| {
                            if row_key == key {
                                required.remove(&namespace);
                            }
                            stored == epoch_value
                        });
                        return Ok(super::present_unseal_result(true, exact_epochs && required.is_empty()));
                    }
                    return Ok(super::present_unseal_result(false, false));
                }
                let Some(deadline) = deadline else {
                    return Ok(UnsealAgentResult::Expired);
                };
                // SQLite's clock has millisecond precision. Compare its next millisecond to
                // the floored deadline so rounding cannot admit a write after expiry.
                let updated = tx.execute(sqlx::query(
                    "UPDATE indexed_key_epoch SET epoch = ? WHERE namespace IN (SELECT value FROM json_each(?)) AND key = ? AND CAST(strftime('%s', 'now') AS INTEGER) * 1000 + CAST(substr(strftime('%f', 'now'), 4, 3) AS INTEGER) + 1 <= ?;",
                ).bind(write_epoch).bind(&agent_namespaces).bind(&key).bind(deadline)).await?;
                if updated.rows_affected() != epochs.len() as u64 {
                    return Err(UnsealTxError::Expired);
                }
                let mut required: BTreeSet<_> = namespaces.into_iter().collect();
                required.insert(fence);
                for namespace in required {
                    if epochs.iter().any(|(stored_namespace, row_key, _)| stored_namespace == &namespace && row_key == &key) {
                        continue;
                    }
                    let inserted = tx.execute(sqlx::query(
                        "INSERT INTO indexed_key_epoch (namespace, key, epoch) SELECT ?, ?, ? WHERE CAST(strftime('%s', 'now') AS INTEGER) * 1000 + CAST(substr(strftime('%f', 'now'), 4, 3) AS INTEGER) + 1 <= ?;",
                    ).bind(namespace).bind(&key).bind(write_epoch).bind(deadline)).await?;
                    if inserted.rows_affected() != 1 {
                        return Err(UnsealTxError::Expired);
                    }
                }
                for (namespace, id, value) in manifests {
                    tx.execute(sqlx::query("INSERT INTO index_storage (namespace, key, id, value) VALUES (?, ?, ?, ?);")
                        .bind(namespace).bind(&key).bind(id).bind(value.as_ref())).await?;
                }
                for (namespace, value) in [(format!("{primary}-present"), Vec::new()), (marker, super::SealMarker::fresh(fingerprint).encode().map_err(FencedTxError::Corrupt)?)] {
                    tx.execute(sqlx::query("INSERT INTO index_storage (namespace, key, id, value) VALUES (?, ?, 0, ?);")
                        .bind(namespace).bind(&key).bind(value)).await?;
                }
                let (in_time,): (bool,) = tx.fetch_one_as(sqlx::query_as(
                    "SELECT CAST(strftime('%s', 'now') AS INTEGER) * 1000 + CAST(substr(strftime('%f', 'now'), 4, 3) AS INTEGER) + 1 <= ?;",
                ).bind(deadline)).await?;
                if !in_time {
                    return Err(UnsealTxError::Expired);
                }
                Ok(UnsealAgentResult::Unsealed)
            })
        }).await;
        match result {
            Ok(result) => Ok(result),
            Err(UnsealTxError::Expired) => Ok(UnsealAgentResult::Expired),
            Err(UnsealTxError::Storage(error)) => {
                Err(error.into_indexed_storage_error(Self::classify_repo_error))
            }
        }
    }

    async fn remove_key_epoch_if_empty(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        epoch: ShardEpoch,
    ) -> Result<bool, IndexedStorageError> {
        let namespace = Self::namespace(namespace);
        let epoch = Self::to_i64(epoch.0, "epoch")?;
        let key = key.to_string();
        let agent_key = key.clone();
        let agent_namespaces = self.agent_namespaces.clone();
        self.pool.with_tx(svc_name, api_name, |tx| {
            Box::pin(async move {
                let removed = tx.execute(sqlx::query(
                    "DELETE FROM indexed_key_epoch WHERE namespace = ? AND key = ? AND epoch = ? AND NOT EXISTS(SELECT 1 FROM index_storage WHERE namespace IN (SELECT value FROM json_each(?)) AND key = ?);",
                ).bind(namespace).bind(key).bind(epoch).bind(&agent_namespaces).bind(&agent_key)).await?;
                Ok(removed.rows_affected() > 0)
            })
        }).await.map_err(Self::classify_repo_error)
    }

    async fn number_of_replicas(
        &self,
        _svc_name: &'static str,
        _api_name: &'static str,
    ) -> Result<u8, IndexedStorageError> {
        Ok(0)
    }

    async fn wait_for_replicas(
        &self,
        _svc_name: &'static str,
        _api_name: &'static str,
        _replicas: u8,
        _timeout: Duration,
    ) -> Result<u8, IndexedStorageError> {
        Ok(0)
    }

    async fn exists(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<bool, IndexedStorageError> {
        let namespace = Self::namespace(namespace);
        let query = sqlx::query_as::<_, (bool,)>(
            "SELECT EXISTS(SELECT 1 FROM index_storage WHERE namespace IN (?, ?) AND key = ?);",
        )
        .bind(format!("{namespace}-present"))
        .bind(namespace)
        .bind(key);

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_optional_as(query)
            .await
            .map(|row| row.unwrap_or((false,)).0)
            .map_err(Self::classify_repo_error)
    }

    async fn scan_stable(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageMetaNamespace,
        prefix: Option<&str>,
        resume: Option<ScanResume>,
        count: u64,
    ) -> Result<(Option<ScanResume>, Vec<String>), IndexedStorageError> {
        let bounds = super::stable_scan_key_bounds(prefix, resume, "SQLite")?;
        let namespace = Self::meta_namespace(namespace);
        let count_param = sqlx::types::Json(count);
        let query = match (bounds.inclusive, bounds.upper) {
            (true, Some(upper)) => sqlx::query_as(SCAN_INCLUSIVE_BOUNDED_QUERY)
                .bind(namespace.clone())
                .bind(bounds.lower.clone())
                .bind(upper.clone())
                .bind(format!("{namespace}-present"))
                .bind(bounds.lower)
                .bind(upper)
                .bind(count_param),
            (false, Some(upper)) => sqlx::query_as(SCAN_EXCLUSIVE_BOUNDED_QUERY)
                .bind(namespace.clone())
                .bind(bounds.lower.clone())
                .bind(upper.clone())
                .bind(format!("{namespace}-present"))
                .bind(bounds.lower)
                .bind(upper)
                .bind(count_param),
            (true, None) => sqlx::query_as(SCAN_INCLUSIVE_UNBOUNDED_QUERY)
                .bind(namespace.clone())
                .bind(bounds.lower.clone())
                .bind(format!("{namespace}-present"))
                .bind(bounds.lower)
                .bind(count_param),
            (false, None) => sqlx::query_as(SCAN_EXCLUSIVE_UNBOUNDED_QUERY)
                .bind(namespace.clone())
                .bind(bounds.lower.clone())
                .bind(format!("{namespace}-present"))
                .bind(bounds.lower)
                .bind(count_param),
        };

        let keys = self
            .pool
            .with_ro(svc_name, api_name)
            .fetch_all_as::<(String,), _>(query)
            .await
            .map(|keys| keys.into_iter().map(|k| k.0).collect::<Vec<String>>())
            .map_err(Self::classify_repo_error)?;

        Ok((super::last_key_resume(&keys, count), keys))
    }

    /// Delegates to [`Self::append_many`] so there is exactly one fenced write path: the epoch
    /// check has to happen in the same transaction as the insert.
    async fn append(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        id: u64,
        value: Vec<u8>,
        fence: WriteFence,
    ) -> Result<(), IndexedStorageError> {
        self.append_many(
            svc_name,
            api_name,
            entity_name,
            &namespace,
            key,
            vec![(id, Bytes::from(value))].into(),
            fence,
        )
        .await
    }

    async fn append_many(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: &IndexedStorageNamespace,
        key: &str,
        pairs: Arc<[(u64, Bytes)]>,
        fence: WriteFence,
    ) -> Result<(), IndexedStorageError> {
        let expected_epoch = fence.epoch();
        if pairs.is_empty() {
            return Ok(());
        }

        let classify: fn(RepoError) -> IndexedStorageError = match namespace {
            IndexedStorageNamespace::OpLog { .. } | IndexedStorageNamespace::StagedOpLog { .. } => {
                Self::classify_repo_error_primary_oplog_insert
            }
            IndexedStorageNamespace::BlobOplogManifest { .. } => {
                Self::classify_repo_error_manifest_insert
            }
            IndexedStorageNamespace::CompressedOpLog { .. }
            | IndexedStorageNamespace::SealedPresent { .. } => Self::classify_repo_error,
        };
        let namespace = Self::namespace((*namespace).clone());
        let key = key.to_string();
        for (_, value) in pairs.iter() {
            record_db_serialized_size(DB_TYPE, svc_name, entity_name, value.len());
        }

        self.pool
            .with_tx_err::<(), FencedTxError, _>(svc_name, api_name, |tx| {
                Box::pin(async move {
                    // SQLite has no `SELECT ... FOR UPDATE`, so labelled write transactions use
                    // `BEGIN IMMEDIATE` (golem-service-base db/sqlite.rs). The write lock covers
                    // this epoch check and insert atomically, including when another process uses
                    // the same SQLite file; a competing writer waits via SQLite's busy timeout.
                    if let Some(expected) = expected_epoch {
                        Self::check_epoch(tx, &namespace, &key, expected).await?;
                    }

                    for (id, value) in pairs.iter() {
                        tx.execute(
                            sqlx::query(
                                "INSERT INTO index_storage (namespace, key, id, value) VALUES (?,?,?,?);",
                            )
                            .bind(namespace.as_str())
                            .bind(key.as_str())
                            .bind(sqlx::types::Json(*id))
                            .bind(value.as_ref()),
                        )
                        .await?;
                    }

                    Ok(())
                })
            })
            .await
            .map_err(|err| err.into_indexed_storage_error(classify))
    }

    /// SQLite's half of [`IndexedStorage::set_key_epoch`], which states the rule this
    /// enforces. The unqualified `epoch` in the `WHERE` is the existing row's, and `excluded` is
    /// the row being written.
    async fn set_key_epoch(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        new_epoch: ShardEpoch,
        scope: super::KeyEpochScope<'_>,
        remove_if_absent: bool,
    ) -> Result<KeyEpochClaim, IndexedStorageError> {
        let namespace = Self::namespace(namespace);
        // `i64`, not `u64`: sqlx has no `Encode<Sqlite>` for `u64`, which is why ids elsewhere in
        // this file go through `Json`. That encodes as TEXT, and comparison affinity is applied
        // per operand, so this column stays integer-bound everywhere. Checked (see `to_i64`)
        // rather than `as i64`, which would silently wrap an out-of-range epoch to negative.
        let epoch = Self::to_i64(new_epoch.0, "epoch")?;
        let presence_namespaces = match scope {
            super::KeyEpochScope::Namespaces(namespaces) => namespaces,
            super::KeyEpochScope::Agent => &[],
        };
        let presence_namespaces: BTreeSet<_> = presence_namespaces
            .iter()
            .cloned()
            .map(Self::namespace)
            .chain(std::iter::once(namespace.clone()))
            .collect();
        let agent_scope = matches!(scope, super::KeyEpochScope::Agent);
        let agent_namespaces = self.agent_namespaces.clone();
        let key = key.to_string();
        self.pool.with_tx_err::<KeyEpochClaim, FencedTxError, _>(svc_name, api_name, |tx| {
            Box::pin(async move {
                if agent_scope {
                    Self::agent_epochs(tx, &key, new_epoch, &agent_namespaces).await?;
                }
                let stored: Option<(i64,)> = tx.fetch_optional_as(sqlx::query_as(
                    "SELECT epoch FROM indexed_key_epoch WHERE namespace = ? AND key = ?;"
                ).bind(&namespace).bind(&key)).await?;
                let change = match stored {
                    None => KeyEpochChange::Inserted,
                    Some((stored,)) if stored < epoch => KeyEpochChange::Raised,
                    Some(_) => KeyEpochChange::Unchanged,
                };
                let result = tx.execute(sqlx::query(
                    r#"INSERT INTO indexed_key_epoch (namespace, key, epoch) VALUES (?, ?, ?)
                       ON CONFLICT(namespace, key) DO UPDATE SET epoch = excluded.epoch
                       WHERE epoch <= excluded.epoch;"#,
                ).bind(&namespace).bind(&key).bind(epoch)).await?;
                if result.rows_affected() == 0 {
                    Self::check_epoch(tx, &namespace, &key, new_epoch).await?;
                }
                if agent_scope {
                    if Self::agent_has_data_in_tx(tx, &key, &agent_namespaces).await? {
                        return Ok(KeyEpochClaim { has_data: true, change });
                    }
                } else {
                    for presence_namespace in presence_namespaces {
                    let (present,): (bool,) = tx.fetch_one_as(sqlx::query_as(
                        "SELECT EXISTS(SELECT 1 FROM index_storage WHERE namespace IN (?, ?) AND key = ?);",
                    ).bind(format!("{presence_namespace}-present")).bind(presence_namespace).bind(&key)).await?;
                    if present {
                        return Ok(KeyEpochClaim { has_data: true, change });
                    }
                }
                }
                if remove_if_absent && change == KeyEpochChange::Inserted {
                    tx.execute(sqlx::query("DELETE FROM indexed_key_epoch WHERE namespace = ? AND key = ? AND epoch = ?;")
                        .bind(namespace).bind(key).bind(epoch)).await?;
                }
                Ok(KeyEpochClaim { has_data: false, change })
            })
        }).await.map_err(|err| err.into_indexed_storage_error(Self::classify_repo_error))
    }

    async fn delete_empty_with_epoch(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        fence: WriteFence,
    ) -> Result<bool, IndexedStorageError> {
        let expected_epoch = fence.epoch();
        let namespace = Self::namespace(namespace);
        let key = key.to_string();
        self.pool
            .with_tx_err::<bool, FencedTxError, _>(svc_name, api_name, |tx| {
                Box::pin(async move {
                    // The single-connection write pool makes the check, the emptiness test and
                    // the delete one step, as it does for an append (see `append_many`).
                    if let Some(expected) = expected_epoch {
                        Self::check_epoch(tx, &namespace, &key, expected).await?;
                    }
                    let (has_entries,): (bool,) = tx
                        .fetch_one_as(
                            sqlx::query_as(
                                "SELECT EXISTS(SELECT 1 FROM index_storage WHERE namespace = ? AND key = ?);",
                            )
                            .bind(namespace.clone())
                            .bind(key.clone()),
                        )
                        .await?;
                    if has_entries {
                        return Ok(false);
                    }
                    tx.execute(
                        sqlx::query("DELETE FROM index_storage WHERE namespace = ? AND key = ?;")
                            .bind(format!("{namespace}-present"))
                            .bind(key.clone()),
                    )
                    .await?;
                    Ok(true)
                })
            })
            .await
            .map_err(|err| err.into_indexed_storage_error(Self::classify_repo_error))
    }

    async fn delete_with_epoch(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        fence: DeleteFence,
    ) -> Result<(), IndexedStorageError> {
        let (expected_epoch, retain_epoch) = fence.parts();
        let retained_epoch = expected_epoch
            .filter(|_| retain_epoch)
            .map(|epoch| Self::to_i64(epoch.0, "epoch"))
            .transpose()?;
        let mode = match &namespace {
            IndexedStorageNamespace::SealedPresent { agent_mode, .. }
            | IndexedStorageNamespace::OpLog { agent_mode, .. }
            | IndexedStorageNamespace::StagedOpLog { agent_mode, .. }
            | IndexedStorageNamespace::CompressedOpLog { agent_mode, .. }
            | IndexedStorageNamespace::BlobOplogManifest { agent_mode, .. } => *agent_mode,
        };
        let seal_marker = format!("{}-worker-sealed-present", super::agent_mode_prefix(mode));
        let namespace = Self::namespace(namespace);
        let key = key.to_string();
        let agent_namespaces = self.agent_namespaces.clone();
        self.pool
            .with_tx_err::<(), FencedTxError, _>(svc_name, api_name, |tx| {
                Box::pin(async move {
                    // The single-connection write pool makes the check and the deletes one
                    // step, as it does for an append (see `append_many`).
                    if let Some(expected) = expected_epoch {
                        let stored = Self::stored_epoch(tx, &namespace, &key).await?;
                        // Neither a record nor entries: the key is already gone, most often taken
                        // by an earlier attempt of this same deletion whose later steps failed, and
                        // a writer that lost the key has nothing here to destroy. Refusing would
                        // leave that deletion unable to finish.
                        if stored.is_none() {
                            let (has_entries,): (bool,) = tx
                                .fetch_one_as(
                                    sqlx::query_as(
                                        "SELECT EXISTS(SELECT 1 FROM index_storage WHERE namespace IN (?, ?) AND key = ?);",
                                    )
                                    .bind(format!("{namespace}-present"))
                                    .bind(namespace.clone())
                                    .bind(key.clone()),
                                )
                                .await?;
                            if !has_entries {
                                if !retain_epoch {
                                    return Ok(());
                                }
                                Self::agent_epochs(tx, &key, expected, &agent_namespaces).await?;
                            } else {
                                FencedTxError::check_record(
                                    &key,
                                    expected,
                                    stored,
                                    Self::negative_epoch_message,
                                )?;
                            }
                        } else {
                            FencedTxError::check_record(
                                &key,
                                expected,
                                stored,
                                Self::negative_epoch_message,
                            )?;
                        }
                    }
                    tx.execute(
                        sqlx::query(
                            "DELETE FROM index_storage WHERE namespace IN (?, ?) AND key = ?;",
                        )
                        .bind(format!("{namespace}-present"))
                        .bind(namespace.clone())
                        .bind(key.clone()),
                    )
                    .await?;
                    if let Some(epoch) = retained_epoch {
                        tx.execute(sqlx::query("DELETE FROM index_storage WHERE namespace = ? AND key = ?;")
                            .bind(seal_marker).bind(&key)).await?;
                        tx.execute(sqlx::query("INSERT INTO indexed_key_epoch (namespace, key, epoch) VALUES (?, ?, ?) ON CONFLICT(namespace, key) DO UPDATE SET epoch = excluded.epoch;")
                            .bind(namespace).bind(key).bind(epoch)).await?;
                    } else {
                        tx.execute(
                            sqlx::query(
                                "DELETE FROM indexed_key_epoch WHERE namespace = ? AND key = ?;",
                            )
                            .bind(namespace)
                            .bind(key),
                        )
                        .await?;
                    }
                    Ok(())
                })
            })
            .await
            .map_err(|err| err.into_indexed_storage_error(Self::classify_repo_error))
    }

    async fn move_if_absent(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        source_namespace: IndexedStorageNamespace,
        source_key: &str,
        target_namespace: IndexedStorageNamespace,
        target_key: &str,
        expected_last_id: u64,
        fence: WriteFence,
    ) -> Result<bool, IndexedStorageError> {
        let expected_epoch = fence.epoch();
        if expected_last_id == 0 {
            return Err(IndexedStorageError::Other(
                "source index expected tip must be greater than zero".to_string(),
            ));
        }
        let expected = i64::try_from(expected_last_id).map_err(|_| {
            IndexedStorageError::Other("source index tip exceeds storage range".into())
        })?;
        let source_namespace = Self::namespace(source_namespace);
        let target_namespace = Self::namespace(target_namespace);
        let source_key = source_key.to_string();
        let target_key = target_key.to_string();
        let agent_namespaces = self.agent_namespaces.clone();
        let result = self.pool
            .with_tx_err::<bool, FencedTxError, _>(svc_name, api_name, |tx| {
                async move {
                    // Acquire the write lock before reading the source. A read-first
                    // transaction cannot upgrade its snapshot after a concurrent write.
                    if let Some(expected) = expected_epoch {
                        Self::check_epoch(tx, &target_namespace, &target_key, expected).await?;
                        if Self::agent_has_data_in_tx(tx, &target_key, &agent_namespaces).await? {
                            return Ok(false);
                        }
                    }
                    let claimed = tx
                        .execute(
                            sqlx::query("INSERT INTO index_storage (namespace, key, id, value) SELECT ?, ?, 0, x'' WHERE NOT EXISTS(SELECT 1 FROM index_storage WHERE namespace IN (?, ?) AND key = ?);")
                                .bind(format!("{target_namespace}-present"))
                                .bind(&target_key)
                                .bind(&target_namespace)
                                .bind(format!("{target_namespace}-present"))
                                .bind(&target_key),
                        )
                        .await?;
                    if claimed.rows_affected() == 0 {
                        return Ok(false);
                    }
                    let source: (i64, Option<i64>, Option<i64>) = tx
                        .fetch_one_as(
                            sqlx::query_as("SELECT COUNT(*), MIN(id), MAX(id) FROM index_storage WHERE namespace = ? AND key = ?;")
                                .bind(&source_namespace)
                                .bind(&source_key),
                        )
                        .await?;
                    if source != (expected, Some(1), Some(expected)) {
                        return Err(FencedTxError::Corrupt("source index is missing, empty, gapped, or has an unexpected tip".into()));
                    }
                    tx.execute(
                        sqlx::query("UPDATE index_storage SET namespace = ?, key = ? WHERE namespace = ? AND key = ?;")
                            .bind(&target_namespace)
                            .bind(&target_key)
                            .bind(&source_namespace)
                            .bind(&source_key),
                    ).await?;
                    tx.execute(sqlx::query("DELETE FROM index_storage WHERE namespace IN (?, ?) AND key = ?;")
                        .bind(&source_namespace).bind(format!("{source_namespace}-present")).bind(&source_key)).await?;
                    Ok(true)
                }.boxed()
            })
            .await;
        match result {
            Err(FencedTxError::Repo(err)) if err.is_unique_violation() => Ok(false),
            result => result.map_err(|err| {
                err.into_indexed_storage_error(Self::classify_repo_error_primary_oplog_insert)
            }),
        }
    }

    async fn length_observed(
        &self,
        svc: &'static str,
        api: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        sink: &super::AgentObservationSink,
    ) -> Result<u64, IndexedStorageError> {
        let rows = self
            .observed_read(svc, api, namespace, key, super::ObservedRead::Length, sink)
            .await?;
        Ok(rows[0].0)
    }

    async fn length(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<u64, IndexedStorageError> {
        let query = sqlx::query_as::<_, (i64,)>(
            "SELECT COUNT(*) FROM index_storage WHERE namespace = ? AND key = ?;",
        )
        .bind(Self::namespace(namespace))
        .bind(key);

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_optional_as(query)
            .await
            .map(|row| row.map(|r| r.0 as u64).unwrap_or(0))
            .map_err(Self::classify_repo_error)
    }

    async fn delete(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<(), IndexedStorageError> {
        let namespace = Self::namespace(namespace);
        let query = sqlx::query("DELETE FROM index_storage WHERE namespace IN (?, ?) AND key = ?;")
            .bind(format!("{namespace}-present"))
            .bind(namespace)
            .bind(key);

        self.pool
            .with_rw(svc_name, api_name)
            .execute(query)
            .await
            .map(|_| ())
            .map_err(Self::classify_repo_error)
    }

    async fn read(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        _entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        start_id: u64,
        end_id: u64,
    ) -> Result<Vec<(u64, Vec<u8>)>, IndexedStorageError> {
        let query = sqlx::query_as(
            "SELECT id, value FROM index_storage WHERE namespace = ? AND key = ? AND id BETWEEN ? AND ?;",
        )
            .bind(Self::namespace(namespace))
            .bind(key)
            .bind(sqlx::types::Json(start_id))
            .bind(sqlx::types::Json(end_id));

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_all_as::<DBIdValue, _>(query)
            .await
            .map(|vec| vec.into_iter().map(|row| row.into_pair()).collect())
            .map_err(Self::classify_repo_error)
    }

    async fn first(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        _entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        let query = sqlx::query_as(
                    "SELECT id, value FROM index_storage WHERE namespace = ? AND key = ? ORDER BY id ASC LIMIT 1;",
                )
                    .bind(Self::namespace(namespace))
                    .bind(key);

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_optional_as::<DBIdValue, _>(query)
            .await
            .map(|op| op.map(|row| row.into_pair()))
            .map_err(Self::classify_repo_error)
    }

    async fn last(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        _entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        let query = sqlx::query_as(
                    "SELECT id, value FROM index_storage WHERE namespace = ? AND key = ? ORDER BY id DESC LIMIT 1;",
                )
                .bind(Self::namespace(namespace))
                .bind(key);

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_optional_as::<DBIdValue, _>(query)
            .await
            .map(|op| op.map(|row| row.into_pair()))
            .map_err(Self::classify_repo_error)
    }

    async fn last_id(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        _entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<Option<u64>, IndexedStorageError> {
        let query = sqlx::query_as::<_, (i64,)>(
            "SELECT id FROM index_storage WHERE namespace = ? AND key = ? ORDER BY id DESC LIMIT 1;",
        )
        .bind(Self::namespace(namespace))
        .bind(key);

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_optional_as::<(i64,), _>(query)
            .await
            .map(|op| op.map(|row| row.0 as u64))
            .map_err(Self::classify_repo_error)
    }

    async fn closest(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        _entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        id: u64,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        let query = sqlx::query_as(
            "SELECT id, value FROM index_storage WHERE namespace = ? AND key = ? AND id >= ? ORDER BY id ASC LIMIT 1;",
        )
            .bind(Self::namespace(namespace))
            .bind(key)
            .bind(sqlx::types::Json(id));

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_optional_as::<DBIdValue, _>(query)
            .await
            .map(|op| op.map(|row| row.into_pair()))
            .map_err(Self::classify_repo_error)
    }

    async fn drop_prefix(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        last_dropped_id: u64,
        fence: WriteFence,
    ) -> Result<(), IndexedStorageError> {
        let expected_epoch = fence.epoch();
        let delete_if_empty = matches!(
            &namespace,
            IndexedStorageNamespace::CompressedOpLog { .. }
                | IndexedStorageNamespace::BlobOplogManifest { .. }
        );
        let namespace = Self::namespace(namespace);
        let key = key.to_string();
        self.pool
            .with_tx_err::<(), FencedTxError, _>(svc_name, api_name, |tx| {
                Box::pin(async move {
                    // The single-connection write pool makes the check and the trim one step,
                    // as it does for an append (see `append_many`).
                    if let Some(expected) = expected_epoch {
                        Self::check_epoch(tx, &namespace, &key, expected).await?;
                    }
                    tx.execute(sqlx::query(
                        "INSERT OR IGNORE INTO index_storage (namespace, key, id, value) SELECT ?, ?, 0, x'' WHERE EXISTS (SELECT 1 FROM index_storage WHERE namespace = ? AND key = ?);")
                        .bind(format!("{namespace}-present")).bind(&key).bind(&namespace).bind(&key)).await?;
                    tx.execute(sqlx::query("DELETE FROM index_storage WHERE namespace = ? AND key = ? AND id <= ?;")
                        .bind(&namespace).bind(&key).bind(sqlx::types::Json(last_dropped_id))).await?;
                    if delete_if_empty {
                        tx.execute(sqlx::query(
                            "DELETE FROM index_storage WHERE namespace = ? AND key = ? AND NOT EXISTS (SELECT 1 FROM index_storage WHERE namespace = ? AND key = ?);",
                        )
                        .bind(format!("{namespace}-present"))
                        .bind(&key)
                        .bind(&namespace)
                        .bind(&key)).await?;
                    }
                    Ok(())
                })
            })
            .await
            .map_err(|err| err.into_indexed_storage_error(Self::classify_repo_error))
    }
}

#[derive(sqlx::FromRow, Debug)]
struct DBIdValue {
    pub id: i64,
    value: Vec<u8>,
}

impl DBIdValue {
    fn into_pair(self) -> (u64, Vec<u8>) {
        (self.id as u64, self.value)
    }
}

#[cfg(test)]
mod tests;

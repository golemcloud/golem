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
    FencedTxError, IndexedStorage, IndexedStorageError, IndexedStorageMetaNamespace,
    IndexedStorageNamespace, ScanResume,
};
use crate::services::golem_config::IndexedStoragePostgresConfig;
use async_trait::async_trait;
use bytes::Bytes;
use futures::FutureExt;
use golem_common::SafeDisplay;
use golem_common::model::ShardEpoch;
use golem_service_base::db::postgres::{PostgresLabelledTransaction, PostgresPool};
use golem_service_base::db::{Pool, PoolApi};
use golem_service_base::migration::{IncludedMigrationsDir, Migrations};
use golem_service_base::repo::RepoError;
use golem_service_support::metrics::db::record_db_serialized_size;
use include_dir::include_dir;
use sqlx::{Postgres, QueryBuilder};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use uuid::Uuid;

static DB_MIGRATIONS: include_dir::Dir = include_dir!("$CARGO_MANIFEST_DIR/db/migration/indexed");

const DB_TYPE: &str = "postgres";

#[derive(Debug, Clone)]
pub struct PostgresIndexedStorage {
    pool: PostgresPool,
    drop_prefix_delete_batch_size: u64,
    semaphore: Option<Arc<Semaphore>>,
}

impl PostgresIndexedStorage {
    const APPEND_MANY_CHUNK_SIZE: usize = 1024;

    pub async fn configured(config: &IndexedStoragePostgresConfig) -> Result<Self, String> {
        if config.drop_prefix_delete_batch_size == 0 {
            return Err(
                "Postgres indexed storage drop_prefix_delete_batch_size must be greater than 0"
                    .to_string(),
            );
        }

        let migrations = IncludedMigrationsDir::new(&DB_MIGRATIONS);
        golem_service_base::db::postgres::migrate(
            &config.postgres,
            migrations.postgres_migrations(),
        )
        .await
        .map_err(|err| format!("Postgres indexed storage migration failed: {err:?}"))?;

        let pool = PostgresPool::configured(&config.postgres)
            .await
            .map_err(|err| {
                format!("Postgres indexed storage pool initialization failed: {err:?}")
            })?;

        let semaphore = {
            let max_ops = config
                .max_concurrent_ops
                .unwrap_or_else(|| config.postgres.max_connections.saturating_sub(2).max(1));
            Some(Arc::new(Semaphore::new(max_ops as usize)))
        };

        Ok(Self {
            pool,
            drop_prefix_delete_batch_size: config.drop_prefix_delete_batch_size,
            semaphore,
        })
    }

    pub async fn new(pool: PostgresPool) -> Result<Self, String> {
        Ok(Self {
            pool,
            drop_prefix_delete_batch_size: 1024,
            semaphore: None,
        })
    }

    pub async fn run_metrics_loop(&self) -> anyhow::Result<()> {
        self.pool.run_metrics_loop("indexed_storage").await
    }

    fn namespace(namespace: IndexedStorageNamespace) -> String {
        match namespace {
            IndexedStorageNamespace::OpLog {
                owned_agent_id: _,
                agent_mode,
            } => {
                let mode = super::agent_mode_prefix(agent_mode);
                format!("{mode}-worker-oplog")
            }
            IndexedStorageNamespace::StagedOpLog {
                owned_agent_id: _,
                agent_mode,
            } => {
                let mode = super::agent_mode_prefix(agent_mode);
                format!("{mode}-worker-staged-oplog")
            }
            IndexedStorageNamespace::ArchiveWriteClaim { agent_mode, .. } => {
                let mode = super::agent_mode_prefix(agent_mode);
                format!("{mode}-archive-write-claim")
            }
            IndexedStorageNamespace::CompressedOpLog {
                owned_agent_id: _,
                agent_mode,
                level,
            } => {
                let mode = super::agent_mode_prefix(agent_mode);
                format!("{mode}-worker-c{level}-oplog")
            }
            IndexedStorageNamespace::BlobOplogFence {
                owned_agent_id: _,
                agent_mode,
                level,
            } => {
                let mode = super::agent_mode_prefix(agent_mode);
                format!("{mode}-worker-b{level}-oplog")
            }
        }
    }

    fn meta_namespace(namespace: IndexedStorageMetaNamespace) -> String {
        match namespace {
            IndexedStorageMetaNamespace::Oplog { agent_mode } => {
                let mode = super::agent_mode_prefix(agent_mode);
                format!("{mode}-worker-oplog")
            }
            IndexedStorageMetaNamespace::CompressedOplog { agent_mode, level } => {
                let mode = super::agent_mode_prefix(agent_mode);
                format!("{mode}-worker-c{level}-oplog")
            }
        }
    }

    /// Removes the archive write claim in `claim_namespace` of the agent inside `tx`, if a
    /// namespace is given.
    async fn delete_archive_claim(
        tx: &mut PostgresLabelledTransaction,
        claim_namespace: Option<&str>,
        env: Uuid,
        agent: Uuid,
    ) -> Result<(), RepoError> {
        if let Some(claim_namespace) = claim_namespace {
            tx.execute(
                sqlx::query(
                    "DELETE FROM index_storage WHERE namespace = $1 AND env = $2 AND agent = $3;",
                )
                .bind(claim_namespace.to_string())
                .bind(env)
                .bind(agent),
            )
            .await?;
        }
        Ok(())
    }

    fn key(namespace: &mut String, key: &str) -> Result<(Uuid, Uuid), IndexedStorageError> {
        let (key, stage) = match key.split_once('#') {
            Some((key, stage)) if namespace.ends_with("-worker-staged-oplog") => {
                let parsed = Uuid::parse_str(stage).map_err(|_| {
                    IndexedStorageError::Other("invalid Postgres staged oplog key".into())
                })?;
                if parsed.to_string() != stage {
                    return Err(IndexedStorageError::Other(
                        "noncanonical Postgres stage UUID".into(),
                    ));
                }
                (key, Some(parsed))
            }
            _ => (key, None),
        };
        let owned = golem_common::model::OwnedAgentId::from_storage_key(key).ok_or_else(|| {
            IndexedStorageError::Other(
                "Postgres indexed storage requires a canonical env/agent key".into(),
            )
        })?;
        if let Some(stage) = stage {
            namespace.push('#');
            namespace.push_str(&stage.to_string());
        }
        Ok((owned.environment_id.0, owned.agent_id.as_uuid()))
    }

    /// The first canonical key at or after an arbitrary text bound. Fixed separators and hex
    /// digits make the canonical domain ordered exactly like the pair of UUID columns.
    fn scan_bound(text: &str) -> Option<(Uuid, Uuid)> {
        const HEX: &[u8] = b"0123456789abcdef";
        const MIN: &[u8; 73] =
            b"00000000-0000-0000-0000-000000000000/00000000-0000-0000-0000-000000000000";
        let allowed = |i: usize| match MIN[i] {
            b'-' => &b"-"[..],
            b'/' => &b"/"[..],
            _ => HEX,
        };
        let mut key = *MIN;
        let input = text.as_bytes();
        let mut i = 0;
        while i < input.len().min(key.len()) {
            if let Some(&digit) = allowed(i).iter().find(|&&digit| digit >= input[i]) {
                key[i] = digit;
                if digit > input[i] {
                    break;
                }
                i += 1;
            } else {
                break;
            }
        }
        if (i < input.len().min(key.len()) && key[i] < input[i])
            || input.len() > key.len() && i == key.len()
        {
            loop {
                if i == 0 {
                    return None;
                }
                i -= 1;
                if let Some(&next) = allowed(i).iter().find(|&&digit| digit > key[i]) {
                    key[i] = next;
                    key[i + 1..].copy_from_slice(&MIN[i + 1..]);
                    break;
                }
            }
        }
        let key = std::str::from_utf8(&key).expect("canonical ASCII key");
        Some((key[..36].parse().unwrap(), key[37..].parse().unwrap()))
    }

    fn to_i64(value: u64, field_name: &'static str) -> Result<i64, IndexedStorageError> {
        i64::try_from(value).map_err(|_| {
            IndexedStorageError::Other(format!(
                "Postgres indexed storage cannot represent {field_name}={value} as i64"
            ))
        })
    }

    /// A stored epoch that will not fit a `u64` is corruption, not a fence. `to_i64` refuses to
    /// write one, so a negative column value came from outside this code - and reading it back as
    /// `u64` would wrap it into a near-ceiling epoch that fences every writer out of the key.
    fn negative_epoch_message(value: i64, key: &str) -> String {
        format!("Postgres indexed storage read a negative epoch {value} for key '{key}'")
    }

    /// The writer generation recorded for `key`, read inside `tx`, and holding its row until `tx` ends: a writer recording a new generation for the key waits
    /// for this transaction.
    async fn stored_epoch(
        tx: &mut PostgresLabelledTransaction,
        namespace: &str,
        env: Uuid,
        agent: Uuid,
    ) -> Result<Option<i64>, RepoError> {
        let stored: Option<(i64,)> = tx
            .fetch_optional_as(
                sqlx::query_as(
                    "SELECT epoch FROM indexed_key_epoch WHERE namespace = $1 AND env = $2 AND agent = $3 FOR UPDATE;",
                )
                .bind(namespace.to_string())
                .bind(env)
                .bind(agent),
            )
            .await?;
        Ok(stored.map(|(epoch,)| epoch))
    }

    /// Refuses the write `tx` makes unless `expected` is the generation recorded for `key`.
    async fn check_epoch(
        tx: &mut PostgresLabelledTransaction,
        namespace: &str,
        key: &str,
        env: Uuid,
        agent: Uuid,
        expected: ShardEpoch,
    ) -> Result<(), FencedTxError> {
        let stored = Self::stored_epoch(tx, namespace, env, agent).await?;
        FencedTxError::check_record(key, expected, stored, Self::negative_epoch_message)
    }

    fn classify_repo_error(err: RepoError, primary_oplog_insert: bool) -> IndexedStorageError {
        if primary_oplog_insert && err.is_pool_timeout() {
            IndexedStorageError::Transient(err.to_string())
        } else if primary_oplog_insert && err.is_transient() {
            IndexedStorageError::Indeterminate(err.to_string())
        } else if primary_oplog_insert && err.is_unique_violation() {
            IndexedStorageError::Conflict(format!(
                "possible shard ownership mismatch while writing oplog: {}",
                err.to_safe_string()
            ))
        } else if err.is_transient() {
            IndexedStorageError::Transient(err.to_string())
        } else {
            IndexedStorageError::Other(err.to_safe_string())
        }
    }

    fn classify_repo_error_general(err: RepoError) -> IndexedStorageError {
        Self::classify_repo_error(err, false)
    }

    /// The oplog-insert classifier as a plain `fn`, so it can be handed to
    /// [`FencedTxError::into_indexed_storage_error`], which takes a function pointer.
    fn classify_repo_error_oplog_insert(err: RepoError) -> IndexedStorageError {
        Self::classify_repo_error(err, true)
    }

    /// The transactional half of `append_many`, and with `claim` only while the archive write
    /// claim in its namespace holds exactly its bytes. Answers whether it wrote.
    #[allow(clippy::too_many_arguments)]
    async fn append_many_in_tx(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: String,
        env: Uuid,
        agent: Uuid,
        key: String,
        pairs: Arc<[(u64, Bytes)]>,
        expected_epoch: Option<ShardEpoch>,
        claim: Option<(String, Vec<u8>)>,
        classify: fn(RepoError) -> IndexedStorageError,
    ) -> Result<bool, IndexedStorageError> {
        self.pool
            .with_tx_err::<bool, FencedTxError, _>(svc_name, api_name, |tx| {
                async move {
                    // Inside the insert transaction, and holding the row, so a writer that has
                    // lost the shard cannot slip a batch in between the check and the insert.
                    // `FOR UPDATE` is what serialises two executors racing over the same oplog.
                    if let Some(expected) = expected_epoch {
                        Self::check_epoch(tx, &namespace, &key, env, agent, expected).await?;
                    }
                    if let Some((claim_namespace, claim)) = &claim
                        && !Self::holds_claim(tx, claim_namespace, env, agent, claim).await?
                    {
                        return Ok(false);
                    }

                    for chunk in pairs.chunks(Self::APPEND_MANY_CHUNK_SIZE) {
                        let mut query_builder = QueryBuilder::<Postgres>::new(
                            "INSERT INTO index_storage (namespace, env, agent, id, value) ",
                        );

                        query_builder.push_values(chunk.iter(), |mut builder, (id, value)| {
                            builder
                                .push_bind(namespace.as_str())
                                .push_bind(env)
                                .push_bind(agent)
                                .push_bind(i64::try_from(*id).expect("validated oplog index"))
                                .push_bind(value.as_ref());
                        });

                        let query = query_builder.build();
                        tx.execute(query).await?;
                    }

                    Ok(true)
                }
                .boxed()
            })
            .await
            .map_err(|err| err.into_indexed_storage_error(classify))
    }
    /// `drop_prefix`, and with `claim` only while the archive write claim in its namespace holds
    /// exactly its bytes. Answers whether it trimmed.
    #[allow(clippy::too_many_arguments)]
    async fn drop_prefix_if_claim(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        last_dropped_id: u64,
        expected_epoch: Option<ShardEpoch>,
        claim: Option<(String, Vec<u8>)>,
    ) -> Result<bool, IndexedStorageError> {
        let _permit = self.acquire_permit().await;
        let delete_if_empty = matches!(&namespace, IndexedStorageNamespace::CompressedOpLog { .. });
        let mut namespace = Self::namespace(namespace);
        let (env, agent) = Self::key(&mut namespace, key)?;
        let key = key.to_string();
        let last_dropped_id = Self::to_i64(last_dropped_id, "last_dropped_id")?;
        let batch_size_i64 = Self::to_i64(
            self.drop_prefix_delete_batch_size,
            "drop_prefix_delete_batch_size",
        )?;
        let delete_batch_size = self.drop_prefix_delete_batch_size;
        self.pool
            .with_tx_err::<bool, FencedTxError, _>(svc_name, api_name, |tx| {
                async move {
                    // Holding the row, as an append does: the whole trim happens inside one
                    // ownership generation, so a stale executor's archive transfer cannot
                    // destroy entries the new owner accepted.
                    if let Some(expected) = expected_epoch {
                        Self::check_epoch(tx, &namespace, &key, env, agent, expected).await?;
                    }
                    if let Some((claim_namespace, claim)) = &claim
                        && !Self::holds_claim(tx, claim_namespace, env, agent, claim).await?
                    {
                        return Ok(false);
                    }
                    tx.execute(sqlx::query(
                        "INSERT INTO index_storage (namespace, env, agent, id, value) SELECT $1, $2, $3, 0, ''::bytea WHERE EXISTS (SELECT 1 FROM index_storage WHERE namespace = $4 AND env = $2 AND agent = $3) ON CONFLICT DO NOTHING;")
                        .bind(format!("{namespace}-present")).bind(env).bind(agent).bind(&namespace)).await?;
                    let mut deleted_rows = delete_batch_size;

                    while deleted_rows >= delete_batch_size {
                        let query = sqlx::query(
                            "WITH rows AS (SELECT ctid FROM index_storage WHERE namespace = $1 AND env = $2 AND agent = $3 AND id <= $4 ORDER BY id LIMIT $5) DELETE FROM index_storage t USING rows WHERE t.ctid = rows.ctid;",
                        )
                        .bind(&namespace)
                        .bind(env)
                        .bind(agent)
                        .bind(last_dropped_id)
                        .bind(batch_size_i64);

                        deleted_rows = tx.execute(query).await?.rows_affected();
                    }

                    if delete_if_empty {
                        tx.execute(
                            sqlx::query(
                                "DELETE FROM index_storage WHERE namespace = $1 AND env = $2 AND agent = $3 AND NOT EXISTS (SELECT 1 FROM index_storage WHERE namespace = $4 AND env = $2 AND agent = $3);",
                            )
                            .bind(format!("{namespace}-present"))
                            .bind(env)
                            .bind(agent)
                            .bind(&namespace),
                        )
                        .await?;
                    }

                    Ok(true)
                }
                .boxed()
            })
            .await
            .map_err(|err| err.into_indexed_storage_error(Self::classify_repo_error_general))
    }

    /// Whether the archive write claim of the agent in `claim_namespace` holds exactly `claim`,
    /// read inside `tx` and holding its row until `tx` ends, so a change of the claim waits for
    /// this transaction.
    async fn holds_claim(
        tx: &mut PostgresLabelledTransaction,
        claim_namespace: &str,
        env: Uuid,
        agent: Uuid,
        claim: &[u8],
    ) -> Result<bool, RepoError> {
        let stored: Option<(Vec<u8>,)> = tx
            .fetch_optional_as(
                sqlx::query_as(
                    "SELECT value FROM index_storage WHERE namespace = $1 AND env = $2 AND agent = $3 AND id = 0 FOR SHARE;",
                )
                .bind(claim_namespace.to_string())
                .bind(env)
                .bind(agent),
            )
            .await?;
        Ok(stored.is_some_and(|(stored,)| stored == claim))
    }

    async fn acquire_permit(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        match &self.semaphore {
            Some(sem) => Some(sem.clone().acquire_owned().await.expect("semaphore closed")),
            None => None,
        }
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl IndexedStorage for PostgresIndexedStorage {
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
        let _permit = self.acquire_permit().await;
        let mut namespace = Self::namespace(namespace);
        let (env, agent) = Self::key(&mut namespace, key)?;
        let query = sqlx::query_as::<_, (bool,)>(
            "SELECT EXISTS(SELECT 1 FROM index_storage WHERE namespace IN ($1, $2) AND env = $3 AND agent = $4);",
        )
        .bind(format!("{namespace}-present"))
        .bind(namespace)
        .bind(env)
        .bind(agent);

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_one_as(query)
            .await
            .map(|row| row.0)
            .map_err(Self::classify_repo_error_general)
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
        let _permit = self.acquire_permit().await;
        let count_i64 = Self::to_i64(count, "count")?;
        let mut bounds = super::stable_scan_key_bounds(prefix, resume, "Postgres")?;
        let namespace = Self::meta_namespace(namespace);
        if !bounds.inclusive {
            bounds.lower.push('\0');
        }
        let Some(lower) = Self::scan_bound(&bounds.lower) else {
            return Ok((None, Vec::new()));
        };
        let upper = bounds.upper.as_deref().and_then(Self::scan_bound);
        if upper.is_some_and(|upper| lower >= upper) {
            return Ok((None, Vec::new()));
        }
        let mut query = QueryBuilder::<Postgres>::new(
            "SELECT DISTINCT env, agent FROM index_storage WHERE namespace = ",
        );
        query.push_bind(namespace);
        if let Some(upper) = upper.filter(|upper| upper.0 == lower.0) {
            query
                .push(" AND env = ")
                .push_bind(lower.0)
                .push(" AND agent >= ")
                .push_bind(lower.1)
                .push(" AND agent < ")
                .push_bind(upper.1);
        } else {
            query
                .push(" AND (env, agent) >= (")
                .push_bind(lower.0)
                .push(", ")
                .push_bind(lower.1)
                .push(")");
            if let Some(upper) = upper {
                query
                    .push(" AND (env, agent) < (")
                    .push_bind(upper.0)
                    .push(", ")
                    .push_bind(upper.1)
                    .push(")");
            }
        }
        query
            .push(" ORDER BY env, agent LIMIT ")
            .push_bind(count_i64);

        let keys = self
            .pool
            .with_ro(svc_name, api_name)
            .fetch_all_as::<(Uuid, Uuid), _>(query.build_query_as())
            .await
            .map(|keys| {
                keys.into_iter()
                    .map(|(env, agent)| format!("{env}/{agent}"))
                    .collect::<Vec<String>>()
            })
            .map_err(Self::classify_repo_error_general)?;

        Ok((super::last_key_resume(&keys, count), keys))
    }

    /// Delegates to [`Self::append_many`] so a single entry and a batch share the id validation,
    /// the permit and the epoch check. An entry that asserts an epoch is checked in the same
    /// transaction as its insert, like a batch; one that asserts nothing is a single autocommit
    /// `INSERT`. The permit is acquired there, not here.
    async fn append(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        id: u64,
        value: Vec<u8>,
        expected_epoch: Option<ShardEpoch>,
    ) -> Result<(), IndexedStorageError> {
        self.append_many(
            svc_name,
            api_name,
            entity_name,
            &namespace,
            key,
            vec![(id, Bytes::from(value))].into(),
            expected_epoch,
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
        expected_epoch: Option<ShardEpoch>,
    ) -> Result<(), IndexedStorageError> {
        if pairs.is_empty() {
            return Ok(());
        }
        let _permit = self.acquire_permit().await;
        let classify: fn(RepoError) -> IndexedStorageError = match namespace {
            IndexedStorageNamespace::OpLog { .. } | IndexedStorageNamespace::StagedOpLog { .. } => {
                Self::classify_repo_error_oplog_insert
            }
            IndexedStorageNamespace::CompressedOpLog { .. }
            | IndexedStorageNamespace::BlobOplogFence { .. }
            | IndexedStorageNamespace::ArchiveWriteClaim { .. } => {
                Self::classify_repo_error_general
            }
        };
        let mut namespace = Self::namespace((*namespace).clone());
        let (env, agent) = Self::key(&mut namespace, key)?;
        let key = key.to_string();
        for (id, value) in pairs.iter() {
            record_db_serialized_size(DB_TYPE, svc_name, entity_name, value.len());
            Self::to_i64(*id, "id")?;
        }

        // With no epoch asserted there is nothing to check atomically with the insert, so a lone
        // entry is one autocommit `INSERT` rather than a transaction held open around it.
        if let (None, [(id, value)]) = (expected_epoch, pairs.as_ref()) {
            return self
                .pool
                .with_rw(svc_name, api_name)
                .execute(
                    sqlx::query(
                        "INSERT INTO index_storage (namespace, env, agent, id, value) VALUES ($1, $2, $3, $4, $5);",
                    )
                    .bind(namespace)
                    .bind(env)
                    .bind(agent)
                    .bind(i64::try_from(*id).expect("validated oplog index"))
                    .bind(value.as_ref()),
                )
                .await
                .map(|_| ())
                .map_err(classify);
        }

        if let Some(expected) = expected_epoch
            && pairs.len() <= Self::APPEND_MANY_CHUNK_SIZE
        {
            // The implicit transaction holds the epoch row through the insert and commit.
            // Materialize the locked row before filtering so refusals retain the stored epoch.
            let mut query_builder = QueryBuilder::<Postgres>::new(
                "WITH locked_epoch AS MATERIALIZED (SELECT epoch FROM indexed_key_epoch WHERE namespace = ",
            );
            query_builder
                .push_bind(namespace.as_str())
                .push(" AND env = ")
                .push_bind(env)
                .push(" AND agent = ")
                .push_bind(agent)
                .push(" FOR UPDATE), inserted AS (INSERT INTO index_storage (namespace, env, agent, id, value) SELECT ")
                .push_bind(namespace.as_str())
                .push(", ")
                .push_bind(env)
                .push(", ")
                .push_bind(agent)
                .push(", data.id, data.value FROM locked_epoch CROSS JOIN (");
            query_builder.push_values(pairs.iter(), |mut builder, (id, value)| {
                builder
                    .push_bind(i64::try_from(*id).expect("validated oplog index"))
                    .push_bind(value.as_ref());
            });
            query_builder
                .push(") AS data(id, value) WHERE locked_epoch.epoch = ")
                .push_bind(i64::try_from(expected.0).ok())
                .push(" RETURNING id) SELECT (SELECT epoch FROM locked_epoch);");

            // fetch_one drains through ReadyForQuery, including the implicit commit, rather
            // than acknowledging success when the first result row arrives.
            let (stored,): (Option<i64>,) = self
                .pool
                .with_rw(svc_name, api_name)
                .fetch_one_as(query_builder.build_query_as())
                .await
                .map_err(classify)?;
            return FencedTxError::check_record(
                &key,
                expected,
                stored,
                Self::negative_epoch_message,
            )
            .map_err(|err| err.into_indexed_storage_error(classify));
        }

        self.append_many_in_tx(
            svc_name,
            api_name,
            namespace,
            env,
            agent,
            key,
            pairs,
            expected_epoch,
            None,
            classify,
        )
        .await
        .map(|_| ())
    }

    /// Postgres's half of [`IndexedStorage::set_key_epoch`], which states the rule this
    /// enforces.
    ///
    /// The `WHERE` on the conflict path is where it lives: `epoch <= EXCLUDED.epoch`, a higher
    /// generation or the one already recorded. With no record there is no conflict and any epoch is inserted. Postgres
    /// reports one row affected for an insert and for an accepted update, and zero when the `WHERE`
    /// excludes it - which is what the read-back below turns into a fence.
    async fn set_key_epoch(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        new_epoch: ShardEpoch,
    ) -> Result<(), IndexedStorageError> {
        let _permit = self.acquire_permit().await;
        let mut namespace = Self::namespace(namespace);
        let (env, agent) = Self::key(&mut namespace, key)?;
        let epoch = Self::to_i64(new_epoch.0, "epoch")?;

        let mut api = self.pool.with_rw(svc_name, api_name);
        let result = api
            .execute(
                sqlx::query(
                    r#"INSERT INTO indexed_key_epoch (namespace, env, agent, epoch) VALUES ($1, $2, $3, $4)
                       ON CONFLICT (namespace, env, agent) DO UPDATE SET epoch = EXCLUDED.epoch
                       WHERE indexed_key_epoch.epoch <= EXCLUDED.epoch;"#,
                )
                .bind(namespace.clone())
                .bind(env)
                .bind(agent)
                .bind(epoch),
            )
            .await
            .map_err(Self::classify_repo_error_general)?;

        if result.rows_affected() == 0 {
            // Rejected. Read the stored epoch back purely so the error can name it.
            let stored: Option<(i64,)> = api
                .fetch_optional_as(
                    sqlx::query_as(
                        "SELECT epoch FROM indexed_key_epoch WHERE namespace = $1 AND env = $2 AND agent = $3;",
                    )
                    .bind(namespace)
                    .bind(env)
                    .bind(agent),
                )
                .await
                .map_err(Self::classify_repo_error_general)?;
            let actual = stored
                .map(|(epoch,)| {
                    u64::try_from(epoch).map(ShardEpoch).map_err(|_| {
                        IndexedStorageError::Other(Self::negative_epoch_message(epoch, key))
                    })
                })
                .transpose()?;
            return Err(IndexedStorageError::Fenced {
                key: key.to_string(),
                expected: new_epoch,
                actual,
            });
        }

        Ok(())
    }

    async fn compare_and_swap_archive_claim(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        expected: Option<&[u8]>,
        replacement: Option<&[u8]>,
        expected_epoch: Option<ShardEpoch>,
    ) -> Result<bool, IndexedStorageError> {
        let fence_namespace = Self::namespace(namespace.archive_claim_fence(key)?);
        let _permit = self.acquire_permit().await;
        let mut namespace = Self::namespace(namespace);
        let (env, agent) = Self::key(&mut namespace, key)?;
        let key = key.to_owned();
        let expected = expected.map(<[u8]>::to_vec);
        let replacement = replacement.map(<[u8]>::to_vec);
        self.pool
            .with_tx_err::<bool, FencedTxError, _>("oplog_archive", "compare_and_swap_claim", |tx| {
                async move {
                    if let Some(epoch) = expected_epoch {
                        Self::check_epoch(tx, &fence_namespace, &key, env, agent, epoch).await?;
                    }
                    let query = match (expected, replacement) {
                        (None, Some(new)) => sqlx::query("INSERT INTO index_storage (namespace, env, agent, id, value) VALUES ($1, $2, $3, 0, $4) ON CONFLICT DO NOTHING")
                            .bind(namespace).bind(env).bind(agent).bind(new),
                        (Some(old), Some(new)) => sqlx::query("UPDATE index_storage SET value = $5 WHERE namespace = $1 AND env = $2 AND agent = $3 AND id = 0 AND value = $4")
                            .bind(namespace).bind(env).bind(agent).bind(old).bind(new),
                        (Some(old), None) => sqlx::query("DELETE FROM index_storage WHERE namespace = $1 AND env = $2 AND agent = $3 AND id = 0 AND value = $4")
                            .bind(namespace).bind(env).bind(agent).bind(old),
                        (None, None) => {
                            let (exists,): (bool,) = tx.fetch_one_as(sqlx::query_as("SELECT EXISTS(SELECT 1 FROM index_storage WHERE namespace = $1 AND env = $2 AND agent = $3 AND id = 0)")
                                .bind(namespace).bind(env).bind(agent)).await?;
                            return Ok(!exists);
                        }
                    };
                    Ok(tx.execute(query).await?.rows_affected() == 1)
                }.boxed()
            })
            .await
            .map_err(|error| error.into_indexed_storage_error(|error| {
                    if error.is_statement_completion_unknown() {
                        IndexedStorageError::Indeterminate(error.to_string())
                    } else {
                        Self::classify_repo_error_oplog_insert(error)
                    }
                }))
    }

    async fn delete_with_epoch(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        expected_epoch: Option<ShardEpoch>,
    ) -> Result<(), IndexedStorageError> {
        let _permit = self.acquire_permit().await;
        let claim_namespace = namespace.archive_claim_of_oplog().map(Self::namespace);
        let mut namespace = Self::namespace(namespace);
        let (env, agent) = Self::key(&mut namespace, key)?;
        let key = key.to_string();
        self.pool
            .with_tx_err::<(), FencedTxError, _>(svc_name, api_name, |tx| {
                async move {
                    // Holding the row, as an append does: a writer taking the key over waits for
                    // this transaction, and then finds nothing left to take over.
                    if let Some(expected) = expected_epoch {
                        let stored = Self::stored_epoch(tx, &namespace, env, agent).await?;
                        // Neither a record nor entries: the key is already gone, most often taken
                        // by an earlier attempt of this same deletion whose later steps failed, and
                        // a writer that lost the key has nothing here to destroy. Refusing would
                        // leave that deletion unable to finish.
                        if stored.is_none() {
                            let (has_entries,): (bool,) = tx
                                .fetch_one_as(
                                    sqlx::query_as(
                                        "SELECT EXISTS(SELECT 1 FROM index_storage WHERE namespace IN ($1, $2) AND env = $3 AND agent = $4);",
                                    )
                                    .bind(format!("{namespace}-present"))
                                    .bind(namespace.clone())
                                    .bind(env)
                                    .bind(agent),
                                )
                                .await?;
                            if !has_entries {
                                Self::delete_archive_claim(tx, claim_namespace.as_deref(), env, agent)
                                    .await?;
                                return Ok(());
                            }
                        }
                        FencedTxError::check_record(
                            &key,
                            expected,
                            stored,
                            Self::negative_epoch_message,
                        )?;
                    }
                    // The archive write claim goes with the oplog, locked after the epoch row
                    // as a guarded write locks them.
                    Self::delete_archive_claim(tx, claim_namespace.as_deref(), env, agent).await?;
                    tx.execute(
                        sqlx::query(
                            "DELETE FROM index_storage WHERE namespace IN ($1, $2) AND env = $3 AND agent = $4;",
                        )
                        .bind(format!("{namespace}-present"))
                        .bind(namespace.clone())
                        .bind(env)
                        .bind(agent),
                    )
                    .await?;
                    tx.execute(
                        sqlx::query(
                            "DELETE FROM indexed_key_epoch WHERE namespace = $1 AND env = $2 AND agent = $3;",
                        )
                        .bind(namespace)
                        .bind(env)
                        .bind(agent),
                    )
                    .await?;
                    Ok(())
                }
                .boxed()
            })
            .await
            .map_err(|err| err.into_indexed_storage_error(Self::classify_repo_error_general))
    }

    async fn delete_empty_with_epoch(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        expected_epoch: Option<ShardEpoch>,
    ) -> Result<bool, IndexedStorageError> {
        let _permit = self.acquire_permit().await;
        let mut namespace = Self::namespace(namespace);
        let (env, agent) = Self::key(&mut namespace, key)?;
        let key = key.to_string();
        self.pool
            .with_tx_err::<bool, FencedTxError, _>(svc_name, api_name, |tx| {
                async move {
                    // Holding the row, as an append does: a writer adding entries waits for this
                    // transaction, so the emptiness seen below is the emptiness deleted.
                    if let Some(expected) = expected_epoch {
                        Self::check_epoch(tx, &namespace, &key, env, agent, expected).await?;
                    }
                    let (has_entries,): (bool,) = tx
                        .fetch_one_as(
                            sqlx::query_as(
                                "SELECT EXISTS(SELECT 1 FROM index_storage WHERE namespace = $1 AND env = $2 AND agent = $3);",
                            )
                            .bind(namespace.clone())
                            .bind(env)
                            .bind(agent),
                        )
                        .await?;
                    if has_entries {
                        return Ok(false);
                    }
                    tx.execute(
                        sqlx::query("DELETE FROM index_storage WHERE namespace = $1 AND env = $2 AND agent = $3;")
                            .bind(format!("{namespace}-present"))
                            .bind(env)
                            .bind(agent),
                    )
                    .await?;
                    Ok(true)
                }
                .boxed()
            })
            .await
            .map_err(|err| err.into_indexed_storage_error(Self::classify_repo_error_general))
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
    ) -> Result<bool, IndexedStorageError> {
        if expected_last_id == 0 {
            return Err(IndexedStorageError::Other(
                "source index expected tip must be greater than zero".to_string(),
            ));
        }
        let expected = Self::to_i64(expected_last_id, "expected_last_id")?;
        let mut source_namespace = Self::namespace(source_namespace);
        let mut target_namespace = Self::namespace(target_namespace);
        let (source_env, source_agent) = Self::key(&mut source_namespace, source_key)?;
        let (target_env, target_agent) = Self::key(&mut target_namespace, target_key)?;
        let _permit = self.acquire_permit().await;
        let result = self.pool.with_tx(svc_name, api_name, |tx| async move {
            let target_exists: (bool,) = tx.fetch_one_as(
                sqlx::query_as("SELECT EXISTS(SELECT 1 FROM index_storage WHERE namespace IN ($1, $2) AND env = $3 AND agent = $4);")
                    .bind(&target_namespace).bind(format!("{target_namespace}-present")).bind(target_env).bind(target_agent)).await?;
            if target_exists.0 { return Ok(false); }
            let source: (i64, Option<i64>, Option<i64>) = tx.fetch_one_as(
                sqlx::query_as("SELECT COUNT(*), MIN(id), MAX(id) FROM index_storage WHERE namespace = $1 AND env = $2 AND agent = $3;")
                    .bind(&source_namespace).bind(source_env).bind(source_agent)).await?;
            if source != (expected, Some(1), Some(expected)) {
                return Err(RepoError::InternalError(anyhow::anyhow!("source index is missing, empty, gapped, or has an unexpected tip")));
            }
            tx.execute(sqlx::query(
                "INSERT INTO index_storage (namespace, env, agent, id, value) VALUES ($1, $2, $3, 0, ''::bytea);")
                .bind(format!("{target_namespace}-present")).bind(target_env).bind(target_agent)).await?;
            tx.execute(sqlx::query(
                "UPDATE index_storage SET namespace = $1, env = $2, agent = $3 WHERE namespace = $4 AND env = $5 AND agent = $6;")
                .bind(&target_namespace).bind(target_env).bind(target_agent).bind(&source_namespace).bind(source_env).bind(source_agent)).await?;
            tx.execute(sqlx::query("DELETE FROM index_storage WHERE namespace = $1 AND env = $2 AND agent = $3;")
                .bind(format!("{source_namespace}-present")).bind(source_env).bind(source_agent)).await?;
            Ok(true)
        }.boxed()).await;
        match result {
            Err(err) if err.is_unique_violation() => Ok(false),
            result => result.map_err(|err| Self::classify_repo_error(err, true)),
        }
    }

    async fn length(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<u64, IndexedStorageError> {
        let _permit = self.acquire_permit().await;
        let mut namespace = Self::namespace(namespace);
        let (env, agent) = Self::key(&mut namespace, key)?;
        let query = sqlx::query_as::<_, (i64,)>(
            "SELECT COUNT(*) FROM index_storage WHERE namespace = $1 AND env = $2 AND agent = $3;",
        )
        .bind(namespace)
        .bind(env)
        .bind(agent);

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_one_as(query)
            .await
            .map(|row| row.0 as u64)
            .map_err(Self::classify_repo_error_general)
    }

    async fn delete(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<(), IndexedStorageError> {
        let _permit = self.acquire_permit().await;
        let mut namespace = Self::namespace(namespace);
        let (env, agent) = Self::key(&mut namespace, key)?;
        let query = sqlx::query(
            "DELETE FROM index_storage WHERE namespace IN ($1, $2) AND env = $3 AND agent = $4;",
        )
        .bind(format!("{namespace}-present"))
        .bind(namespace)
        .bind(env)
        .bind(agent);

        self.pool
            .with_rw(svc_name, api_name)
            .execute(query)
            .await
            .map(|_| ())
            .map_err(Self::classify_repo_error_general)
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
        let _permit = self.acquire_permit().await;
        let start_id = Self::to_i64(start_id, "start_id")?;
        let end_id = Self::to_i64(end_id, "end_id")?;
        let mut namespace = Self::namespace(namespace);
        let (env, agent) = Self::key(&mut namespace, key)?;
        let query = sqlx::query_as::<_, DBIdValue>(
            "SELECT id, value FROM index_storage WHERE namespace = $1 AND env = $2 AND agent = $3 AND id BETWEEN $4 AND $5 ORDER BY id ASC;",
        )
        .bind(namespace)
        .bind(env)
        .bind(agent)
        .bind(start_id)
        .bind(end_id);

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_all_as::<DBIdValue, _>(query)
            .await
            .map(|vec| vec.into_iter().map(|row| row.into_pair()).collect())
            .map_err(Self::classify_repo_error_general)
    }

    async fn first(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        _entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        let _permit = self.acquire_permit().await;
        let mut namespace = Self::namespace(namespace);
        let (env, agent) = Self::key(&mut namespace, key)?;
        let query = sqlx::query_as::<_, DBIdValue>(
            "SELECT id, value FROM index_storage WHERE namespace = $1 AND env = $2 AND agent = $3 ORDER BY id ASC LIMIT 1;",
        )
        .bind(namespace)
        .bind(env)
        .bind(agent);

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_optional_as::<DBIdValue, _>(query)
            .await
            .map(|op| op.map(|row| row.into_pair()))
            .map_err(Self::classify_repo_error_general)
    }

    async fn last(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        _entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        let _permit = self.acquire_permit().await;
        let mut namespace = Self::namespace(namespace);
        let (env, agent) = Self::key(&mut namespace, key)?;
        let query = sqlx::query_as::<_, DBIdValue>(
            "SELECT id, value FROM index_storage WHERE namespace = $1 AND env = $2 AND agent = $3 ORDER BY id DESC LIMIT 1;",
        )
        .bind(namespace)
        .bind(env)
        .bind(agent);

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_optional_as::<DBIdValue, _>(query)
            .await
            .map(|op| op.map(|row| row.into_pair()))
            .map_err(Self::classify_repo_error_general)
    }

    async fn last_id(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        _entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<Option<u64>, IndexedStorageError> {
        let _permit = self.acquire_permit().await;
        let mut namespace = Self::namespace(namespace);
        let (env, agent) = Self::key(&mut namespace, key)?;
        let query = sqlx::query_as::<_, (i64,)>(
            "SELECT id FROM index_storage WHERE namespace = $1 AND env = $2 AND agent = $3 ORDER BY id DESC LIMIT 1;",
        )
        .bind(namespace)
        .bind(env)
        .bind(agent);

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_optional_as::<(i64,), _>(query)
            .await
            .map(|op| op.map(|row| row.0 as u64))
            .map_err(Self::classify_repo_error_general)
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
        let _permit = self.acquire_permit().await;
        let id = Self::to_i64(id, "id")?;
        let mut namespace = Self::namespace(namespace);
        let (env, agent) = Self::key(&mut namespace, key)?;
        let query = sqlx::query_as::<_, DBIdValue>(
            "SELECT id, value FROM index_storage WHERE namespace = $1 AND env = $2 AND agent = $3 AND id >= $4 ORDER BY id ASC LIMIT 1;",
        )
        .bind(namespace)
        .bind(env)
        .bind(agent)
        .bind(id);

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_optional_as::<DBIdValue, _>(query)
            .await
            .map(|op| op.map(|row| row.into_pair()))
            .map_err(Self::classify_repo_error_general)
    }

    async fn drop_prefix(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        last_dropped_id: u64,
        expected_epoch: Option<ShardEpoch>,
    ) -> Result<(), IndexedStorageError> {
        self.drop_prefix_if_claim(
            svc_name,
            api_name,
            namespace,
            key,
            last_dropped_id,
            expected_epoch,
            None,
        )
        .await
        .map(|_| ())
    }

    async fn append_if_archive_claim(
        &self,
        namespace: &IndexedStorageNamespace,
        key: &str,
        pairs: Arc<[(u64, Bytes)]>,
        expected_epoch: Option<ShardEpoch>,
        claim: &[u8],
    ) -> Result<bool, IndexedStorageError> {
        let claim_namespace = Self::namespace(namespace.archive_claim_of_layer(key)?);
        if pairs.is_empty() {
            return Ok(true);
        }
        let _permit = self.acquire_permit().await;
        let mut namespace = Self::namespace((*namespace).clone());
        let (env, agent) = Self::key(&mut namespace, key)?;
        for (id, value) in pairs.iter() {
            record_db_serialized_size(DB_TYPE, "oplog_archive", "entry", value.len());
            Self::to_i64(*id, "id")?;
        }
        self.append_many_in_tx(
            "oplog_archive",
            "append_if_archive_claim",
            namespace,
            env,
            agent,
            key.to_string(),
            pairs,
            expected_epoch,
            Some((claim_namespace, claim.to_vec())),
            Self::classify_repo_error_general,
        )
        .await
    }

    async fn drop_prefix_if_archive_claim(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        last_dropped_id: u64,
        expected_epoch: Option<ShardEpoch>,
        claim: &[u8],
    ) -> Result<bool, IndexedStorageError> {
        let claim_namespace = Self::namespace(namespace.archive_claim_of_layer(key)?);
        self.drop_prefix_if_claim(
            "oplog_archive",
            "drop_prefix_if_archive_claim",
            namespace,
            key,
            last_dropped_id,
            expected_epoch,
            Some((claim_namespace, claim.to_vec())),
        )
        .await
    }
}

#[derive(sqlx::FromRow, Debug)]
struct DBIdValue {
    id: i64,
    value: Vec<u8>,
}

impl DBIdValue {
    fn into_pair(self) -> (u64, Vec<u8>) {
        (self.id as u64, self.value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    fn primary_oplog_insert_classifies_pool_timeout_as_safe_to_retry() {
        let error = RepoError::from(sqlx::Error::PoolTimedOut);

        assert!(matches!(
            PostgresIndexedStorage::classify_repo_error(error, true),
            IndexedStorageError::Transient(_)
        ));
    }

    #[test]
    fn primary_oplog_insert_classifies_io_as_indeterminate() {
        let error = RepoError::from(sqlx::Error::Io(std::io::Error::other("connection lost")));

        assert!(matches!(
            PostgresIndexedStorage::classify_repo_error(error, true),
            IndexedStorageError::Indeterminate(_)
        ));
    }

    #[test]
    fn primary_oplog_insert_classifies_unique_violation_as_conflict() {
        let error = RepoError::UniqueViolation("duplicate index".to_string());

        assert!(matches!(
            PostgresIndexedStorage::classify_repo_error(error, true),
            IndexedStorageError::Conflict(_)
        ));
    }

    #[test]
    fn read_classifies_io_as_retriable() {
        let error = RepoError::from(sqlx::Error::Io(std::io::Error::other("connection lost")));

        assert!(matches!(
            PostgresIndexedStorage::classify_repo_error(error, false),
            IndexedStorageError::Transient(_)
        ));
    }
}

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

use crate::services::golem_config::KeyValueStoragePostgresConfig;
use crate::storage::keyvalue::{
    KeyValueStorage, KeyValueStorageError, KeyValueStorageNamespace, expiry_deadline_millis,
    run_expiry_sweep_loop,
};
use async_trait::async_trait;
use bytes::Bytes;
use futures::FutureExt;
use golem_service_base::db::postgres::PostgresPool;
use golem_service_base::db::{LabelledPoolApi, LabelledPoolTransaction, Pool, PoolApi};
use golem_service_base::migration::{IncludedMigrationsDir, Migrations};
use golem_service_support::metrics::db::record_db_serialized_size;
use include_dir::include_dir;
use sqlx::{Postgres, QueryBuilder};
use std::sync::Arc;
use std::time::Duration;

const DB_TYPE: &str = "postgres";

static DB_MIGRATIONS: include_dir::Dir = include_dir!("$CARGO_MANIFEST_DIR/db/migration/keyvalue");

/// Connection-acquire timeout for the key-value pool specifically.
///
/// Sized so the retry budget above it spends its attempts on the backend rather than on the pool
/// queue: short enough that a blackholed endpoint fails an attempt quickly, long enough not to
/// mistake ordinary contention for an outage.
const KEY_VALUE_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct PostgresKeyValueStorage {
    pool: PostgresPool,
}

impl PostgresKeyValueStorage {
    const SET_MANY_WRITE_CHUNK_SIZE: usize = 512;
    const MANY_KEYS_DELETE_CHUNK_SIZE: usize = 512;
    const MANY_KEYS_READ_CHUNK_SIZE: usize = 1024;

    pub async fn configured(config: &KeyValueStoragePostgresConfig) -> Result<Self, String> {
        let migrations = IncludedMigrationsDir::new(&DB_MIGRATIONS);
        golem_service_base::db::postgres::migrate(
            &config.postgres,
            migrations.postgres_migrations(),
        )
        .await
        .map_err(|err| format!("Postgres key-value storage migration failed: {err:?}"))?;

        // Shorter than sqlx's 30s default, unlike every other Postgres pool, because this is the
        // one with a retry policy above it: `RetryingKeyValueStorage` cannot make progress while an
        // attempt is still parked waiting for a connection, so a long wait here would spend the
        // whole retry budget on a handful of attempts. Pools nobody retries for keep the long wait,
        // where riding out a load spike beats failing sooner. An explicit setting wins over both.
        let mut postgres = config.postgres.clone();
        postgres.acquire_timeout = Some(
            postgres
                .acquire_timeout
                .unwrap_or(KEY_VALUE_ACQUIRE_TIMEOUT),
        );

        let pool = PostgresPool::configured(&postgres).await.map_err(|err| {
            format!("Postgres key-value storage pool initialization failed: {err:?}")
        })?;

        Ok(Self { pool })
    }

    pub async fn new(pool: PostgresPool) -> Result<Self, String> {
        Ok(Self { pool })
    }

    pub async fn run_metrics_loop(&self, svc_name: &'static str) -> anyhow::Result<()> {
        self.pool.run_metrics_loop(svc_name).await
    }

    /// Removes up to `limit` namespaces whose expiry is at or before `now_millis`, with their
    /// rows, and answers how many it removed. A namespace whose expiry a writer holds is left for
    /// the next sweep.
    pub async fn remove_expired_namespaces(
        &self,
        now_millis: i64,
        limit: i64,
    ) -> Result<u64, KeyValueStorageError> {
        let query = sqlx::query(
            "WITH expired AS (DELETE FROM kv_namespace_expiry WHERE namespace IN (SELECT namespace FROM kv_namespace_expiry WHERE expires_at <= $1 ORDER BY expires_at LIMIT $2 FOR UPDATE SKIP LOCKED) RETURNING namespace), removed AS (DELETE FROM kv_storage WHERE namespace IN (SELECT namespace FROM expired)) SELECT namespace FROM expired;",
        )
        .bind(now_millis)
        .bind(limit);
        self.pool
            .with_rw("key_value_storage", "remove_expired_namespaces")
            .execute(query)
            .await
            .map(|result| result.rows_affected())
            .map_err(KeyValueStorageError::from)
    }

    /// Removes expired namespaces periodically, as Redis expires its keys.
    pub async fn run_expiry_sweep_loop(&self) -> anyhow::Result<()> {
        run_expiry_sweep_loop(|now_millis, limit| self.remove_expired_namespaces(now_millis, limit))
            .await
    }

    fn value_hash(value: &[u8]) -> Vec<u8> {
        blake3::hash(value).as_bytes().to_vec()
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl KeyValueStorage for PostgresKeyValueStorage {
    async fn set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
    ) -> Result<(), KeyValueStorageError> {
        record_db_serialized_size(DB_TYPE, svc_name, entity_name, value.len());
        let query =
            sqlx::query("INSERT INTO kv_storage (namespace, key, value) VALUES ($1, $2, $3) ON CONFLICT (namespace, key) DO UPDATE SET value = EXCLUDED.value;")
                .bind(namespace.sql_name())
                .bind(key)
                .bind(value);

        self.pool
            .with_rw(svc_name, api_name)
            .execute(query)
            .await
            .map(|_| ())
            .map_err(KeyValueStorageError::from)
    }

    async fn set_with_expiry(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
        _expiry: Duration,
    ) -> Result<(), KeyValueStorageError> {
        self.set(svc_name, api_name, entity_name, namespace, key, value)
            .await
    }

    async fn set_many(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        pairs: &[(&str, &[u8])],
    ) -> Result<(), KeyValueStorageError> {
        if pairs.is_empty() {
            return Ok(());
        }

        let namespace = namespace.sql_name();
        let pairs: Vec<(String, Vec<u8>)> = pairs
            .iter()
            .map(|(key, value)| {
                record_db_serialized_size(DB_TYPE, svc_name, entity_name, value.len());
                ((*key).to_string(), (*value).to_vec())
            })
            .collect();

        self.pool
            .with_tx(svc_name, api_name, |tx| {
                async move {
                    for chunk in pairs.chunks(Self::SET_MANY_WRITE_CHUNK_SIZE) {
                        let mut query_builder = QueryBuilder::<Postgres>::new(
                            "INSERT INTO kv_storage (namespace, key, value) ",
                        );
                        query_builder.push_values(chunk.iter(), |mut builder, (key, value)| {
                            builder
                                .push_bind(namespace.clone())
                                .push_bind(key)
                                .push_bind(value);
                        });
                        query_builder.push(
                            " ON CONFLICT (namespace, key) DO UPDATE SET value = EXCLUDED.value;",
                        );

                        tx.execute(query_builder.build()).await?;
                    }
                    Ok(())
                }
                .boxed()
            })
            .await
            .map_err(KeyValueStorageError::from)
    }

    /// Atomically compares `key` with `expected` and writes every pair only on a match.
    async fn compare_and_set_many(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        expected: Option<&[u8]>,
        deletes: &[&str],
        pairs: &[(&str, &[u8])],
    ) -> Result<bool, KeyValueStorageError> {
        let namespace = namespace.sql_name();
        let pairs: Vec<(String, Vec<u8>)> = pairs
            .iter()
            .map(|(key, value)| {
                record_db_serialized_size(DB_TYPE, svc_name, entity_name, value.len());
                ((*key).to_string(), (*value).to_vec())
            })
            .collect();
        let expected = expected.map(ToOwned::to_owned);
        let deletes: Vec<String> = deletes.iter().map(|field| (*field).to_string()).collect();
        let key = key.to_string();

        self.pool
            .with_tx(svc_name, api_name, move |tx| {
                async move {
                    // Lock the comparison row against all writers, including ordinary set/delete.
                    // An absent comparison needs a temporary row: a read lock cannot lock absence.
                    let matched = match &expected {
                        Some(expected) => {
                            tx.execute(
                                sqlx::query(
                                    "UPDATE kv_storage SET value = value WHERE namespace = $1 AND key = $2 AND value = $3;",
                                )
                                .bind(&namespace)
                                .bind(&key)
                                .bind(expected),
                            )
                            .await?
                            .rows_affected()
                                == 1
                        }
                        None => {
                            tx.execute(
                                sqlx::query(
                                    "INSERT INTO kv_storage (namespace, key, value) VALUES ($1, $2, $3) ON CONFLICT (namespace, key) DO NOTHING;",
                                )
                                .bind(&namespace)
                                .bind(&key)
                                .bind(b"".as_slice()),
                            )
                            .await?
                            .rows_affected()
                                == 1
                        }
                    };
                    if !matched {
                        return Ok(false);
                    }
                    for field in &deletes {
                        tx.execute(
                            sqlx::query(
                                "DELETE FROM kv_storage WHERE namespace = $1 AND key = $2;",
                            )
                            .bind(&namespace)
                            .bind(field),
                        )
                        .await?;
                    }
                    for chunk in pairs.chunks(Self::SET_MANY_WRITE_CHUNK_SIZE) {
                        let mut builder = QueryBuilder::<Postgres>::new(
                            "INSERT INTO kv_storage (namespace, key, value) ",
                        );
                        builder.push_values(chunk, |mut row, (key, value)| {
                            row.push_bind(&namespace).push_bind(key).push_bind(value);
                        });
                        builder.push(
                            " ON CONFLICT (namespace, key) DO UPDATE SET value = EXCLUDED.value;",
                        );
                        tx.execute(builder.build()).await?;
                    }
                    if expected.is_none() && !pairs.iter().any(|(field, _)| field == &key) {
                        tx.execute(
                            sqlx::query(
                                "DELETE FROM kv_storage WHERE namespace = $1 AND key = $2;",
                            )
                            .bind(&namespace)
                            .bind(&key),
                        )
                        .await?;
                    }
                    Ok(true)
                }
                .boxed()
            })
            .await
            .map_err(KeyValueStorageError::from)
    }

    async fn compare_and_mutate_many(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        expected: Option<&[u8]>,
        sets: &[(&str, &[u8])],
        deletions: &[&str],
        expiry: Duration,
    ) -> Result<bool, KeyValueStorageError> {
        let expires_at = namespace
            .expires_as_a_whole()
            .then(|| expiry_deadline_millis(expiry));
        let namespace = namespace.sql_name();
        let sets: Vec<(String, Vec<u8>)> = sets
            .iter()
            .map(|(key, value)| {
                record_db_serialized_size(DB_TYPE, svc_name, entity_name, value.len());
                ((*key).to_string(), (*value).to_vec())
            })
            .collect();
        let deletions: Vec<String> = deletions.iter().map(|field| (*field).to_string()).collect();
        let expected = expected.map(ToOwned::to_owned);
        let key = key.to_string();

        self.pool
            .with_tx(svc_name, api_name, move |tx| {
                async move {
                    // The expiry row is locked first, as the sweep locks it before the rows. One
                    // upsert inserts and locks it, also when the sweep removed it after this
                    // transaction began, so a write that matches always finds the row to renew.
                    // Its deadline changes only when the compare matches, below: a refused write
                    // writes nothing, so it does not keep the namespace alive.
                    if let Some(expires_at) = expires_at {
                        tx.execute(
                            sqlx::query(
                                "INSERT INTO kv_namespace_expiry (namespace, expires_at) VALUES ($1, $2) ON CONFLICT (namespace) DO UPDATE SET expires_at = kv_namespace_expiry.expires_at;",
                            )
                            .bind(&namespace)
                            .bind(expires_at),
                        )
                        .await?;
                    }
                    let matched = match &expected {
                        Some(expected) => {
                            tx.execute(
                                sqlx::query(
                                    "UPDATE kv_storage SET value = value WHERE namespace = $1 AND key = $2 AND value = $3;",
                                )
                                .bind(&namespace)
                                .bind(&key)
                                .bind(expected),
                            )
                            .await?
                            .rows_affected()
                                == 1
                        }
                        None => {
                            tx.execute(
                                sqlx::query(
                                    "INSERT INTO kv_storage (namespace, key, value) VALUES ($1, $2, $3) ON CONFLICT (namespace, key) DO NOTHING;",
                                )
                                .bind(&namespace)
                                .bind(&key)
                                .bind(b"".as_slice()),
                            )
                            .await?
                            .rows_affected()
                                == 1
                        }
                    };
                    if matched {
                        for chunk in sets.chunks(Self::SET_MANY_WRITE_CHUNK_SIZE) {
                            let mut builder = QueryBuilder::<Postgres>::new(
                                "INSERT INTO kv_storage (namespace, key, value) ",
                            );
                            builder.push_values(chunk, |mut row, (field, value)| {
                                row.push_bind(&namespace).push_bind(field).push_bind(value);
                            });
                            builder.push(
                                " ON CONFLICT (namespace, key) DO UPDATE SET value = EXCLUDED.value;",
                            );
                            tx.execute(builder.build()).await?;
                        }
                        for chunk in deletions.chunks(Self::MANY_KEYS_DELETE_CHUNK_SIZE) {
                            tx.execute(
                                sqlx::query(
                                    "DELETE FROM kv_storage WHERE namespace = $1 AND key = ANY($2);",
                                )
                                .bind(&namespace)
                                .bind(chunk),
                            )
                            .await?;
                        }
                        if expected.is_none()
                            && !sets.iter().any(|(field, _)| field == &key)
                            && !deletions.iter().any(|field| field == &key)
                        {
                            tx.execute(
                                sqlx::query(
                                    "DELETE FROM kv_storage WHERE namespace = $1 AND key = $2;",
                                )
                                .bind(&namespace)
                                .bind(&key),
                            )
                            .await?;
                        }
                        if let Some(expires_at) = expires_at {
                            tx.execute(
                                sqlx::query(
                                    "UPDATE kv_namespace_expiry SET expires_at = $2 WHERE namespace = $1;",
                                )
                                .bind(&namespace)
                                .bind(expires_at),
                            )
                            .await?;
                        }
                    }
                    // A namespace left empty keeps no expiry row.
                    if expires_at.is_some() {
                        tx.execute(
                            sqlx::query(
                                "DELETE FROM kv_namespace_expiry WHERE namespace = $1 AND NOT EXISTS (SELECT 1 FROM kv_storage WHERE namespace = $1);",
                            )
                            .bind(&namespace),
                        )
                        .await?;
                    }
                    Ok(matched)
                }
                .boxed()
            })
            .await
            .map_err(KeyValueStorageError::from)
    }

    async fn finish_stream_index(
        &self,
        stage: &super::StreamIndexStage,
        publication: Option<super::StreamIndexPublication<'_>>,
    ) -> Result<(), KeyValueStorageError> {
        let source = stage.namespace().sql_name();
        let dest = stage.destination().sql_name();
        let mut tx = self
            .pool
            .with_rw("stream_session_index", "refold_publish")
            .begin()
            .await?;
        // Lock the expiry rows before the data, as in compare_and_mutate_many. A retry after
        // publication or a sweep finds no source expiry and must not touch the destination.
        let present = tx
            .execute(
                sqlx::query(
                    "UPDATE kv_namespace_expiry SET expires_at = expires_at WHERE namespace = $1;",
                )
                .bind(&source),
            )
            .await?
            .rows_affected()
            == 1;
        if present {
            let publish = if let Some(publication) = publication {
                tx.execute(
                    sqlx::query(
                        "INSERT INTO kv_namespace_expiry (namespace, expires_at)
                         SELECT $1, expires_at FROM kv_namespace_expiry WHERE namespace = $2
                         ON CONFLICT (namespace) DO UPDATE SET expires_at = kv_namespace_expiry.expires_at;",
                    )
                    .bind(&dest)
                    .bind(&source),
                )
                .await?;
                let current = tx
                    .fetch_optional_as::<DBValue, _>(
                        sqlx::query_as(
                            "SELECT value FROM kv_storage WHERE namespace = $1 AND key = $2;",
                        )
                        .bind(&dest)
                        .bind(publication.marker),
                    )
                    .await?;
                current.map(DBValue::into_bytes).as_deref() == publication.expected
                    && tx
                        .fetch_optional(
                            sqlx::query(
                                "SELECT 1 FROM kv_storage WHERE namespace = $1 AND key = $2 FOR UPDATE;",
                            )
                            .bind(&source)
                            .bind(publication.marker),
                        )
                        .await?
                        .is_some()
            } else {
                false
            };
            let discard = if publish { &dest } else { &source };
            tx.execute(sqlx::query("DELETE FROM kv_storage WHERE namespace = $1;").bind(discard))
                .await?;
            if publish {
                tx.execute(
                    sqlx::query("UPDATE kv_storage SET namespace = $1 WHERE namespace = $2;")
                        .bind(&dest)
                        .bind(&source),
                )
                .await?;
                tx.execute(
                    sqlx::query(
                        "UPDATE kv_namespace_expiry SET expires_at =
                         (SELECT expires_at FROM kv_namespace_expiry WHERE namespace = $2)
                         WHERE namespace = $1;",
                    )
                    .bind(&dest)
                    .bind(&source),
                )
                .await?;
            } else if publication.is_some() {
                tx.execute(
                    sqlx::query(
                        "DELETE FROM kv_namespace_expiry WHERE namespace = $1
                         AND NOT EXISTS (SELECT 1 FROM kv_storage WHERE namespace = $1);",
                    )
                    .bind(&dest),
                )
                .await?;
            }
            tx.execute(
                sqlx::query("DELETE FROM kv_namespace_expiry WHERE namespace = $1;").bind(&source),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn set_if_not_exists(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
    ) -> Result<bool, KeyValueStorageError> {
        record_db_serialized_size(DB_TYPE, svc_name, entity_name, value.len());
        let query = sqlx::query(
            "INSERT INTO kv_storage (namespace, key, value) VALUES ($1, $2, $3) ON CONFLICT (namespace, key) DO NOTHING;",
        )
        .bind(namespace.sql_name())
        .bind(key)
        .bind(value);

        self.pool
            .with_rw(svc_name, api_name)
            .execute(query)
            .await
            .map(|result| result.rows_affected() == 1)
            .map_err(KeyValueStorageError::from)
    }

    async fn get(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<Option<Bytes>, KeyValueStorageError> {
        let query = sqlx::query_as::<_, DBValue>(
            "SELECT value FROM kv_storage WHERE namespace = $1 AND key = $2;",
        )
        .bind(namespace.sql_name())
        .bind(key);

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_optional_as::<DBValue, _>(query)
            .await
            .map(|v| v.map(DBValue::into_bytes))
            .map_err(KeyValueStorageError::from)
    }

    async fn get_many(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        keys: Arc<[String]>,
    ) -> Result<Vec<Option<Bytes>>, KeyValueStorageError> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }

        let namespace = namespace.sql_name();

        self.pool
            .with_tx(svc_name, api_name, |tx| {
                async move {
                    let mut result = Vec::with_capacity(keys.len());

                    for chunk in keys.chunks(Self::MANY_KEYS_READ_CHUNK_SIZE) {
                        let query = sqlx::query_as::<_, DBOrderedValue>(
                            "SELECT kv.value
                             FROM unnest($2::text[]) WITH ORDINALITY AS requested(key, ord)
                             LEFT JOIN kv_storage kv ON kv.namespace = $1 AND kv.key = requested.key
                             ORDER BY requested.ord;",
                        )
                        .bind(namespace.clone())
                        .bind(chunk);

                        let rows = tx.fetch_all_as::<DBOrderedValue, _>(query).await?;
                        result.extend(rows.into_iter().map(DBOrderedValue::into_bytes));
                    }

                    Ok(result)
                }
                .boxed()
            })
            .await
            .map_err(KeyValueStorageError::from)
    }

    async fn get_all(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
    ) -> Result<Vec<(String, Bytes)>, KeyValueStorageError> {
        let query = sqlx::query_as::<_, (String, Vec<u8>)>(
            "SELECT key, value FROM kv_storage WHERE namespace = $1;",
        )
        .bind(namespace.sql_name());

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_all_as::<(String, Vec<u8>), _>(query)
            .await
            .map(|rows| {
                rows.into_iter()
                    .map(|(key, value)| (key, Bytes::from(value)))
                    .collect()
            })
            .map_err(KeyValueStorageError::from)
    }

    async fn del(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<(), KeyValueStorageError> {
        let query = sqlx::query("DELETE FROM kv_storage WHERE namespace = $1 AND key = $2;")
            .bind(namespace.sql_name())
            .bind(key);

        self.pool
            .with_rw(svc_name, api_name)
            .execute(query)
            .await
            .map(|_| ())
            .map_err(KeyValueStorageError::from)
    }

    async fn del_many(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: KeyValueStorageNamespace,
        keys: Arc<[String]>,
    ) -> Result<(), KeyValueStorageError> {
        if keys.is_empty() {
            return Ok(());
        }

        let expires_as_a_whole = namespace.expires_as_a_whole();
        let namespace = namespace.sql_name();
        self.pool
            .with_tx(svc_name, api_name, |tx| {
                async move {
                    // The expiry row is locked first, as every writer that refreshes it does.
                    if expires_as_a_whole {
                        tx.execute(
                            sqlx::query(
                                "SELECT 1 FROM kv_namespace_expiry WHERE namespace = $1 FOR UPDATE;",
                            )
                            .bind(namespace.clone()),
                        )
                        .await?;
                    }
                    for chunk in keys.chunks(Self::MANY_KEYS_DELETE_CHUNK_SIZE) {
                        let query = sqlx::query(
                            "DELETE FROM kv_storage WHERE namespace = $1 AND key = ANY($2);",
                        )
                        .bind(namespace.clone())
                        .bind(chunk);

                        tx.execute(query).await?;
                    }
                    // A namespace left empty keeps no expiry row.
                    if expires_as_a_whole {
                        tx.execute(
                            sqlx::query(
                                "DELETE FROM kv_namespace_expiry WHERE namespace = $1 AND NOT EXISTS (SELECT 1 FROM kv_storage WHERE namespace = $1);",
                            )
                            .bind(namespace.clone()),
                        )
                        .await?;
                    }
                    Ok(())
                }
                .boxed()
            })
            .await
            .map_err(KeyValueStorageError::from)
    }

    async fn exists(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<bool, KeyValueStorageError> {
        let query = sqlx::query_as::<_, (bool,)>(
            "SELECT EXISTS(SELECT 1 FROM kv_storage WHERE namespace = $1 AND key = $2);",
        )
        .bind(namespace.sql_name())
        .bind(key);

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_one_as::<(bool,), _>(query)
            .await
            .map(|row| row.0)
            .map_err(KeyValueStorageError::from)
    }

    async fn keys(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: KeyValueStorageNamespace,
    ) -> Result<Vec<String>, KeyValueStorageError> {
        let query = sqlx::query_as::<_, (String,)>(
            "SELECT key FROM kv_storage WHERE namespace = $1 ORDER BY key ASC;",
        )
        .bind(namespace.sql_name());

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_all_as::<(String,), _>(query)
            .await
            .map(|rows| rows.into_iter().map(|row| row.0).collect())
            .map_err(KeyValueStorageError::from)
    }

    async fn add_to_set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
    ) -> Result<(), KeyValueStorageError> {
        let query = sqlx::query(
            "INSERT INTO set_storage (namespace, key, value) VALUES ($1, $2, $3) ON CONFLICT (namespace, key, value) DO NOTHING;",
        )
        .bind(namespace.sql_name())
        .bind(key)
        .bind(value);

        self.pool
            .with_rw(svc_name, api_name)
            .execute(query)
            .await
            .map(|_| ())
            .map_err(KeyValueStorageError::from)
    }

    async fn remove_from_set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
    ) -> Result<(), KeyValueStorageError> {
        let query = sqlx::query(
            "DELETE FROM set_storage WHERE namespace = $1 AND key = $2 AND value = $3;",
        )
        .bind(namespace.sql_name())
        .bind(key)
        .bind(value);

        self.pool
            .with_rw(svc_name, api_name)
            .execute(query)
            .await
            .map(|_| ())
            .map_err(KeyValueStorageError::from)
    }

    async fn members_of_set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<Vec<Bytes>, KeyValueStorageError> {
        let query = sqlx::query_as::<_, DBValue>(
            "SELECT value FROM set_storage WHERE namespace = $1 AND key = $2;",
        )
        .bind(namespace.sql_name())
        .bind(key);

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_all_as::<DBValue, _>(query)
            .await
            .map(|rows| rows.into_iter().map(DBValue::into_bytes).collect())
            .map_err(KeyValueStorageError::from)
    }

    async fn add_to_sorted_set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        score: f64,
        value: &[u8],
    ) -> Result<(), KeyValueStorageError> {
        let value_hash = Self::value_hash(value);
        let query = sqlx::query(
            "INSERT INTO sorted_set_storage (namespace, key, value_hash, value, score) VALUES ($1, $2, $3, $4, $5) ON CONFLICT (namespace, key, value_hash) DO UPDATE SET value = EXCLUDED.value, score = EXCLUDED.score;",
        )
        .bind(namespace.sql_name())
        .bind(key)
        .bind(value_hash)
        .bind(value)
        .bind(score);

        self.pool
            .with_rw(svc_name, api_name)
            .execute(query)
            .await
            .map(|_| ())
            .map_err(KeyValueStorageError::from)
    }

    async fn remove_from_sorted_set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
    ) -> Result<(), KeyValueStorageError> {
        let value_hash = Self::value_hash(value);
        let query = sqlx::query(
            "DELETE FROM sorted_set_storage WHERE namespace = $1 AND key = $2 AND value_hash = $3 AND value = $4;",
        )
        .bind(namespace.sql_name())
        .bind(key)
        .bind(value_hash)
        .bind(value);

        self.pool
            .with_rw(svc_name, api_name)
            .execute(query)
            .await
            .map(|_| ())
            .map_err(KeyValueStorageError::from)
    }

    async fn get_sorted_set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<Vec<(f64, Bytes)>, KeyValueStorageError> {
        let query = sqlx::query_as::<_, DBScoreValue>(
            "SELECT score, value FROM sorted_set_storage WHERE namespace = $1 AND key = $2 ORDER BY score ASC;",
        )
        .bind(namespace.sql_name())
        .bind(key);

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_all_as::<DBScoreValue, _>(query)
            .await
            .map(|rows| rows.into_iter().map(DBScoreValue::into_pair).collect())
            .map_err(KeyValueStorageError::from)
    }

    async fn query_sorted_set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        min: f64,
        max: f64,
    ) -> Result<Vec<(f64, Bytes)>, KeyValueStorageError> {
        let query = sqlx::query_as::<_, DBScoreValue>(
            "SELECT score, value FROM sorted_set_storage WHERE namespace = $1 AND key = $2 AND score BETWEEN $3 AND $4 ORDER BY score ASC;",
        )
        .bind(namespace.sql_name())
        .bind(key)
        .bind(min)
        .bind(max);

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_all_as::<DBScoreValue, _>(query)
            .await
            .map(|rows| rows.into_iter().map(DBScoreValue::into_pair).collect())
            .map_err(KeyValueStorageError::from)
    }
}

#[derive(sqlx::FromRow, Debug)]
struct DBValue {
    value: Vec<u8>,
}

impl DBValue {
    fn into_bytes(self) -> Bytes {
        Bytes::from(self.value)
    }
}

#[derive(sqlx::FromRow, Debug)]
struct DBOrderedValue {
    value: Option<Vec<u8>>,
}

impl DBOrderedValue {
    fn into_bytes(self) -> Option<Bytes> {
        self.value.map(Bytes::from)
    }
}

#[derive(sqlx::FromRow, Debug)]
struct DBScoreValue {
    score: f64,
    value: Vec<u8>,
}

impl DBScoreValue {
    fn into_pair(self) -> (f64, Bytes) {
        (self.score, Bytes::from(self.value))
    }
}

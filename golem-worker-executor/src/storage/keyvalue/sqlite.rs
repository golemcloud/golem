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

use crate::storage::keyvalue::{
    KeyValueStorage, KeyValueStorageError, KeyValueStorageNamespace, expiry_deadline_millis,
    run_expiry_sweep_loop,
};
use async_trait::async_trait;
use bytes::Bytes;
use golem_service_base::db::sqlite::SqlitePool;
use golem_service_base::db::{DBValue, LabelledPoolApi, LabelledPoolTransaction, PoolApi};
use golem_service_base::migration::{IncludedMigrationsDir, Migrations};
use golem_service_support::config::DbSqliteConfig;
use golem_service_support::metrics::db::record_db_serialized_size;
use include_dir::include_dir;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

const DB_TYPE: &str = "sqlite";

static DB_MIGRATIONS: include_dir::Dir = include_dir!("$CARGO_MANIFEST_DIR/db/migration/keyvalue");

#[derive(Debug, Clone)]
pub struct SqliteKeyValueStorage {
    pool: SqlitePool,
}

impl SqliteKeyValueStorage {
    /// Fails with a [`KeyValueStorageError`] rather than a string so that a lazily-created database
    /// (see [`MultiSqliteKeyValueStorage`](super::multi_sqlite::MultiSqliteKeyValueStorage)) is
    /// initialized under the same retry policy as the operations it serves; a string reaches the
    /// decorator as `Other` and is never retried.
    pub async fn configured(config: &DbSqliteConfig) -> Result<Self, KeyValueStorageError> {
        Self::migrate(config).await?;

        let pool = SqlitePool::configured(config).await.map_err(|err| {
            KeyValueStorageError::initialization_failed(
                "Sqlite key-value storage pool initialization failed",
                err,
            )
        })?;

        Ok(Self { pool })
    }

    /// Apply the key-value storage migrations on the given sqlite config without
    /// creating a pool.
    pub async fn migrate(config: &DbSqliteConfig) -> Result<(), KeyValueStorageError> {
        let migrations = IncludedMigrationsDir::new(&DB_MIGRATIONS);
        golem_service_base::db::sqlite::migrate(config, migrations.sqlite_migrations())
            .await
            .map_err(|err| {
                KeyValueStorageError::initialization_failed(
                    "Sqlite key-value storage migration failed",
                    err,
                )
            })
    }

    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> SqlitePool {
        self.pool.clone()
    }

    /// Removes up to `limit` namespaces whose expiry is at or before `now_millis`, with their
    /// rows, and answers how many it removed.
    pub async fn remove_expired_namespaces(
        &self,
        now_millis: i64,
        limit: i64,
    ) -> Result<u64, KeyValueStorageError> {
        let api = self
            .pool
            .with_rw("key_value_storage", "remove_expired_namespaces");
        let mut tx = api.begin().await.map_err(KeyValueStorageError::from)?;
        tx.execute(
            sqlx::query(
                "DELETE FROM kv_storage WHERE namespace IN (SELECT namespace FROM kv_namespace_expiry WHERE expires_at <= ? ORDER BY expires_at, namespace LIMIT ?);",
            )
            .bind(now_millis)
            .bind(limit),
        )
        .await
        .map_err(KeyValueStorageError::from)?;
        let removed = tx
            .execute(
                sqlx::query(
                    "DELETE FROM kv_namespace_expiry WHERE namespace IN (SELECT namespace FROM kv_namespace_expiry WHERE expires_at <= ? ORDER BY expires_at, namespace LIMIT ?);",
                )
                .bind(now_millis)
                .bind(limit),
            )
            .await
            .map_err(KeyValueStorageError::from)?
            .rows_affected();
        tx.commit().await.map_err(KeyValueStorageError::from)?;
        Ok(removed)
    }

    /// Removes expired namespaces periodically, as Redis expires its keys.
    pub async fn run_expiry_sweep_loop(&self) -> anyhow::Result<()> {
        run_expiry_sweep_loop(|now_millis, limit| self.remove_expired_namespaces(now_millis, limit))
            .await
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl KeyValueStorage for SqliteKeyValueStorage {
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
        let query = sqlx::query(
            "INSERT OR REPLACE INTO kv_storage (key, value, namespace) VALUES (?, ?, ?);",
        )
        .bind(key)
        .bind(value)
        .bind(namespace.sql_name());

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
        let api = self.pool.with_rw(svc_name, api_name);
        let mut tx = api.begin().await.map_err(KeyValueStorageError::from)?;

        for (field_key, field_value) in pairs {
            record_db_serialized_size(DB_TYPE, svc_name, entity_name, field_value.len());
            tx.execute(
                sqlx::query(
                    "INSERT OR REPLACE INTO kv_storage (key, value, namespace) VALUES (?, ?, ?);",
                )
                .bind(field_key)
                .bind(field_value)
                .bind(namespace.sql_name()),
            )
            .await
            .map_err(KeyValueStorageError::from)?;
        }
        tx.commit().await.map_err(KeyValueStorageError::from)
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
        for (_, value) in pairs {
            record_db_serialized_size(DB_TYPE, svc_name, entity_name, value.len());
        }
        let namespace = namespace.sql_name();
        let api = self.pool.with_rw(svc_name, api_name);
        let mut tx = api.begin().await.map_err(KeyValueStorageError::from)?;
        // SQLite transactions are deferred. A write statement before the read prevents two
        // connections from both validating the same value before either obtains the writer lock.
        tx.execute(
            sqlx::query("UPDATE kv_storage SET value = value WHERE namespace = ? AND key = ?;")
                .bind(&namespace)
                .bind(key),
        )
        .await
        .map_err(KeyValueStorageError::from)?;
        let current = tx
            .fetch_optional_as::<DBValue, _>(
                sqlx::query_as("SELECT value FROM kv_storage WHERE key = ? AND namespace = ?;")
                    .bind(key)
                    .bind(&namespace),
            )
            .await
            .map_err(KeyValueStorageError::from)?;
        if current.map(DBValue::into_bytes).as_deref() != expected {
            tx.rollback().await.map_err(KeyValueStorageError::from)?;
            return Ok(false);
        }
        for field_key in deletes {
            tx.execute(
                sqlx::query("DELETE FROM kv_storage WHERE key = ? AND namespace = ?;")
                    .bind(field_key)
                    .bind(&namespace),
            )
            .await
            .map_err(KeyValueStorageError::from)?;
        }
        for (field_key, field_value) in pairs {
            tx.execute(
                sqlx::query(
                    "INSERT OR REPLACE INTO kv_storage (key, value, namespace) VALUES (?, ?, ?);",
                )
                .bind(field_key)
                .bind(field_value)
                .bind(&namespace),
            )
            .await
            .map_err(KeyValueStorageError::from)?;
        }
        tx.commit().await.map_err(KeyValueStorageError::from)?;
        Ok(true)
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
        for (_, value) in sets {
            record_db_serialized_size(DB_TYPE, svc_name, entity_name, value.len());
        }
        let expires_at = namespace
            .expires_as_a_whole()
            .then(|| expiry_deadline_millis(expiry));
        let namespace = namespace.sql_name();
        let api = self.pool.with_rw(svc_name, api_name);
        let mut tx = api.begin().await.map_err(KeyValueStorageError::from)?;
        tx.execute(
            sqlx::query("UPDATE kv_storage SET value = value WHERE namespace = ? AND key = ?;")
                .bind(&namespace)
                .bind(key),
        )
        .await
        .map_err(KeyValueStorageError::from)?;
        let current = tx
            .fetch_optional_as::<DBValue, _>(
                sqlx::query_as("SELECT value FROM kv_storage WHERE key = ? AND namespace = ?;")
                    .bind(key)
                    .bind(&namespace),
            )
            .await
            .map_err(KeyValueStorageError::from)?;
        if current.map(DBValue::into_bytes).as_deref() != expected {
            tx.rollback().await.map_err(KeyValueStorageError::from)?;
            return Ok(false);
        }
        for (field, value) in sets {
            tx.execute(
                sqlx::query(
                    "INSERT OR REPLACE INTO kv_storage (key, value, namespace) VALUES (?, ?, ?);",
                )
                .bind(field)
                .bind(value)
                .bind(&namespace),
            )
            .await
            .map_err(KeyValueStorageError::from)?;
        }
        for field in deletions {
            tx.execute(
                sqlx::query("DELETE FROM kv_storage WHERE key = ? AND namespace = ?;")
                    .bind(field)
                    .bind(&namespace),
            )
            .await
            .map_err(KeyValueStorageError::from)?;
        }
        if let Some(expires_at) = expires_at {
            tx.execute(
                sqlx::query(
                    "INSERT INTO kv_namespace_expiry (namespace, expires_at) VALUES (?, ?) ON CONFLICT (namespace) DO UPDATE SET expires_at = excluded.expires_at;",
                )
                .bind(&namespace)
                .bind(expires_at),
            )
            .await
            .map_err(KeyValueStorageError::from)?;
            // A namespace left empty keeps no expiry row.
            tx.execute(
                sqlx::query(
                    "DELETE FROM kv_namespace_expiry WHERE namespace = ?1 AND NOT EXISTS (SELECT 1 FROM kv_storage WHERE namespace = ?1);",
                )
                .bind(&namespace),
            )
            .await
            .map_err(KeyValueStorageError::from)?;
        }
        tx.commit().await.map_err(KeyValueStorageError::from)?;
        Ok(true)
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
        // Acquire the writer before reading either marker. Expiry removes a stage as a whole.
        let present = tx
            .execute(
                sqlx::query(
                    "UPDATE kv_namespace_expiry SET expires_at = expires_at WHERE namespace = ?;",
                )
                .bind(&source),
            )
            .await?
            .rows_affected()
            == 1;
        if present {
            let publish = if let Some(publication) = publication {
                let current = tx
                    .fetch_optional_as::<DBValue, _>(
                        sqlx::query_as(
                            "SELECT value FROM kv_storage WHERE namespace = ? AND key = ?;",
                        )
                        .bind(&dest)
                        .bind(publication.marker),
                    )
                    .await?;
                current.map(DBValue::into_bytes).as_deref() == publication.expected
                    && tx
                        .fetch_optional(
                            sqlx::query(
                                "SELECT 1 FROM kv_storage WHERE namespace = ? AND key = ?;",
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
            tx.execute(sqlx::query("DELETE FROM kv_storage WHERE namespace = ?;").bind(discard))
                .await?;
            tx.execute(
                sqlx::query("DELETE FROM kv_namespace_expiry WHERE namespace = ?;").bind(discard),
            )
            .await?;
            if publish {
                tx.execute(
                    sqlx::query("UPDATE kv_storage SET namespace = ? WHERE namespace = ?;")
                        .bind(&dest)
                        .bind(&source),
                )
                .await?;
                tx.execute(
                    sqlx::query(
                        "UPDATE kv_namespace_expiry SET namespace = ? WHERE namespace = ?;",
                    )
                    .bind(&dest)
                    .bind(&source),
                )
                .await?;
            }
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
            "INSERT OR IGNORE INTO kv_storage (key, value, namespace) VALUES (?, ?, ?);",
        )
        .bind(key)
        .bind(value)
        .bind(namespace.sql_name());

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
        let query = sqlx::query_as("SELECT value FROM kv_storage WHERE key = ? AND namespace = ?;")
            .bind(key)
            .bind(namespace.sql_name());

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_optional_as::<DBValue, _>(query)
            .await
            .map(|r| r.map(|op| op.into_bytes()))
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
        let placeholders = keys.iter().map(|_| "?").collect::<Vec<_>>().join(",");

        let statement = format!(
            "SELECT key, value FROM kv_storage WHERE key IN ({placeholders}) AND namespace = ?;"
        );
        let mut query = sqlx::query_as(&statement);

        for key in keys.iter() {
            query = query.bind(key);
        }
        query = query.bind(namespace.sql_name());

        let results: Vec<DBKeyValue> = self
            .pool
            .with_ro(svc_name, api_name)
            .fetch_all_as(query)
            .await
            .map_err(KeyValueStorageError::from)?;

        let result_map = results
            .into_iter()
            .map(|kv| kv.into_pair())
            .collect::<HashMap<String, Bytes>>();

        let values = keys
            .iter()
            .map(|key| result_map.get(key).cloned())
            .collect::<Vec<Option<Bytes>>>();

        Ok(values)
    }

    async fn get_all(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
    ) -> Result<Vec<(String, Bytes)>, KeyValueStorageError> {
        let query = sqlx::query_as("SELECT key, value FROM kv_storage WHERE namespace = ?;")
            .bind(namespace.sql_name());

        let results: Vec<DBKeyValue> = self
            .pool
            .with_ro(svc_name, api_name)
            .fetch_all_as(query)
            .await
            .map_err(KeyValueStorageError::from)?;

        Ok(results.into_iter().map(|kv| kv.into_pair()).collect())
    }

    async fn del(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<(), KeyValueStorageError> {
        let query = sqlx::query("DELETE FROM kv_storage WHERE key = ? AND namespace = ?;")
            .bind(key)
            .bind(namespace.sql_name());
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
        let api = self.pool.with_rw(svc_name, api_name);
        let mut tx = api.begin().await.map_err(KeyValueStorageError::from)?;
        let expires_as_a_whole = namespace.expires_as_a_whole();
        let namespace = namespace.sql_name();
        for key in keys.iter() {
            tx.execute(
                sqlx::query("DELETE FROM kv_storage WHERE key = ? AND namespace = ?;")
                    .bind(key)
                    .bind(&namespace),
            )
            .await
            .map_err(KeyValueStorageError::from)?;
        }
        // A namespace left empty keeps no expiry row.
        if expires_as_a_whole {
            tx.execute(
                sqlx::query(
                    "DELETE FROM kv_namespace_expiry WHERE namespace = ?1 AND NOT EXISTS (SELECT 1 FROM kv_storage WHERE namespace = ?1);",
                )
                .bind(&namespace),
            )
            .await
            .map_err(KeyValueStorageError::from)?;
        }
        tx.commit().await.map_err(KeyValueStorageError::from)
    }

    async fn exists(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<bool, KeyValueStorageError> {
        let query = sqlx::query("SELECT 1 FROM kv_storage WHERE key = ? AND namespace = ?")
            .bind(key)
            .bind(namespace.sql_name());

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_optional(query)
            .await
            .map(|row| row.is_some())
            .map_err(KeyValueStorageError::from)
    }

    async fn keys(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: KeyValueStorageNamespace,
    ) -> Result<Vec<String>, KeyValueStorageError> {
        let query = sqlx::query_as("SELECT key FROM kv_storage WHERE namespace = ?;")
            .bind(namespace.sql_name());

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_all_as::<(String,), _>(query)
            .await
            .map(|vec| vec.into_iter().map(|k| k.0).collect::<Vec<String>>())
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
            "INSERT OR REPLACE INTO set_storage (namespace, key, value) VALUES (?, ?, ?);",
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
        let query =
            sqlx::query("DELETE FROM set_storage WHERE key = ? AND value = ? AND namespace = ?;")
                .bind(key)
                .bind(value)
                .bind(namespace.sql_name());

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
        let query =
            sqlx::query_as("SELECT value FROM set_storage WHERE key = ? AND namespace = ?;")
                .bind(key)
                .bind(namespace.sql_name());

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_all_as::<DBValue, _>(query)
            .await
            .map(|vec| {
                vec.into_iter()
                    .map(|k| k.into_bytes())
                    .collect::<Vec<Bytes>>()
            })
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
        let query = sqlx::query(
                    r#"
                    INSERT INTO sorted_set_storage (key, value, namespace, score) VALUES (?, ?, ?, ?)
                    ON CONFLICT(key, value, namespace) DO UPDATE SET score = excluded.score;
                    "#,
                )
                .bind(key)
                .bind(value)
                .bind(namespace.sql_name())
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
        let query = sqlx::query(
            "DELETE FROM sorted_set_storage WHERE key = ? AND value = ? AND namespace = ?;",
        )
        .bind(key)
        .bind(value)
        .bind(namespace.sql_name());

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
        let query =
                    sqlx::query_as("SELECT score, value FROM sorted_set_storage WHERE key = ? AND namespace = ? ORDER BY score ASC;")
                        .bind(key)
                        .bind(namespace.sql_name());

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_all_as::<DBScoreValue, _>(query)
            .await
            .map(|vec| {
                vec.into_iter()
                    .map(|k| k.into_pair())
                    .collect::<Vec<(f64, Bytes)>>()
            })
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
        let query =
            sqlx::query_as("SELECT value, score FROM sorted_set_storage WHERE key = ? AND namespace = ? AND score BETWEEN ? AND ? ORDER BY score ASC;")
                .bind(key)
                .bind(namespace.sql_name())
                .bind(min)
                .bind(max);

        self.pool
            .with_ro(svc_name, api_name)
            .fetch_all_as::<DBScoreValue, _>(query)
            .await
            .map(|vec| {
                vec.into_iter()
                    .map(|k| k.into_pair())
                    .collect::<Vec<(f64, Bytes)>>()
            })
            .map_err(KeyValueStorageError::from)
    }
}

#[derive(sqlx::FromRow, Debug)]
struct DBKeyValue {
    pub key: String,
    value: Vec<u8>,
}

impl DBKeyValue {
    fn into_pair(self) -> (String, Bytes) {
        (self.key, Bytes::from(self.value))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use test_r::test;
    use tokio::sync::Barrier;

    test_r::enable!();

    #[test]
    async fn concurrent_set_if_not_exists_has_one_winner() {
        let tempdir = tempfile::tempdir().unwrap();
        let config = DbSqliteConfig {
            database: tempdir.path().join("kv.db").to_string_lossy().into_owned(),
            max_connections: 10,
            foreign_keys: false,
        };
        let storage = Arc::new(SqliteKeyValueStorage::configured(&config).await.unwrap());
        let writers = 16;
        let barrier = Arc::new(Barrier::new(writers));
        let tasks = (0..writers).map(|writer| {
            let storage = storage.clone();
            let barrier = barrier.clone();
            tokio::spawn(async move {
                barrier.wait().await;
                storage
                    .set_if_not_exists(
                        "test",
                        "set-if-not-exists",
                        "key-value",
                        KeyValueStorageNamespace::RunningWorkers,
                        "shared-key",
                        &[writer as u8],
                    )
                    .await
                    .unwrap()
            })
        });
        let results = futures::future::join_all(tasks).await;

        assert_eq!(
            results
                .into_iter()
                .map(Result::unwrap)
                .filter(|inserted| *inserted)
                .count(),
            1
        );
    }
}

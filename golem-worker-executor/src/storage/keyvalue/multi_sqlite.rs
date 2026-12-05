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

use crate::storage::keyvalue::sqlite::SqliteKeyValueStorage;
use crate::storage::keyvalue::{
    KeyValueStorage, KeyValueStorageError, KeyValueStorageNamespace, run_expiry_sweep_loop,
};
use async_trait::async_trait;
use bytes::Bytes;
use golem_common::cache::{BackgroundEvictionMode, Cache, FullCacheEvictionMode, SimpleCache};
use golem_common::config::DbSqliteConfig;
use std::fmt::{Debug, Formatter};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// KeyValueStorage implementation that uses multiple separate SQLite databases depending
/// on the namespace.
pub struct MultiSqliteKeyValueStorage {
    // The cache's error type is the storage error itself, so a transient failure to open or
    // migrate a database is classified like any other - and retried by the decorator above -
    // instead of collapsing into `KeyValueStorageError::Other`.
    cache: Cache<String, (), SqliteKeyValueStorage, KeyValueStorageError>,
    root_dir: PathBuf,
    max_connections: u32,
    foreign_keys: bool,
}

impl MultiSqliteKeyValueStorage {
    pub fn new(root_dir: &Path, max_connections: u32, foreign_keys: bool) -> Self {
        if !root_dir.exists() {
            std::fs::create_dir_all(root_dir)
                .expect("Failed to create root directory for sqlite storage");
        }
        Self {
            cache: Cache::new(
                Some(1024),
                FullCacheEvictionMode::LeastRecentlyUsed(1),
                BackgroundEvictionMode::OlderThan {
                    ttl: Duration::from_secs(21600),
                    period: Duration::from_secs(60),
                },
                "multi-sqlite-kvs",
            ),
            root_dir: root_dir.to_path_buf(),
            max_connections,
            foreign_keys,
        }
    }

    async fn init_storage(
        max_connections: u32,
        foreign_keys: bool,
        database: String,
    ) -> Result<SqliteKeyValueStorage, KeyValueStorageError> {
        let config = DbSqliteConfig {
            database,
            max_connections,
            foreign_keys,
        };
        SqliteKeyValueStorage::configured(&config).await
    }

    async fn storage_by_namespace(
        &self,
        namespace: &KeyValueStorageNamespace,
    ) -> Result<SqliteKeyValueStorage, KeyValueStorageError> {
        let db = Self::namespace_to_db(namespace);
        let max_connections = self.max_connections;
        let foreign_keys = self.foreign_keys;
        let db_path = self.root_dir.join(db.clone()).to_string_lossy().to_string();
        self.cache
            .get_or_insert_simple(&db, async move || {
                Self::init_storage(max_connections, foreign_keys, db_path).await
            })
            .await
    }

    /// Removes, in every agent database under the root, up to `limit` namespaces whose expiry is
    /// at or before `now_millis`, with their rows, and answers how many it removed. A database
    /// that fails is logged and skipped, so that the others are still swept.
    pub async fn remove_expired_namespaces(
        &self,
        now_millis: i64,
        limit: i64,
    ) -> Result<u64, KeyValueStorageError> {
        let root_dir = self.root_dir.clone();
        let databases = tokio::task::spawn_blocking(move || {
            std::fs::read_dir(root_dir).map(|entries| {
                entries
                    .filter_map(|entry| entry.ok())
                    .filter_map(|entry| entry.file_name().into_string().ok())
                    .filter(|name| name.starts_with("kv-worker-") && name.ends_with(".db"))
                    .collect::<Vec<_>>()
            })
        })
        .await
        .map_err(|error| KeyValueStorageError::Other(error.to_string()))?
        .map_err(|error| KeyValueStorageError::Other(error.to_string()))?;
        let mut removed = 0;
        for db in databases {
            let max_connections = self.max_connections;
            let foreign_keys = self.foreign_keys;
            let db_path = self.root_dir.join(&db).to_string_lossy().to_string();
            let result = match self
                .cache
                .get_or_insert_simple(&db, async move || {
                    Self::init_storage(max_connections, foreign_keys, db_path).await
                })
                .await
            {
                Ok(storage) => storage.remove_expired_namespaces(now_millis, limit).await,
                Err(error) => Err(error),
            };
            match result {
                Ok(count) => removed += count,
                Err(error) => {
                    tracing::warn!(database = %db, %error, "Failed to remove expired key-value namespaces")
                }
            }
        }
        Ok(removed)
    }

    /// Removes expired namespaces periodically, as Redis expires its keys.
    pub async fn run_expiry_sweep_loop(&self) -> anyhow::Result<()> {
        run_expiry_sweep_loop(|now_millis, limit| self.remove_expired_namespaces(now_millis, limit))
            .await
    }

    fn namespace_to_db(namespace: &KeyValueStorageNamespace) -> String {
        match namespace {
            KeyValueStorageNamespace::RunningWorkers => "kv-running_workers".to_string(),
            KeyValueStorageNamespace::Worker { owned_agent_id }
            | KeyValueStorageNamespace::AgentStatus { owned_agent_id, .. }
            | KeyValueStorageNamespace::AgentInvocationResultIndex { owned_agent_id, .. }
            | KeyValueStorageNamespace::AgentStatusCheckpoint { owned_agent_id, .. }
            | KeyValueStorageNamespace::AgentDurableStreamSessionIndex { owned_agent_id, .. }
            | KeyValueStorageNamespace::AgentOplogRetention { owned_agent_id }
            | KeyValueStorageNamespace::Promise { owned_agent_id, .. } => format!(
                "kv-worker-{}_{}.db",
                owned_agent_id.environment_id, owned_agent_id.agent_id
            ),
            KeyValueStorageNamespace::Schedule => "kv-schedule.db".to_string(),
            KeyValueStorageNamespace::UserDefined { .. } => "kv-user-defined.db".to_string(),
        }
    }
}

impl Debug for MultiSqliteKeyValueStorage {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "MultiSqliteKeyValueStorage")
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl KeyValueStorage for MultiSqliteKeyValueStorage {
    async fn set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
    ) -> Result<(), KeyValueStorageError> {
        self.storage_by_namespace(&namespace)
            .await?
            .set(svc_name, api_name, entity_name, namespace, key, value)
            .await
    }

    async fn set_with_expiry(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
        expiry: Duration,
    ) -> Result<(), KeyValueStorageError> {
        self.storage_by_namespace(&namespace)
            .await?
            .set_with_expiry(
                svc_name,
                api_name,
                entity_name,
                namespace,
                key,
                value,
                expiry,
            )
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
        self.storage_by_namespace(&namespace)
            .await?
            .set_many(svc_name, api_name, entity_name, namespace, pairs)
            .await
    }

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
        self.storage_by_namespace(&namespace)
            .await?
            .compare_and_set_many(
                svc_name,
                api_name,
                entity_name,
                namespace,
                key,
                expected,
                deletes,
                pairs,
            )
            .await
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
        self.storage_by_namespace(&namespace)
            .await?
            .compare_and_mutate_many(
                svc_name,
                api_name,
                entity_name,
                namespace,
                key,
                expected,
                sets,
                deletions,
                expiry,
            )
            .await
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
        self.storage_by_namespace(&namespace)
            .await?
            .set_if_not_exists(svc_name, api_name, entity_name, namespace, key, value)
            .await
    }

    async fn get(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<Option<Bytes>, KeyValueStorageError> {
        self.storage_by_namespace(&namespace)
            .await?
            .get(svc_name, api_name, entity_name, namespace, key)
            .await
    }

    async fn get_many(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        keys: Arc<[String]>,
    ) -> Result<Vec<Option<Bytes>>, KeyValueStorageError> {
        self.storage_by_namespace(&namespace)
            .await?
            .get_many(svc_name, api_name, entity_name, namespace, keys)
            .await
    }

    async fn get_all(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
    ) -> Result<Vec<(String, Bytes)>, KeyValueStorageError> {
        self.storage_by_namespace(&namespace)
            .await?
            .get_all(svc_name, api_name, entity_name, namespace)
            .await
    }

    async fn del(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<(), KeyValueStorageError> {
        self.storage_by_namespace(&namespace)
            .await?
            .del(svc_name, api_name, namespace, key)
            .await
    }

    async fn del_many(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: KeyValueStorageNamespace,
        keys: Arc<[String]>,
    ) -> Result<(), KeyValueStorageError> {
        self.storage_by_namespace(&namespace)
            .await?
            .del_many(svc_name, api_name, namespace, keys)
            .await
    }

    async fn exists(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<bool, KeyValueStorageError> {
        self.storage_by_namespace(&namespace)
            .await?
            .exists(svc_name, api_name, namespace, key)
            .await
    }

    async fn keys(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: KeyValueStorageNamespace,
    ) -> Result<Vec<String>, KeyValueStorageError> {
        self.storage_by_namespace(&namespace)
            .await?
            .keys(svc_name, api_name, namespace)
            .await
    }

    async fn add_to_set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
    ) -> Result<(), KeyValueStorageError> {
        self.storage_by_namespace(&namespace)
            .await?
            .add_to_set(svc_name, api_name, entity_name, namespace, key, value)
            .await
    }

    async fn remove_from_set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
    ) -> Result<(), KeyValueStorageError> {
        self.storage_by_namespace(&namespace)
            .await?
            .remove_from_set(svc_name, api_name, entity_name, namespace, key, value)
            .await
    }

    async fn members_of_set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<Vec<Bytes>, KeyValueStorageError> {
        self.storage_by_namespace(&namespace)
            .await?
            .members_of_set(svc_name, api_name, entity_name, namespace, key)
            .await
    }

    async fn add_to_sorted_set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        score: f64,
        value: &[u8],
    ) -> Result<(), KeyValueStorageError> {
        self.storage_by_namespace(&namespace)
            .await?
            .add_to_sorted_set(
                svc_name,
                api_name,
                entity_name,
                namespace,
                key,
                score,
                value,
            )
            .await
    }

    async fn remove_from_sorted_set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
    ) -> Result<(), KeyValueStorageError> {
        self.storage_by_namespace(&namespace)
            .await?
            .remove_from_sorted_set(svc_name, api_name, entity_name, namespace, key, value)
            .await
    }

    async fn get_sorted_set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<Vec<(f64, Bytes)>, KeyValueStorageError> {
        self.storage_by_namespace(&namespace)
            .await?
            .get_sorted_set(svc_name, api_name, entity_name, namespace, key)
            .await
    }

    async fn query_sorted_set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        min: f64,
        max: f64,
    ) -> Result<Vec<(f64, Bytes)>, KeyValueStorageError> {
        self.storage_by_namespace(&namespace)
            .await?
            .query_sorted_set(svc_name, api_name, entity_name, namespace, key, min, max)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    test_r::enable!();

    /// The database is opened on the path of the first operation that needs it, so the failure to
    /// open it must reach the caller classified - not flattened into an unretryable `Other` by a
    /// trip through `String`. A path that cannot be opened at all stays `Other`, which is what a
    /// caller should see immediately rather than after the whole retry budget.
    #[test]
    async fn lazy_initialization_failure_keeps_its_classification() {
        let tempdir = tempfile::tempdir().unwrap();
        // A directory where the database file belongs: SQLite cannot open it, and no retry would
        // change that.
        std::fs::create_dir(tempdir.path().join("kv-schedule.db")).unwrap();
        let storage = MultiSqliteKeyValueStorage::new(tempdir.path(), 1, false);

        let error = storage
            .get(
                "test",
                "get",
                "key-value",
                KeyValueStorageNamespace::Schedule,
                "key",
            )
            .await
            .expect_err("a database that cannot be opened must fail the operation");

        assert!(matches!(error, KeyValueStorageError::Other(_)), "{error:?}");
        assert!(!error.is_retryable(true));
    }
}

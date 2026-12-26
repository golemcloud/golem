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
use crate::storage::{MULTI_SQLITE_CACHED_DATABASES, MULTI_SQLITE_IDLE_DATABASE_TTL};
use async_trait::async_trait;
use bytes::Bytes;
use golem_service_support::cache::{
    BackgroundEvictionMode, Cache, FullCacheEvictionMode, SimpleCache,
};
use golem_service_support::config::DbSqliteConfig;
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
                Some(MULTI_SQLITE_CACHED_DATABASES),
                FullCacheEvictionMode::LeastRecentlyUsed(1),
                BackgroundEvictionMode::OlderThan {
                    ttl: MULTI_SQLITE_IDLE_DATABASE_TTL,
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
    /// at or before `now_millis`, with their rows, and answers the largest number that it removed
    /// from one database. A database that fails is logged and skipped, so that the others are
    /// still swept.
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
        // One pass over the databases is one sweep, and `limit` holds for each database. The
        // answer is the largest count of one database, so the sweep loop repeats only while a
        // database still had a full batch to remove.
        let mut removed = 0;
        for db in databases {
            // The pool of an agent in use is in the cache. A database without a pool there gets a
            // pool for this sweep only, so the sweep does not evict the pools of agents in use.
            let result = match self.cache.try_get(&db).await {
                Some(storage) => storage.remove_expired_namespaces(now_millis, limit).await,
                None => {
                    let db_path = self.root_dir.join(&db).to_string_lossy().to_string();
                    match Self::init_storage(self.max_connections, self.foreign_keys, db_path).await
                    {
                        Ok(storage) => {
                            let result = storage.remove_expired_namespaces(now_millis, limit).await;
                            storage.pool().close().await;
                            result
                        }
                        Err(error) => Err(error),
                    }
                }
            };
            match result {
                Ok(count) => removed = removed.max(count),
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
            KeyValueStorageNamespace::ShardRecovery { shard_id } => {
                format!("kv-shard-recovery-{shard_id}.db")
            }
            KeyValueStorageNamespace::Worker { owned_agent_id }
            | KeyValueStorageNamespace::AgentStatus { owned_agent_id, .. }
            | KeyValueStorageNamespace::AgentInvocationResultIndex { owned_agent_id, .. }
            | KeyValueStorageNamespace::AgentWebhookAndPromiseIndex { owned_agent_id, .. }
            | KeyValueStorageNamespace::AgentStatusCheckpoint { owned_agent_id, .. }
            | KeyValueStorageNamespace::AgentDurableStreamSessionIndex { owned_agent_id, .. }
            | KeyValueStorageNamespace::StreamIndexStage(super::StreamIndexStage {
                owned_agent_id,
                ..
            })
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

    async fn finish_stream_index(
        &self,
        stage: &super::StreamIndexStage,
        publication: Option<super::StreamIndexPublication<'_>>,
    ) -> Result<(), KeyValueStorageError> {
        self.storage_by_namespace(&stage.destination())
            .await?
            .finish_stream_index(stage, publication)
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
    use crate::storage::keyvalue::expiry_deadline_millis;
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::{AgentFingerprint, AgentId, OwnedAgentId};
    use pretty_assertions::assert_eq;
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

    /// Writes one row in each of `namespaces`, which expire after a minute.
    async fn write_expiring(
        storage: &MultiSqliteKeyValueStorage,
        namespaces: &[KeyValueStorageNamespace],
    ) {
        for namespace in namespaces {
            assert!(
                storage
                    .compare_and_mutate_many(
                        "test",
                        "write",
                        "key-value",
                        namespace.clone(),
                        "key",
                        None,
                        &[("key", b"value")],
                        &[],
                        Duration::from_secs(60),
                    )
                    .await
                    .unwrap()
            );
        }
    }

    /// A sweep does not put the pool of a database into the cache, so it evicts no pool of an
    /// agent in use, and `limit` holds for each database: the answer is the largest number of
    /// namespaces removed from one database, so the sweep loop repeats only while one database
    /// had a full batch.
    #[test]
    async fn the_expiry_sweep_keeps_the_pool_cache_and_bounds_each_database() {
        let tempdir = tempfile::tempdir().unwrap();
        let storage = MultiSqliteKeyValueStorage::new(tempdir.path(), 1, false);
        let environment_id = EnvironmentId::new();
        let namespaces = |agent: u128| {
            let owned_agent_id = OwnedAgentId::new(environment_id, &AgentId::from_parts(7, agent));
            let fingerprint = AgentFingerprint::new();
            [
                KeyValueStorageNamespace::AgentStatus {
                    owned_agent_id: owned_agent_id.clone(),
                    fingerprint,
                },
                KeyValueStorageNamespace::AgentInvocationResultIndex {
                    owned_agent_id: owned_agent_id.clone(),
                    fingerprint,
                },
                KeyValueStorageNamespace::AgentStatusCheckpoint {
                    owned_agent_id,
                    fingerprint,
                },
            ]
        };
        let in_use = namespaces(1);
        let archived = namespaces(2);
        write_expiring(&storage, &in_use[..1]).await;
        // Another storage on the same root writes the archived agent, so its pool is not in the
        // cache of the swept storage.
        write_expiring(
            &MultiSqliteKeyValueStorage::new(tempdir.path(), 1, false),
            &archived,
        )
        .await;
        let cached_before = storage.cache.keys().await;

        let after_expiry = expiry_deadline_millis(Duration::from_secs(120));
        let first = storage
            .remove_expired_namespaces(after_expiry, 2)
            .await
            .unwrap();
        let second = storage
            .remove_expired_namespaces(after_expiry, 2)
            .await
            .unwrap();
        let cached_after = storage.cache.keys().await;
        let mut left = Vec::new();
        for namespace in in_use[..1].iter().chain(&archived) {
            left.extend(
                storage
                    .get("test", "read", "key-value", namespace.clone(), "key")
                    .await
                    .unwrap(),
            );
        }

        assert_eq!(cached_before.len(), 1);
        assert_eq!(
            (first, second, cached_after, left),
            (2, 1, cached_before, Vec::new())
        );
    }
}

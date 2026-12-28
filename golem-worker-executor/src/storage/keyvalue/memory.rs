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

use crate::storage::keyvalue::{KeyValueStorage, KeyValueStorageError, KeyValueStorageNamespace};
use async_trait::async_trait;
use bytes::Bytes;
use scc::hash_map::Entry;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug)]
pub struct InMemoryKeyValueStorage {
    kvs: scc::HashMap<String, Vec<u8>>,
    sets: scc::HashMap<String, scc::HashSet<Vec<u8>>>,
    sorted_sets: scc::HashMap<String, Vec<(f64, Vec<u8>)>>,
    /// Guards the plain key-value (`kvs`) operations so that multi-key writes/reads
    /// (`set_many`/`get_many`/`del_many`) are atomic with respect to each other and to single-key
    /// writes. `scc::HashMap` only provides per-key atomicity; this lock provides the cross-key
    /// all-or-nothing semantics the split agent-status cache relies on. Writes take the write
    /// lock, reads take the read lock. (`sets`/`sorted_sets` are independent and not guarded.)
    // A refold switches the physical namespace of the stream index under this same lock.
    kvs_lock: tokio::sync::RwLock<HashMap<KeyValueStorageNamespace, KeyValueStorageNamespace>>,
}

impl Default for InMemoryKeyValueStorage {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryKeyValueStorage {
    pub fn new() -> Self {
        Self {
            kvs: scc::HashMap::new(),
            sets: scc::HashMap::new(),
            sorted_sets: scc::HashMap::new(),
            kvs_lock: tokio::sync::RwLock::new(HashMap::new()),
        }
    }

    pub fn kvs(&self) -> &scc::HashMap<String, Vec<u8>> {
        &self.kvs
    }

    pub fn sets(&self) -> &scc::HashMap<String, scc::HashSet<Vec<u8>>> {
        &self.sets
    }

    pub fn sorted_sets(&self) -> &scc::HashMap<String, Vec<(f64, Vec<u8>)>> {
        &self.sorted_sets
    }

    fn composite_key(namespace: &KeyValueStorageNamespace, key: &str) -> String {
        format!("{namespace:?}/{key}")
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl KeyValueStorage for InMemoryKeyValueStorage {
    async fn set(
        &self,
        _svc_name: &'static str,
        _api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
    ) -> Result<(), KeyValueStorageError> {
        let guard = self.kvs_lock.write().await;
        let namespace = guard.get(&namespace).unwrap_or(&namespace);
        self.kvs
            .upsert_async(Self::composite_key(namespace, key), value.to_vec())
            .await;
        Ok(())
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
        _svc_name: &'static str,
        _api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        pairs: &[(&str, &[u8])],
    ) -> Result<(), KeyValueStorageError> {
        let guard = self.kvs_lock.write().await;
        let namespace = guard.get(&namespace).unwrap_or(&namespace);
        for (key, value) in pairs {
            self.kvs
                .upsert_async(Self::composite_key(namespace, key), value.to_vec())
                .await;
        }
        Ok(())
    }

    async fn compare_and_set_many(
        &self,
        _svc_name: &'static str,
        _api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        expected: Option<&[u8]>,
        deletes: &[&str],
        pairs: &[(&str, &[u8])],
    ) -> Result<bool, KeyValueStorageError> {
        let guard = self.kvs_lock.write().await;
        let namespace = guard.get(&namespace).unwrap_or(&namespace);
        let matches = self
            .kvs
            .read_async(&Self::composite_key(namespace, key), |_, value| {
                expected == Some(value.as_slice())
            })
            .await
            .unwrap_or(expected.is_none());
        if !matches {
            return Ok(false);
        }
        for field_key in deletes {
            self.kvs
                .remove_async(&Self::composite_key(namespace, field_key))
                .await;
        }
        for (field_key, value) in pairs {
            self.kvs
                .upsert_async(Self::composite_key(namespace, field_key), value.to_vec())
                .await;
        }
        Ok(true)
    }

    async fn compare_and_mutate_many(
        &self,
        _svc_name: &'static str,
        _api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        expected: Option<&[u8]>,
        sets: &[(&str, &[u8])],
        deletions: &[&str],
        _expiry: Duration,
    ) -> Result<bool, KeyValueStorageError> {
        let mut guard = self.kvs_lock.write().await;
        let physical = guard.get(&namespace).unwrap_or(&namespace);
        let matches = self
            .kvs
            .read_async(&Self::composite_key(physical, key), |_, value| {
                expected == Some(value.as_slice())
            })
            .await
            .unwrap_or(expected.is_none());
        if !matches {
            return Ok(false);
        }
        for (field, value) in sets {
            self.kvs
                .upsert_async(Self::composite_key(physical, field), value.to_vec())
                .await;
        }
        for field in deletions {
            self.kvs
                .remove_async(&Self::composite_key(physical, field))
                .await;
        }
        if sets.is_empty() && deletions.contains(&key) && physical != &namespace {
            let prefix = Self::composite_key(physical, "");
            if self.kvs.iter_sync(|key, _| !key.starts_with(&prefix))
                && let Some(previous) = guard.remove(&namespace)
            {
                guard.remove(&previous);
            }
        }
        Ok(true)
    }

    async fn finish_stream_index(
        &self,
        stage: &super::StreamIndexStage,
        publication: Option<super::StreamIndexPublication<'_>>,
    ) -> Result<(), KeyValueStorageError> {
        let mut guard = self.kvs_lock.write().await;
        let source = stage.namespace();
        let dest = stage.destination();
        let current = guard.get(&dest).unwrap_or(&dest);
        if current == &source {
            return Ok(());
        }
        let publish = publication.is_some_and(|p| {
            self.kvs
                .contains_sync(&Self::composite_key(&source, p.marker))
                && self
                    .kvs
                    .read_sync(&Self::composite_key(current, p.marker), |_, value| {
                        p.expected == Some(value.as_slice())
                    })
                    .unwrap_or(p.expected.is_none())
        });
        let discard = Self::composite_key(if publish { current } else { &source }, "");
        if publish {
            // Resolve the consumed stage to the empty original prefix. Only the public name
            // may see the winning rows, even on a retry after an ambiguous response.
            if let Some(previous) = guard.insert(dest.clone(), source.clone()) {
                guard.remove(&previous);
            }
            guard.insert(source, dest);
        }
        self.kvs.retain_sync(|key, _| !key.starts_with(&discard));
        Ok(())
    }

    async fn set_if_not_exists(
        &self,
        _svc_name: &'static str,
        _api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
    ) -> Result<bool, KeyValueStorageError> {
        let guard = self.kvs_lock.write().await;
        let namespace = guard.get(&namespace).unwrap_or(&namespace);
        match self
            .kvs
            .entry_async(Self::composite_key(namespace, key))
            .await
        {
            Entry::Occupied(_) => Ok(false),
            Entry::Vacant(entry) => {
                entry.insert_entry(value.to_vec());
                Ok(true)
            }
        }
    }

    async fn get(
        &self,
        _svc_name: &'static str,
        _api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<Option<Bytes>, KeyValueStorageError> {
        let guard = self.kvs_lock.read().await;
        let namespace = guard.get(&namespace).unwrap_or(&namespace);
        Ok(self
            .kvs
            .read_async(&Self::composite_key(namespace, key), |_, value| {
                Bytes::from(value.clone())
            })
            .await)
    }

    async fn get_many(
        &self,
        _svc_name: &'static str,
        _api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        keys: Arc<[String]>,
    ) -> Result<Vec<Option<Bytes>>, KeyValueStorageError> {
        // Single read lock for the whole batch so the returned values are a consistent snapshot.
        let guard = self.kvs_lock.read().await;
        let namespace = guard.get(&namespace).unwrap_or(&namespace);
        let mut result = Vec::new();
        for key in keys.iter() {
            result.push(
                self.kvs
                    .read_async(&Self::composite_key(namespace, key), |_, value| {
                        Bytes::from(value.clone())
                    })
                    .await,
            );
        }
        Ok(result)
    }

    async fn get_all(
        &self,
        _svc_name: &'static str,
        _api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
    ) -> Result<Vec<(String, Bytes)>, KeyValueStorageError> {
        // Single read lock for the whole scan so the returned pairs are a consistent snapshot.
        let guard = self.kvs_lock.read().await;
        let prefix = Self::composite_key(guard.get(&namespace).unwrap_or(&namespace), "");
        let mut result = Vec::new();
        self.kvs
            .iter_async(|key, value| {
                if key.starts_with(&prefix) {
                    result.push((key[prefix.len()..].to_string(), Bytes::from(value.clone())));
                }
                true
            })
            .await;
        Ok(result)
    }

    async fn del(
        &self,
        _svc_name: &'static str,
        _api_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<(), KeyValueStorageError> {
        let guard = self.kvs_lock.write().await;
        let namespace = guard.get(&namespace).unwrap_or(&namespace);
        self.kvs
            .remove_async(&Self::composite_key(namespace, key))
            .await;
        Ok(())
    }

    async fn del_many(
        &self,
        _svc_name: &'static str,
        _api_name: &'static str,
        namespace: KeyValueStorageNamespace,
        keys: Arc<[String]>,
    ) -> Result<(), KeyValueStorageError> {
        let guard = self.kvs_lock.write().await;
        let namespace = guard.get(&namespace).unwrap_or(&namespace);
        for key in keys.iter() {
            self.kvs
                .remove_async(&Self::composite_key(namespace, key))
                .await;
        }
        Ok(())
    }

    async fn exists(
        &self,
        _svc_name: &'static str,
        _api_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<bool, KeyValueStorageError> {
        let guard = self.kvs_lock.read().await;
        let namespace = guard.get(&namespace).unwrap_or(&namespace);
        Ok(self
            .kvs
            .contains_async(&Self::composite_key(namespace, key))
            .await)
    }

    async fn keys(
        &self,
        _svc_name: &'static str,
        _api_name: &'static str,
        namespace: KeyValueStorageNamespace,
    ) -> Result<Vec<String>, KeyValueStorageError> {
        let guard = self.kvs_lock.read().await;
        let prefix = Self::composite_key(guard.get(&namespace).unwrap_or(&namespace), "");
        let mut result = Vec::new();
        self.kvs
            .iter_async(|key, _| {
                if key.starts_with(&prefix) {
                    result.push(key[prefix.len()..].to_string());
                }
                true
            })
            .await;
        Ok(result)
    }

    async fn add_to_set(
        &self,
        _svc_name: &'static str,
        _api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
    ) -> Result<(), KeyValueStorageError> {
        let set = self
            .sets
            .entry_async(Self::composite_key(&namespace, key))
            .await
            .or_default();
        let _ = set.replace_async(value.to_vec()).await;
        Ok(())
    }

    async fn remove_from_set(
        &self,
        _svc_name: &'static str,
        _api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
    ) -> Result<(), KeyValueStorageError> {
        match self
            .sets
            .entry_async(Self::composite_key(&namespace, key))
            .await
        {
            Entry::Occupied(mut entry) => {
                entry.get_mut().remove_async(value).await;
            }
            Entry::Vacant(_) => {}
        }
        Ok(())
    }

    async fn members_of_set(
        &self,
        _svc_name: &'static str,
        _api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<Vec<Bytes>, KeyValueStorageError> {
        match self
            .sets
            .get_async(&Self::composite_key(&namespace, key))
            .await
        {
            Some(entry) => {
                let mut result = Vec::new();
                entry
                    .iter_async(|v| {
                        result.push(Bytes::from(v.clone()));
                        true
                    })
                    .await;
                Ok(result)
            }
            None => Ok(Vec::new()),
        }
    }

    async fn add_to_sorted_set(
        &self,
        _svc_name: &'static str,
        _api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        score: f64,
        value: &[u8],
    ) -> Result<(), KeyValueStorageError> {
        let mut entry = self
            .sorted_sets
            .entry_async(Self::composite_key(&namespace, key))
            .await
            .or_default();
        entry.retain(|(_, v)| v != value);
        entry.push((score, value.to_vec()));
        entry.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
        Ok(())
    }

    async fn remove_from_sorted_set(
        &self,
        _svc_name: &'static str,
        _api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
    ) -> Result<(), KeyValueStorageError> {
        let mut entry = self
            .sorted_sets
            .entry_async(Self::composite_key(&namespace, key))
            .await
            .or_default();
        entry.retain(|(_, v)| v != value);
        entry.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
        Ok(())
    }

    async fn get_sorted_set(
        &self,
        _svc_name: &'static str,
        _api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<Vec<(f64, Bytes)>, KeyValueStorageError> {
        Ok(self
            .sorted_sets
            .read_async(&Self::composite_key(&namespace, key), |_, entry| {
                entry
                    .iter()
                    .map(|(score, value)| (*score, Bytes::from(value.clone())))
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default())
    }

    async fn query_sorted_set(
        &self,
        _svc_name: &'static str,
        _api_name: &'static str,
        _entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        min: f64,
        max: f64,
    ) -> Result<Vec<(f64, Bytes)>, KeyValueStorageError> {
        Ok(self
            .sorted_sets
            .read_async(&Self::composite_key(&namespace, key), |_, entry| {
                entry
                    .iter()
                    .filter(|(score, _)| *score >= min && *score <= max)
                    .map(|(score, value)| (*score, Bytes::from(value.clone())))
                    .collect()
            })
            .await
            .unwrap_or_default())
    }
}

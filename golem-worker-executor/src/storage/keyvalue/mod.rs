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

pub mod fault_injecting;
pub mod memory;
pub mod multi_sqlite;
pub mod namespace_routed;
pub mod postgres;
pub mod redis;
pub mod retrying;
pub mod sqlite;

use async_trait::async_trait;
use bytes::Bytes;
use desert_rust::{BinaryDeserializer, BinarySerializer};
use golem_common::SafeDisplay;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::{AgentFingerprint, OwnedAgentId, ShardId};
use golem_common::serialization::{DecodeError, decode, serialize};
use golem_service_base::repo::{RepoError, is_transient_sqlx_error};
use std::fmt::{Debug, Display, Formatter};
use std::sync::Arc;
use std::time::Duration;

/// How often the SQL backends remove expired namespaces, and how many each statement removes.
const EXPIRY_SWEEP_INTERVAL: Duration = Duration::from_secs(10 * 60);
const EXPIRY_SWEEP_BATCH: i64 = 1000;

/// The Unix time in milliseconds at which a namespace refreshed now with `expiry` expires.
pub fn expiry_deadline_millis(expiry: Duration) -> i64 {
    now_millis().saturating_add(i64::try_from(expiry.as_millis()).unwrap_or(i64::MAX))
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Runs `remove_expired` (the removal of up to a batch of namespaces expired at the given time)
/// in batches every [`EXPIRY_SWEEP_INTERVAL`]. A failed sweep is logged and repeated at the next
/// interval; the loop never ends.
pub async fn run_expiry_sweep_loop<F, Fut>(remove_expired: F) -> anyhow::Result<()>
where
    F: Fn(i64, i64) -> Fut,
    Fut: Future<Output = Result<u64, KeyValueStorageError>>,
{
    let mut interval = tokio::time::interval(EXPIRY_SWEEP_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let now = now_millis();
        loop {
            match remove_expired(now, EXPIRY_SWEEP_BATCH).await {
                Ok(removed) if removed as i64 >= EXPIRY_SWEEP_BATCH => continue,
                Ok(_) => break,
                Err(error) => {
                    tracing::warn!(%error, "Failed to remove expired key-value namespaces");
                    break;
                }
            }
        }
    }
}

/// Error returned by every [`KeyValueStorage`] operation.
///
/// The variants classify how a failure may be *retried* rather than mirroring any one backend's
/// error taxonomy. Each backend maps its own errors onto them, which is what lets a single retry
/// policy - [`retrying::RetryingKeyValueStorage`] - behave identically no matter which backend is
/// configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyValueStorageError {
    /// A transient failure that happened before the operation reached the backend: a connection
    /// pool acquisition timeout, or a request the client refused to dispatch. The operation is
    /// guaranteed not to have been applied, so retrying it is safe even when it is not idempotent.
    NotAttempted(String),
    /// A transient failure where the operation may or may not have been applied: a mid-operation
    /// I/O error, a timeout waiting for the response, or a dropped connection. Retrying is only
    /// safe for idempotent operations.
    Transient(String),
    /// Any other failure, including every failure not known to be transient. Never retried.
    Other(String),
}

impl KeyValueStorageError {
    pub fn other(message: impl Display) -> Self {
        Self::Other(message.to_string())
    }

    /// Classifies a failure to *initialize* a backend - opening its connection pool, or running its
    /// migrations - which a lazily-created backend does on the path of the operation that first
    /// needs it.
    ///
    /// A transient cause is [`Self::NotAttempted`] rather than [`Self::Transient`]: initialization
    /// runs before the operation, so whatever the caller was about to do, none of it was applied,
    /// and even a non-idempotent operation is safe to retry. Anything else stays [`Self::Other`],
    /// so a misconfigured or corrupt database fails immediately instead of spending the whole retry
    /// budget on an outcome that cannot change.
    pub fn initialization_failed(context: &str, error: anyhow::Error) -> Self {
        // The whole chain, not just the outermost error: a migration failure arrives wrapped in a
        // `sqlx::migrate::MigrateError` whose source is the sqlx error worth classifying on.
        let transient = error
            .chain()
            .filter_map(|cause| cause.downcast_ref::<sqlx::Error>())
            .any(is_transient_sqlx_error);

        let message = format!("{context}: {error:#}");
        if transient {
            Self::NotAttempted(message)
        } else {
            Self::Other(message)
        }
    }

    /// Whether retrying the failed operation is safe. `idempotent` describes the operation, not the
    /// error: an operation is idempotent when running it twice has the same effect and yields the
    /// same result as running it once.
    pub fn is_retryable(&self, idempotent: bool) -> bool {
        match self {
            Self::NotAttempted(_) => true,
            Self::Transient(_) => idempotent,
            Self::Other(_) => false,
        }
    }
}

impl Display for KeyValueStorageError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAttempted(message) => write!(
                f,
                "Transient key-value storage error (not attempted): {message}"
            ),
            Self::Transient(message) => write!(f, "Transient key-value storage error: {message}"),
            Self::Other(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for KeyValueStorageError {}

impl From<KeyValueStorageError> for String {
    fn from(error: KeyValueStorageError) -> Self {
        error.to_string()
    }
}

/// The error of a key-value read that decodes the stored values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KeyValueReadError {
    /// The storage did not answer the read.
    Storage(String),
    /// A stored value of the entity does not decode. The error does not keep the stored bytes.
    /// It is rare, so it is boxed and the error stays as small as a storage failure.
    Undecodable(Box<UndecodableValue>),
}

/// The entity and the decode error of a stored value that does not decode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UndecodableValue {
    pub(crate) svc_name: &'static str,
    pub(crate) api_name: &'static str,
    pub(crate) entity_name: &'static str,
    pub(crate) error: DecodeError,
}

impl Display for KeyValueReadError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Storage(error) => f.write_str(error),
            Self::Undecodable(undecodable) => {
                let UndecodableValue {
                    svc_name,
                    api_name,
                    entity_name,
                    error,
                } = undecodable.as_ref();
                write!(
                    f,
                    "stored {svc_name}/{api_name}/{entity_name} does not decode: "
                )?;
                // The text of invalid data can hold stored values, so only the version errors
                // show their cause.
                match error {
                    DecodeError::InvalidData(_) => f.write_str("invalid data"),
                    DecodeError::MissingVersion
                    | DecodeError::UnknownVersion(_)
                    | DecodeError::UnsupportedVersion(_) => write!(f, "{error}"),
                }
            }
        }
    }
}

impl std::error::Error for KeyValueReadError {}

impl From<KeyValueStorageError> for KeyValueReadError {
    fn from(error: KeyValueStorageError) -> Self {
        Self::Storage(error.into())
    }
}

impl From<String> for KeyValueStorageError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl From<RepoError> for KeyValueStorageError {
    fn from(error: RepoError) -> Self {
        // `to_safe_string` because repository errors can carry query fragments and row contents.
        let message = error.to_safe_string();
        if error.is_pool_timeout() {
            // Acquiring a connection timed out, so no statement reached the database.
            Self::NotAttempted(message)
        } else if error.is_transient() {
            Self::Transient(message)
        } else {
            Self::Other(message)
        }
    }
}

#[async_trait]
pub trait KeyValueStorage: Debug {
    async fn set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
    ) -> Result<(), KeyValueStorageError>;

    /// Unconditionally sets one value and establishes or refreshes the namespace expiry.
    /// Backends without expiry support apply the set atomically and ignore `expiry`.
    async fn set_with_expiry(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
        expiry: Duration,
    ) -> Result<(), KeyValueStorageError>;

    async fn set_many(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        pairs: &[(&str, &[u8])],
    ) -> Result<(), KeyValueStorageError>;

    /// Atomically compares `key` with `expected`, deletes fields, then writes every pair only on a
    /// match. Pair writes win when a field is also listed in `deletes`.
    /// `None` requires absence, not an empty value. A mismatch changes nothing.
    /// Redis supports this operation only for namespaces stored as a single hash.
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
    ) -> Result<bool, KeyValueStorageError>;

    /// On a matching field value, atomically applies all sets and deletions and refreshes expiry.
    /// `None` matches only an absent field. Backends without expiry support ignore `expiry`.
    ///
    /// When accessed through the retry decorator, `false` reports that the final attempt did not
    /// match. An earlier attempt may already have applied before its response was lost, so callers
    /// must not interpret `false` as proof that no mutation occurred.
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
    ) -> Result<bool, KeyValueStorageError>;

    /// Consume a private stream index. Publish only if the shared marker still matches and
    /// the stage still contains its marker. As with other SQL cache reads, the expiry deadline
    /// makes a namespace eligible for the sweep; only physical removal makes it unavailable.
    /// A lost race, a retry after success and a discard all leave the shared namespace untouched.
    /// The caller always reloads the shared marker after a publication attempt.
    async fn finish_stream_index(
        &self,
        stage: &StreamIndexStage,
        publication: Option<StreamIndexPublication<'_>>,
    ) -> Result<(), KeyValueStorageError>;

    async fn set_if_not_exists(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
    ) -> Result<bool, KeyValueStorageError>;

    async fn get(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<Option<Bytes>, KeyValueStorageError>;

    async fn get_many(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        keys: Arc<[String]>,
    ) -> Result<Vec<Option<Bytes>>, KeyValueStorageError>;

    /// Returns every `(field, value)` pair stored under `namespace` in a single atomic read.
    ///
    /// For the per-agent hash namespaces (split agent status / checkpoint) this is one round-trip
    /// that observes a consistent snapshot of all fields (Redis `HGETALL`, a single
    /// `SELECT ... WHERE namespace`, or one locked scan in memory) — unlike `keys` + `get_many`,
    /// which is two round-trips and can observe a torn write made between them.
    async fn get_all(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
    ) -> Result<Vec<(String, Bytes)>, KeyValueStorageError>;

    async fn del(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<(), KeyValueStorageError>;

    async fn del_many(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: KeyValueStorageNamespace,
        keys: Arc<[String]>,
    ) -> Result<(), KeyValueStorageError>;

    async fn exists(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<bool, KeyValueStorageError>;

    async fn keys(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: KeyValueStorageNamespace,
    ) -> Result<Vec<String>, KeyValueStorageError>;

    async fn add_to_set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
    ) -> Result<(), KeyValueStorageError>;

    async fn remove_from_set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
    ) -> Result<(), KeyValueStorageError>;

    async fn members_of_set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<Vec<Bytes>, KeyValueStorageError>;

    async fn add_to_sorted_set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        score: f64,
        value: &[u8],
    ) -> Result<(), KeyValueStorageError>;

    async fn remove_from_sorted_set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
    ) -> Result<(), KeyValueStorageError>;

    async fn get_sorted_set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<Vec<(f64, Bytes)>, KeyValueStorageError>;

    async fn query_sorted_set(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: KeyValueStorageNamespace,
        key: &str,
        min: f64,
        max: f64,
    ) -> Result<Vec<(f64, Bytes)>, KeyValueStorageError>;
}

pub trait KeyValueStorageLabelledApi<T: KeyValueStorage + ?Sized> {
    fn with(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
    ) -> LabelledKeyValueStorage<'_, T>;

    fn with_entity(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
    ) -> LabelledEntityKeyValueStorage<'_, T>;
}

impl<T: ?Sized + KeyValueStorage> KeyValueStorageLabelledApi<T> for T {
    fn with(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
    ) -> LabelledKeyValueStorage<'_, T> {
        LabelledKeyValueStorage::new(svc_name, api_name, self)
    }
    fn with_entity(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
    ) -> LabelledEntityKeyValueStorage<'_, T> {
        LabelledEntityKeyValueStorage::new(svc_name, api_name, entity_name, self)
    }
}

pub struct LabelledKeyValueStorage<'a, S: KeyValueStorage + ?Sized> {
    svc_name: &'static str,
    api_name: &'static str,
    storage: &'a S,
}

impl<'a, S: ?Sized + KeyValueStorage> LabelledKeyValueStorage<'a, S> {
    pub fn new(svc_name: &'static str, api_name: &'static str, storage: &'a S) -> Self {
        Self {
            svc_name,
            api_name,
            storage,
        }
    }

    pub async fn del(&self, namespace: KeyValueStorageNamespace, key: &str) -> Result<(), String> {
        golem_service_base::metrics::storage::record_logical_operation(
            "keyvalue",
            "delete",
            self.svc_name,
            self.api_name,
            "",
        );
        self.storage
            .del(self.svc_name, self.api_name, namespace, key)
            .await
            .map_err(Into::into)
    }

    pub async fn del_many(
        &self,
        namespace: KeyValueStorageNamespace,
        keys: Arc<[String]>,
    ) -> Result<(), String> {
        golem_service_base::metrics::storage::record_logical_operation(
            "keyvalue",
            "delete_many",
            self.svc_name,
            self.api_name,
            "",
        );
        self.storage
            .del_many(self.svc_name, self.api_name, namespace, keys)
            .await
            .map_err(Into::into)
    }

    pub async fn exists(
        &self,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<bool, String> {
        golem_service_base::metrics::storage::record_logical_operation(
            "keyvalue",
            "exists",
            self.svc_name,
            self.api_name,
            "",
        );
        self.storage
            .exists(self.svc_name, self.api_name, namespace, key)
            .await
            .map_err(Into::into)
    }

    pub async fn keys(&self, namespace: KeyValueStorageNamespace) -> Result<Vec<String>, String> {
        golem_service_base::metrics::storage::record_logical_operation(
            "keyvalue",
            "keys",
            self.svc_name,
            self.api_name,
            "",
        );
        self.storage
            .keys(self.svc_name, self.api_name, namespace)
            .await
            .map_err(Into::into)
    }
}

pub struct LabelledEntityKeyValueStorage<'a, S: KeyValueStorage + ?Sized> {
    svc_name: &'static str,
    api_name: &'static str,
    entity_name: &'static str,
    storage: &'a S,
}

impl<'a, S: ?Sized + KeyValueStorage> LabelledEntityKeyValueStorage<'a, S> {
    /// The error of a stored value of this entity that does not decode.
    fn undecodable(&self, error: DecodeError) -> KeyValueReadError {
        KeyValueReadError::Undecodable(Box::new(UndecodableValue {
            svc_name: self.svc_name,
            api_name: self.api_name,
            entity_name: self.entity_name,
            error,
        }))
    }

    fn record(&self, operation: &'static str) {
        golem_service_base::metrics::storage::record_logical_operation(
            "keyvalue",
            operation,
            self.svc_name,
            self.api_name,
            self.entity_name,
        );
    }

    pub fn new(
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        storage: &'a S,
    ) -> Self {
        Self {
            svc_name,
            api_name,
            entity_name,
            storage,
        }
    }

    pub async fn set<V: BinarySerializer>(
        &self,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &V,
    ) -> Result<(), String> {
        self.record("set");
        let serialized = serialize(value)?;

        self.storage
            .set(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
                &serialized,
            )
            .await
            .map_err(Into::into)
    }

    pub async fn set_raw(
        &self,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
    ) -> Result<(), String> {
        self.record("set");
        self.storage
            .set(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
                value,
            )
            .await
            .map_err(Into::into)
    }

    pub async fn set_raw_with_expiry(
        &self,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &[u8],
        expiry: Duration,
    ) -> Result<(), String> {
        self.storage
            .set_with_expiry(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
                value,
                expiry,
            )
            .await
            .map_err(Into::into)
    }

    pub async fn set_if_not_exists<V: BinarySerializer>(
        &self,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &V,
    ) -> Result<bool, String> {
        self.record("set_if_not_exists");
        let serialized = serialize(value)?;
        self.storage
            .set_if_not_exists(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
                &serialized,
            )
            .await
            .map_err(Into::into)
    }

    pub async fn set_many<V: BinarySerializer>(
        &self,
        namespace: KeyValueStorageNamespace,
        pairs: &[(&str, &V)],
    ) -> Result<(), String> {
        self.record("set_many");
        let pairs = pairs
            .iter()
            .map(|(k, v)| serialize(v).map(|v| (k.to_string(), v.to_vec())))
            .collect::<Result<Vec<_>, String>>()?;
        let pairs_refs: Vec<(&str, &[u8])> = pairs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_slice()))
            .collect();
        self.storage
            .set_many(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                &pairs_refs,
            )
            .await
            .map_err(Into::into)
    }

    pub async fn set_many_raw(
        &self,
        namespace: KeyValueStorageNamespace,
        pairs: &[(&str, &[u8])],
    ) -> Result<(), String> {
        self.record("set_many");
        self.storage
            .set_many(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                pairs,
            )
            .await
            .map_err(Into::into)
    }

    pub async fn compare_and_set_many_raw(
        &self,
        namespace: KeyValueStorageNamespace,
        key: &str,
        expected: Option<&[u8]>,
        deletes: &[&str],
        pairs: &[(&str, &[u8])],
    ) -> Result<bool, String> {
        self.record("compare_and_set_many");
        self.storage
            .compare_and_set_many(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
                expected,
                deletes,
                pairs,
            )
            .await
            .map_err(Into::into)
    }

    pub async fn compare_and_mutate_many_raw(
        &self,
        namespace: KeyValueStorageNamespace,
        key: &str,
        expected: Option<&[u8]>,
        sets: &[(&str, &[u8])],
        deletions: &[&str],
        expiry: Duration,
    ) -> Result<bool, String> {
        self.storage
            .compare_and_mutate_many(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
                expected,
                sets,
                deletions,
                expiry,
            )
            .await
            .map_err(Into::into)
    }

    pub(crate) async fn get<V: BinaryDeserializer>(
        &self,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<Option<V>, KeyValueReadError> {
        self.get_attempt_deserialize(namespace, key)
            .await
            .map_err(KeyValueReadError::Storage)?
            .transpose()
            .map_err(|error| self.undecodable(error))
    }

    /// Reads and decodes one value. The outer error is a failed storage read; the inner error is
    /// a stored value that does not decode, which a cache reader can take as a miss.
    pub async fn get_attempt_deserialize<V: BinaryDeserializer>(
        &self,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<Option<Result<V, DecodeError>>, String> {
        self.record("get");
        let maybe_bytes = self
            .storage
            .get(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
            )
            .await?;
        Ok(maybe_bytes.map(|bytes| decode(&bytes)))
    }

    pub async fn get_raw(
        &self,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<Option<Bytes>, String> {
        self.record("get");
        self.storage
            .get(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
            )
            .await
            .map_err(Into::into)
    }

    pub async fn get_many<V: BinaryDeserializer>(
        &self,
        namespace: KeyValueStorageNamespace,
        keys: Arc<[String]>,
    ) -> Result<Vec<Option<V>>, String> {
        self.record("get_many");
        let maybe_bytes = self
            .storage
            .get_many(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                keys,
            )
            .await?;
        let mut values = Vec::new();
        for maybe_bytes in maybe_bytes {
            if let Some(bytes) = maybe_bytes {
                let value: V =
                    decode(&bytes).map_err(|error| self.undecodable(error).to_string())?;
                values.push(Some(value));
            } else {
                values.push(None);
            }
        }
        Ok(values)
    }

    pub async fn get_many_raw(
        &self,
        namespace: KeyValueStorageNamespace,
        keys: Arc<[String]>,
    ) -> Result<Vec<Option<Bytes>>, String> {
        self.record("get_many");
        self.storage
            .get_many(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                keys,
            )
            .await
            .map_err(Into::into)
    }

    pub async fn get_all_raw(
        &self,
        namespace: KeyValueStorageNamespace,
    ) -> Result<Vec<(String, Bytes)>, String> {
        self.record("get_all");
        self.storage
            .get_all(self.svc_name, self.api_name, self.entity_name, namespace)
            .await
            .map_err(Into::into)
    }

    pub async fn add_to_set<V: BinarySerializer>(
        &self,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &V,
    ) -> Result<(), String> {
        self.record("add_to_set");
        let serialized = serialize(value)?;
        self.storage
            .add_to_set(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
                &serialized,
            )
            .await
            .map_err(Into::into)
    }

    pub async fn remove_from_set<V: BinarySerializer>(
        &self,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &V,
    ) -> Result<(), String> {
        self.record("remove_from_set");
        let serialized = serialize(value)?;
        self.storage
            .remove_from_set(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
                &serialized,
            )
            .await
            .map_err(Into::into)
    }

    pub(crate) async fn members_of_set<V: BinaryDeserializer>(
        &self,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<Vec<V>, KeyValueReadError> {
        self.record("members_of_set");
        let maybe_bytes = self
            .storage
            .members_of_set(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
            )
            .await?;
        let mut values = Vec::new();
        for bytes in maybe_bytes {
            let value: V = decode(&bytes).map_err(|error| self.undecodable(error))?;
            values.push(value);
        }
        Ok(values)
    }

    pub async fn add_to_sorted_set<V: BinarySerializer>(
        &self,
        namespace: KeyValueStorageNamespace,
        key: &str,
        score: f64,
        value: &V,
    ) -> Result<(), String> {
        self.record("add_to_sorted_set");
        let serialized = serialize(value)?;
        self.storage
            .add_to_sorted_set(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
                score,
                &serialized,
            )
            .await
            .map_err(Into::into)
    }

    pub async fn remove_from_sorted_set<V: BinarySerializer>(
        &self,
        namespace: KeyValueStorageNamespace,
        key: &str,
        value: &V,
    ) -> Result<(), String> {
        self.record("remove_from_sorted_set");
        let serialized = serialize(value)?;
        self.storage
            .remove_from_sorted_set(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
                &serialized,
            )
            .await
            .map_err(Into::into)
    }

    pub async fn get_sorted_set<V: BinaryDeserializer>(
        &self,
        namespace: KeyValueStorageNamespace,
        key: &str,
    ) -> Result<Vec<(f64, V)>, String> {
        self.record("get_sorted_set");
        let maybe_bytes = self
            .storage
            .get_sorted_set(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
            )
            .await?;
        let mut values = Vec::new();
        for (score, bytes) in maybe_bytes {
            let value: V = decode(&bytes).map_err(|error| self.undecodable(error).to_string())?;
            values.push((score, value));
        }
        Ok(values)
    }

    pub async fn query_sorted_set<V: BinaryDeserializer>(
        &self,
        namespace: KeyValueStorageNamespace,
        key: &str,
        min: f64,
        max: f64,
    ) -> Result<Vec<(f64, V)>, String> {
        self.record("query_sorted_set");
        let maybe_bytes = self
            .storage
            .query_sorted_set(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
                min,
                max,
            )
            .await?;
        let mut values = Vec::new();
        for (score, bytes) in maybe_bytes {
            let value: V = decode(&bytes).map_err(|error| self.undecodable(error).to_string())?;
            values.push((score, value));
        }
        Ok(values)
    }
}

#[derive(Clone, Copy)]
pub struct StreamIndexPublication<'a> {
    pub marker: &'a str,
    pub expected: Option<&'a [u8]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Ord, PartialOrd, Hash)]
pub struct StreamIndexStage {
    pub owned_agent_id: OwnedAgentId,
    pub fingerprint: AgentFingerprint,
    pub generation: uuid::Uuid,
}

impl StreamIndexStage {
    fn destination(&self) -> KeyValueStorageNamespace {
        KeyValueStorageNamespace::AgentDurableStreamSessionIndex {
            owned_agent_id: self.owned_agent_id.clone(),
            fingerprint: self.fingerprint,
        }
    }

    pub fn namespace(&self) -> KeyValueStorageNamespace {
        KeyValueStorageNamespace::StreamIndexStage(self.clone())
    }
}

/// Various namespaces for key-value storage
#[derive(Debug, Clone, PartialEq, Eq, Ord, PartialOrd, Hash)]
pub enum KeyValueStorageNamespace {
    RunningWorkers,
    /// Persistent recovery membership and its monotonic owner epoch, stored in one shard hash.
    ShardRecovery {
        shard_id: ShardId,
    },
    Worker {
        owned_agent_id: OwnedAgentId,
    },
    /// Per-agent cached status. Unlike `Worker` (a flat key space), this namespace is stored as
    /// one structure-per-agent (a Redis hash) so the cached `AgentStatusRecord` can be split into
    /// independently written fields: a small `core`, the bounded invocation-result `membership`,
    /// the `regions`, the `updates`, and one field per received card transfer. The `agent_id` is
    /// part of the namespace so each agent gets its own isolated key space (enabling per-agent
    /// `keys`/`del_many`).
    AgentStatus {
        owned_agent_id: OwnedAgentId,
        fingerprint: AgentFingerprint,
    },
    /// Per-incarnation invocation result index. Uses the same hash-style layout and cache routing
    /// as [`Self::AgentStatus`], but has an independent fingerprint-scoped physical namespace.
    AgentInvocationResultIndex {
        owned_agent_id: OwnedAgentId,
        fingerprint: AgentFingerprint,
    },
    /// Per-incarnation index of the finished webhooks and promises that left the bounded recent
    /// set of the cached status. Same layout and cache routing as
    /// [`Self::AgentInvocationResultIndex`], in a namespace of its own, so a reset of one index
    /// does not delete the fields of the other.
    AgentWebhookAndPromiseIndex {
        owned_agent_id: OwnedAgentId,
        fingerprint: AgentFingerprint,
    },
    /// Per-agent *clean* cached status checkpoint. Same physical layout as [`Self::AgentStatus`]
    /// (one structure-per-agent split into `core` / `membership` / `regions` / `updates` and
    /// per-transfer fields), but written only at structurally clean boundaries (snapshot save,
    /// throttled idle) where no jumpable oplog region is open. It is never advanced by the
    /// background status flusher, so it always holds a baseline before any later jump region and
    /// lets the status recompute fold forward from it instead of re-reading the whole oplog from
    /// index 1.
    AgentStatusCheckpoint {
        owned_agent_id: OwnedAgentId,
        fingerprint: AgentFingerprint,
    },
    /// Complete oplog-derived durable stream-session summaries and their coverage watermark.
    AgentDurableStreamSessionIndex {
        owned_agent_id: OwnedAgentId,
        fingerprint: AgentFingerprint,
    },
    StreamIndexStage(StreamIndexStage),
    /// Per-agent retained start of the oplog, with one hash field per agent mode. It has no
    /// expiry: the start of an oplog is a fact about its stored entries, not a cache.
    AgentOplogRetention {
        owned_agent_id: OwnedAgentId,
    },
    /// Per-incarnation promise storage. The fingerprint is part of the namespace, so a promise ID
    /// of a deleted incarnation finds no entry in the namespace of the re-created agent.
    Promise {
        owned_agent_id: OwnedAgentId,
        fingerprint: AgentFingerprint,
    },
    Schedule,
    UserDefined {
        environment_id: EnvironmentId,
        bucket: Arc<str>,
    },
}

impl KeyValueStorageNamespace {
    fn sql_name(&self) -> String {
        match self {
            Self::RunningWorkers => "running-workers".to_string(),
            Self::ShardRecovery { shard_id } => format!("shard-recovery:{shard_id}"),
            Self::Worker { .. } => "worker".to_string(),
            // agent_id embedded so each agent's split status fields are an isolated key space
            // (per-agent `keys`/`del_many` select only that agent's rows).
            Self::AgentStatus {
                owned_agent_id,
                fingerprint,
            } => {
                format!(
                    "agent-status:{}:{fingerprint}",
                    owned_agent_id.storage_key()
                )
            }
            Self::AgentInvocationResultIndex {
                owned_agent_id,
                fingerprint,
            } => {
                format!(
                    "agent-invocation-result-index:{}:{fingerprint}",
                    owned_agent_id.storage_key()
                )
            }
            Self::AgentWebhookAndPromiseIndex {
                owned_agent_id,
                fingerprint,
            } => {
                format!(
                    "agent-webhook-and-promise-index:{}:{fingerprint}",
                    owned_agent_id.storage_key()
                )
            }
            Self::AgentStatusCheckpoint {
                owned_agent_id,
                fingerprint,
            } => {
                format!(
                    "agent-status-checkpoint:{}:{fingerprint}",
                    owned_agent_id.storage_key()
                )
            }
            Self::AgentDurableStreamSessionIndex {
                owned_agent_id,
                fingerprint,
            } => {
                format!(
                    "agent:durable_stream_session_index:{}:{fingerprint}",
                    owned_agent_id.storage_key()
                )
            }
            Self::StreamIndexStage(stage) => {
                format!(
                    "{}:stage:{}",
                    stage.destination().sql_name(),
                    stage.generation
                )
            }
            Self::AgentOplogRetention { owned_agent_id } => {
                format!("agent:oplog_retention:{}", owned_agent_id.storage_key())
            }
            Self::Promise {
                owned_agent_id,
                fingerprint,
            } => format!("promises:{}:{fingerprint}", owned_agent_id.storage_key()),
            Self::Schedule => "schedule".to_string(),
            Self::UserDefined {
                environment_id,
                bucket,
            } => format!("user-defined:{environment_id}:{bucket}"),
        }
    }

    /// Whether the namespace is one agent's derived cache, whose expiry covers the whole
    /// namespace. The SQL backends record and sweep expiry only for these.
    pub fn expires_as_a_whole(&self) -> bool {
        matches!(
            self,
            Self::AgentStatus { .. }
                | Self::AgentInvocationResultIndex { .. }
                | Self::AgentWebhookAndPromiseIndex { .. }
                | Self::AgentStatusCheckpoint { .. }
                | Self::AgentDurableStreamSessionIndex { .. }
                | Self::StreamIndexStage(_)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{KeyValueReadError, KeyValueStorageError, UndecodableValue};
    use golem_service_base::repo::RepoError;
    use test_r::test;

    #[test]
    fn keyvalue_sql_namespace_names() {
        use super::KeyValueStorageNamespace::*;
        use golem_common::model::environment::EnvironmentId;
        use golem_common::model::{AgentFingerprint, AgentId, OwnedAgentId};
        use uuid::Uuid;

        let environment_id = EnvironmentId(Uuid::from_u128(1));
        let owned_agent_id = OwnedAgentId::new(environment_id, &AgentId::from_parts(7, 2));
        let fingerprint = AgentFingerprint(Uuid::from_u128(3));
        let agent = "00000000-0000-0000-0000-000000000001/00000007-0000-8000-8000-000000000002";
        let instance = format!("{agent}:00000000-0000-0000-0000-000000000003");

        assert_eq!(RunningWorkers.sql_name(), "running-workers");
        assert_eq!(Schedule.sql_name(), "schedule");
        assert_eq!(
            Worker {
                owned_agent_id: owned_agent_id.clone()
            }
            .sql_name(),
            "worker"
        );
        assert_eq!(
            UserDefined {
                environment_id,
                bucket: "a:b".into()
            }
            .sql_name(),
            "user-defined:00000000-0000-0000-0000-000000000001:a:b"
        );
        assert_eq!(
            AgentOplogRetention {
                owned_agent_id: owned_agent_id.clone()
            }
            .sql_name(),
            format!("agent:oplog_retention:{agent}")
        );
        for (namespace, prefix) in [
            (
                AgentStatus {
                    owned_agent_id: owned_agent_id.clone(),
                    fingerprint,
                },
                "agent-status",
            ),
            (
                AgentInvocationResultIndex {
                    owned_agent_id: owned_agent_id.clone(),
                    fingerprint,
                },
                "agent-invocation-result-index",
            ),
            (
                AgentWebhookAndPromiseIndex {
                    owned_agent_id: owned_agent_id.clone(),
                    fingerprint,
                },
                "agent-webhook-and-promise-index",
            ),
            (
                AgentStatusCheckpoint {
                    owned_agent_id: owned_agent_id.clone(),
                    fingerprint,
                },
                "agent-status-checkpoint",
            ),
            (
                AgentDurableStreamSessionIndex {
                    owned_agent_id: owned_agent_id.clone(),
                    fingerprint,
                },
                "agent:durable_stream_session_index",
            ),
            (
                Promise {
                    owned_agent_id,
                    fingerprint,
                },
                "promises",
            ),
        ] {
            assert_eq!(namespace.sql_name(), format!("{prefix}:{instance}"));
        }
    }

    /// A missing value is `None`. A stored value that does not decode is an error that names the
    /// decode problem and not the stored bytes: `get_attempt_deserialize` gives the typed decode
    /// error, so a cache reader can take it as a miss, and `get` fails.
    #[test]
    async fn a_missing_value_and_an_undecodable_value_stay_distinct() {
        use super::{KeyValueStorageLabelledApi, KeyValueStorageNamespace};
        use crate::storage::keyvalue::memory::InMemoryKeyValueStorage;
        use golem_common::serialization::DecodeError;

        let storage = InMemoryKeyValueStorage::new();
        let entity = storage.with_entity("test", "decode", "value");
        let namespace = || KeyValueStorageNamespace::RunningWorkers;
        entity
            .set_raw(namespace(), "unknown-version", &[255, b's', b'e', b'c'])
            .await
            .unwrap();
        entity
            .set_raw(namespace(), "invalid-data", &[3, 0xff, 0xff])
            .await
            .unwrap();

        assert_eq!(
            entity
                .get_attempt_deserialize::<String>(namespace(), "missing")
                .await,
            Ok(None)
        );
        assert_eq!(entity.get::<String>(namespace(), "missing").await, Ok(None));
        assert_eq!(
            entity
                .get_attempt_deserialize::<String>(namespace(), "unknown-version")
                .await,
            Ok(Some(Err(DecodeError::UnknownVersion(255))))
        );
        assert!(matches!(
            entity
                .get_attempt_deserialize::<String>(namespace(), "invalid-data")
                .await,
            Ok(Some(Err(DecodeError::InvalidData(_))))
        ));
        let error = entity
            .get::<String>(namespace(), "unknown-version")
            .await
            .unwrap_err();
        assert_eq!(
            error,
            KeyValueReadError::Undecodable(Box::new(UndecodableValue {
                svc_name: "test",
                api_name: "decode",
                entity_name: "value",
                error: DecodeError::UnknownVersion(255),
            }))
        );
        assert_eq!(
            error.to_string(),
            "stored test/decode/value does not decode: unknown serialization version: 255"
        );
        let error = entity
            .get::<String>(namespace(), "invalid-data")
            .await
            .unwrap_err();
        assert!(
            matches!(
                &error,
                KeyValueReadError::Undecodable(undecodable)
                    if matches!(undecodable.error, DecodeError::InvalidData(_))
            ),
            "{error:?}"
        );
        // The text of invalid data is not in the message.
        assert_eq!(
            error.to_string(),
            "stored test/decode/value does not decode: invalid data"
        );
    }

    /// A failure the backend never attempted may be retried whatever the operation is: repeating
    /// it cannot observe a write the first attempt made.
    #[test]
    fn not_attempted_is_retryable_for_every_operation() {
        let error = KeyValueStorageError::NotAttempted("pool timed out".to_string());
        assert!(error.is_retryable(true));
        assert!(error.is_retryable(false));
    }

    #[test]
    fn transient_is_retryable_only_for_idempotent_operations() {
        let error = KeyValueStorageError::Transient("connection reset".to_string());
        assert!(error.is_retryable(true));
        assert!(!error.is_retryable(false));
    }

    #[test]
    fn other_is_never_retryable() {
        let error = KeyValueStorageError::Other("bad request".to_string());
        assert!(!error.is_retryable(true));
        assert!(!error.is_retryable(false));
    }

    /// A pool acquisition timeout happens before any statement runs, so nothing reached the
    /// database and the operation is known not to have been applied.
    #[test]
    fn pool_timeout_is_classified_as_not_attempted() {
        let error = KeyValueStorageError::from(RepoError::from(sqlx::Error::PoolTimedOut));
        assert!(
            matches!(error, KeyValueStorageError::NotAttempted(_)),
            "{error:?}"
        );
    }

    /// A mid-query I/O error may have reached the database, so it must not be promoted to
    /// `NotAttempted`.
    #[test]
    fn mid_query_io_error_is_classified_as_transient() {
        let error = KeyValueStorageError::from(RepoError::from(sqlx::Error::Io(
            std::io::Error::new(std::io::ErrorKind::ConnectionReset, "connection reset"),
        )));
        assert!(
            matches!(error, KeyValueStorageError::Transient(_)),
            "{error:?}"
        );
    }

    /// Anything not known to be transient is permanent: retrying it would only delay the failure.
    #[test]
    fn other_repo_errors_are_not_retried() {
        let error = KeyValueStorageError::from(RepoError::UniqueViolation("duplicate".to_string()));
        assert!(matches!(error, KeyValueStorageError::Other(_)), "{error:?}");

        let error = KeyValueStorageError::from(RepoError::from(sqlx::Error::RowNotFound));
        assert!(matches!(error, KeyValueStorageError::Other(_)), "{error:?}");
    }

    /// Initialization runs before the operation that needed the backend, so a transient cause is
    /// `NotAttempted`: nothing was applied, whatever the caller was about to do.
    #[test]
    fn transient_initialization_failure_is_not_attempted() {
        let error = KeyValueStorageError::initialization_failed(
            "pool initialization failed",
            anyhow::Error::from(sqlx::Error::PoolTimedOut),
        );
        assert!(
            matches!(error, KeyValueStorageError::NotAttempted(_)),
            "{error:?}"
        );
        assert!(error.to_string().contains("pool initialization failed"));
    }

    /// The classification looks through the whole chain, because a migration failure reaches us
    /// wrapped: `sqlx::migrate::MigrateError` is what `downcast_ref` would see, and it is not what
    /// carries the retryability.
    #[test]
    fn transient_cause_is_found_through_a_wrapping_error() {
        let wrapped = anyhow::Error::from(WrappingError(sqlx::Error::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "connection reset",
        ))));
        assert!(
            wrapped.downcast_ref::<sqlx::Error>().is_none(),
            "the wrapper, not the sqlx error, is the outermost error"
        );

        let error = KeyValueStorageError::initialization_failed("migration failed", wrapped);
        assert!(
            matches!(error, KeyValueStorageError::NotAttempted(_)),
            "{error:?}"
        );
    }

    /// A database that cannot be opened or migrated at all fails immediately. Retrying it would
    /// spend the whole budget on an outcome that cannot change.
    #[test]
    fn permanent_initialization_failure_is_not_retried() {
        let error = KeyValueStorageError::initialization_failed(
            "migration failed",
            anyhow::anyhow!("no such file or directory"),
        );
        assert!(matches!(error, KeyValueStorageError::Other(_)), "{error:?}");
        assert!(!error.is_retryable(true));

        let error = KeyValueStorageError::initialization_failed(
            "migration failed",
            anyhow::Error::from(sqlx::Error::RowNotFound),
        );
        assert!(matches!(error, KeyValueStorageError::Other(_)), "{error:?}");
    }

    /// Stands in for `sqlx::migrate::MigrateError`: an error whose retryability is only visible in
    /// its source.
    #[derive(Debug)]
    struct WrappingError(sqlx::Error);

    impl std::fmt::Display for WrappingError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "while executing migrations")
        }
    }

    impl std::error::Error for WrappingError {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn conversion_to_string_keeps_the_message() {
        assert_eq!(
            String::from(KeyValueStorageError::Other("bad request".to_string())),
            "bad request"
        );
        assert!(
            String::from(KeyValueStorageError::NotAttempted(
                "pool timed out".to_string()
            ))
            .contains("pool timed out")
        );
        assert!(
            String::from(KeyValueStorageError::Transient(
                "connection reset".to_string()
            ))
            .contains("connection reset")
        );
    }
}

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

use std::collections::BTreeMap;
use std::fmt::{self, Debug, Display, Formatter};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use bytes::Bytes;
use desert_rust::{BinaryDeserializer, BinarySerializer};
use golem_common::model::agent::AgentMode;
use golem_common::model::{AgentFingerprint, OwnedAgentId, ShardEpoch};
use golem_common::serialization::{DecodeError, decode, serialize};
use golem_service_base::repo::{RepoError, is_transient_sqlx_error};
use uuid::Uuid;

pub mod memory;
pub mod multi_sqlite;
pub mod postgres;
pub mod sqlite;

/// Largest entry id accepted by every indexed storage backend, including signed SQL ids.
pub const MAX_INDEXED_ID: u64 = i64::MAX as u64;

/// The writer generation asserted by a write or trim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteFence {
    Unfenced,
    Epoch(ShardEpoch),
}

impl WriteFence {
    fn epoch(self) -> Option<ShardEpoch> {
        match self {
            Self::Unfenced => None,
            Self::Epoch(epoch) => Some(epoch),
        }
    }
}

/// The generation assertion and fence retention of an indexed deletion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteFence {
    Unfenced,
    Assert(ShardEpoch),
    RetainFence(ShardEpoch),
}

impl DeleteFence {
    fn parts(self) -> (Option<ShardEpoch>, bool) {
        match self {
            Self::Unfenced => (None, false),
            Self::Assert(epoch) => (Some(epoch), false),
            Self::RetainFence(epoch) => (Some(epoch), true),
        }
    }
}

/// The epoch change made by a successful claim, before optional absent-insert cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyEpochChange {
    Inserted,
    Raised,
    Unchanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEpochClaim {
    pub has_data: bool,
    pub change: KeyEpochChange,
}

/// A completed namespace-local claim. Only an inserted claim proves insertion provenance.
#[derive(Debug)]
pub struct EpochClaimToken {
    namespace: IndexedStorageNamespace,
    key: String,
    epoch: ShardEpoch,
    provenance: EpochClaimProvenance,
}

#[derive(Debug)]
enum EpochClaimProvenance {
    Inserted,
    Existing,
}

impl EpochClaimToken {
    fn new(
        namespace: IndexedStorageNamespace,
        key: &str,
        epoch: ShardEpoch,
        inserted: bool,
    ) -> Self {
        Self {
            namespace,
            key: key.to_string(),
            epoch,
            provenance: if inserted {
                EpochClaimProvenance::Inserted
            } else {
                EpochClaimProvenance::Existing
            },
        }
    }

    pub fn namespace(&self) -> &IndexedStorageNamespace {
        &self.namespace
    }
    pub fn key(&self) -> &str {
        &self.key
    }
    pub fn epoch(&self) -> ShardEpoch {
        self.epoch
    }
    pub fn inserted(&self) -> bool {
        matches!(self.provenance, EpochClaimProvenance::Inserted)
    }

    fn is_bound_to(&self, id: &OwnedAgentId) -> bool {
        let claimed_id = match &self.namespace {
            IndexedStorageNamespace::OpLog { owned_agent_id, .. }
            | IndexedStorageNamespace::CompressedOpLog { owned_agent_id, .. }
            | IndexedStorageNamespace::BlobOplogManifest { owned_agent_id, .. }
            | IndexedStorageNamespace::SealedPresent { owned_agent_id, .. }
            | IndexedStorageNamespace::StagedOpLog { owned_agent_id, .. } => owned_agent_id,
        };
        claimed_id == id && self.key == id.storage_key()
    }

    /// Reconciles through the existing data read only when it supplies this agent's
    /// post-commit authority observation. An unresolved read grants no cleanup provenance.
    pub async fn reconcile_observed_read<T, E>(
        self,
        id: &OwnedAgentId,
        observation: &AgentObservationSink,
        read: impl std::future::Future<Output = Result<T, E>>,
    ) -> (Result<T, E>, Option<ReconciledEpochClaim>) {
        let bound = self.is_bound_to(id) && observation.first().is_none();
        let result = read.await;
        let reconciled = (bound && result.is_ok() && observation.first().is_some())
            .then_some(ReconciledEpochClaim { claim: self });
        (result, reconciled)
    }

    /// One whole-agent observation can reconcile all layer claims completed before it.
    pub async fn reconcile_batch_observed_read<T, E>(
        claims: Vec<Self>,
        id: &OwnedAgentId,
        observation: &AgentObservationSink,
        read: impl std::future::Future<Output = Result<T, E>>,
    ) -> (Result<T, E>, Vec<ReconciledEpochClaim>) {
        let bound =
            observation.first().is_none() && claims.iter().all(|claim| claim.is_bound_to(id));
        let result = read.await;
        let reconciled = if bound && result.is_ok() && observation.first().is_some() {
            claims
                .into_iter()
                .map(|claim| ReconciledEpochClaim { claim })
                .collect()
        } else {
            Vec::new()
        };
        (result, reconciled)
    }

    /// Consumes a completed claim in the bound post-commit reconcile read.
    /// The caller holds its lifecycle guard and validates the observation before exposing an owner.
    pub async fn last_id_observed<S: IndexedStorage + ?Sized>(
        self,
        storage: &LabelledEntityIndexedStorage<'_, S>,
        observation: &AgentObservationSink,
    ) -> Result<(Option<u64>, ReconciledEpochClaim), IndexedStorageError> {
        let last_id = storage
            .last_id_observed(self.namespace.clone(), &self.key, observation)
            .await?;
        Ok((last_id, ReconciledEpochClaim { claim: self }))
    }

    pub async fn exists_observed<S: IndexedStorage + ?Sized>(
        self,
        storage: &LabelledIndexedStorage<'_, S>,
        observation: &AgentObservationSink,
    ) -> Result<(bool, ReconciledEpochClaim), IndexedStorageError> {
        let exists = storage
            .exists_observed(self.namespace.clone(), &self.key, observation)
            .await?;
        Ok((exists, ReconciledEpochClaim { claim: self }))
    }
}

/// Bound insertion provenance retained only after a successful post-commit reconcile read.
/// This is not proof of absence: cleanup must atomically recheck the exact epoch and whole agent.
#[derive(Debug)]
pub struct ReconciledEpochClaim {
    claim: EpochClaimToken,
}

impl ReconciledEpochClaim {
    pub fn namespace(&self) -> &IndexedStorageNamespace {
        self.claim.namespace()
    }

    pub fn key(&self) -> &str {
        self.claim.key()
    }

    pub fn epoch(&self) -> ShardEpoch {
        self.claim.epoch()
    }

    pub fn inserted(&self) -> bool {
        self.claim.inserted()
    }
}

/// Typed error for [`IndexedStorage`] operations.
///
/// `Transient` errors are safe to retry. `Indeterminate` errors can only be retried by callers
/// that reconcile a possibly committed write. `Conflict` and `Other` errors are not retriable.
#[derive(Debug, Clone)]
pub enum IndexedStorageError {
    /// The operation did not take effect, or is idempotent, so the caller may retry it.
    Transient(String),
    /// A write may have taken effect, so a retry must reconcile the stored value on conflict.
    Indeterminate(String),
    /// The requested index already exists.
    Conflict(String),
    /// A scan resume token is not valid for this backend.
    InvalidResume(String),
    /// Permanent error — data issue or schema error. Caller should not retry.
    Other(String),
    /// The write was refused because the epoch it asserted is not the one recorded for the key.
    Fenced {
        key: String,
        expected: ShardEpoch,
        actual: Option<ShardEpoch>,
    },
}

impl IndexedStorageError {
    /// Classifies failures that happen while a lazily-created backend is opened or migrated.
    /// The indexed operation has not started yet, so a transient cause is safe to retry.
    pub fn initialization_failed(context: &str, error: anyhow::Error) -> Self {
        let transient = error
            .chain()
            .filter_map(|cause| cause.downcast_ref::<sqlx::Error>())
            .any(is_transient_sqlx_error);
        let message = format!("{context}: {error:#}");
        if transient {
            Self::Transient(message)
        } else {
            Self::Other(message)
        }
    }

    pub fn is_retriable(&self) -> bool {
        matches!(self, IndexedStorageError::Transient(_))
    }
}

impl Display for IndexedStorageError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            IndexedStorageError::Transient(msg) => write!(f, "Transient storage error: {msg}"),
            IndexedStorageError::Indeterminate(msg) => {
                write!(f, "Indeterminate storage error: {msg}")
            }
            IndexedStorageError::Conflict(msg) => write!(f, "Storage conflict: {msg}"),
            IndexedStorageError::InvalidResume(msg) => write!(f, "Invalid scan resume: {msg}"),
            IndexedStorageError::Other(msg) => write!(f, "Storage error: {msg}"),
            IndexedStorageError::Fenced {
                key,
                expected,
                actual,
            } => match actual {
                Some(actual) => write!(
                    f,
                    "Write fenced for key {key}: asserted epoch {expected}, \
                     the stored epoch is {actual}"
                ),
                None => write!(
                    f,
                    "Write fenced for key {key}: asserted epoch {expected}, \
                     but no epoch is stored for it"
                ),
            },
        }
    }
}

impl std::error::Error for IndexedStorageError {}

impl From<String> for IndexedStorageError {
    fn from(s: String) -> Self {
        IndexedStorageError::Other(s)
    }
}

/// Carries a fence rejection out of a transaction closure.
#[derive(Debug)]
pub(crate) enum FencedTxError {
    Repo(RepoError),
    Fenced {
        key: String,
        expected: ShardEpoch,
        actual: Option<ShardEpoch>,
    },
    /// A stored value the schema should have made impossible - a negative epoch, say. Not a fence:
    /// nobody took the key over, the row itself cannot be trusted.
    Corrupt(String),
}

impl From<RepoError> for FencedTxError {
    fn from(err: RepoError) -> Self {
        FencedTxError::Repo(err)
    }
}

impl FencedTxError {
    pub(crate) fn check_record(
        key: &str,
        expected: ShardEpoch,
        stored: Option<i64>,
        negative_epoch_message: fn(i64, &str) -> String,
    ) -> Result<(), FencedTxError> {
        let actual = stored
            .map(|epoch| {
                u64::try_from(epoch)
                    .map(ShardEpoch)
                    .map_err(|_| FencedTxError::Corrupt(negative_epoch_message(epoch, key)))
            })
            .transpose()?;
        if actual != Some(expected) {
            return Err(FencedTxError::Fenced {
                key: key.to_string(),
                expected,
                actual,
            });
        }
        Ok(())
    }

    /// `classify` is the backend's own `RepoError` classifier.
    pub(crate) fn into_indexed_storage_error(
        self,
        classify: fn(RepoError) -> IndexedStorageError,
    ) -> IndexedStorageError {
        match self {
            FencedTxError::Repo(err) => classify(err),
            FencedTxError::Fenced {
                key,
                expected,
                actual,
            } => IndexedStorageError::Fenced {
                key,
                expected,
                actual,
            },
            FencedTxError::Corrupt(msg) => IndexedStorageError::Other(msg),
        }
    }
}

/// Where a [`IndexedStorage::scan_stable`] walk left off. Only the backend that produced it can
/// read it; a caller passes it back unchanged.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "camelCase")]
pub enum ScanResume {
    /// The last position reached in the backend's walk order: usually the last key handed back,
    /// but the multi-SQLite backend names the last file it finished.
    Marker(String),
    /// The iteration cursor of a backend with no key order to seek in.
    Cursor(u64),
}

impl ScanResume {
    /// The marker this token carries, or an error if `backend` was handed a token it did not
    /// produce.
    pub fn into_marker(self, backend: &str) -> Result<String, IndexedStorageError> {
        match self {
            ScanResume::Marker(marker) if marker.contains('\0') => Err(
                IndexedStorageError::InvalidResume(format!("{backend} marker contains NUL")),
            ),
            ScanResume::Marker(marker) => Ok(marker),
            ScanResume::Cursor(_) => Err(Self::foreign(backend)),
        }
    }

    /// The cursor this token carries, or an error if `backend` was handed a token it did not
    /// produce.
    pub fn into_cursor(self, backend: &str) -> Result<u64, IndexedStorageError> {
        match self {
            ScanResume::Cursor(cursor) => Ok(cursor),
            ScanResume::Marker(_) => Err(Self::foreign(backend)),
        }
    }

    fn foreign(backend: &str) -> IndexedStorageError {
        IndexedStorageError::InvalidResume(format!(
            "{backend} indexed storage was handed a resume token it did not produce"
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StableScanKeyBounds {
    lower: String,
    inclusive: bool,
    upper: Option<String>,
}

fn stable_scan_key_bounds(
    prefix: Option<&str>,
    resume: Option<ScanResume>,
    backend: &str,
) -> Result<StableScanKeyBounds, IndexedStorageError> {
    let prefix = prefix.unwrap_or_default();
    let marker = resume
        .map(|resume| resume.into_marker(backend))
        .transpose()?
        .unwrap_or_default();
    let inclusive = prefix > marker.as_str();

    Ok(StableScanKeyBounds {
        lower: if inclusive {
            prefix.to_string()
        } else {
            marker
        },
        inclusive,
        upper: scan_prefix_upper_bound(prefix),
    })
}

fn scan_prefix_upper_bound(prefix: &str) -> Option<String> {
    for (index, ch) in prefix.char_indices().rev() {
        if ch == char::MAX {
            continue;
        }

        let mut next = ch as u32 + 1;
        if next == 0xD800 {
            next = 0xE000;
        }

        let mut upper = prefix[..index].to_string();
        upper.push(char::from_u32(next).expect("successor must be a valid Unicode scalar"));
        return Some(upper);
    }

    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, desert_rust::BinaryCodec)]
pub struct SealMarker {
    pub generation: Uuid,
    pub fingerprint: AgentFingerprint,
}

impl SealMarker {
    fn fresh(fingerprint: AgentFingerprint) -> Self {
        Self {
            generation: Uuid::new_v4(),
            fingerprint,
        }
    }

    fn encode(self) -> Result<Vec<u8>, String> {
        serialize(&self)
    }

    fn decode(value: &[u8]) -> Result<Self, String> {
        let marker: Self =
            decode(value).map_err(|error| format!("Invalid indexed seal marker: {error}"))?;
        if marker.encode()? != value {
            return Err("Invalid indexed seal marker encoding".into());
        }
        Ok(marker)
    }

    fn replacement(
        self,
        fingerprint: AgentFingerprint,
        superseded: Option<Self>,
    ) -> Result<Option<Self>, String> {
        if self.fingerprint == fingerprint {
            Ok(None)
        } else if superseded == Some(self) {
            Ok(Some(Self::fresh(fingerprint)))
        } else {
            Err("Indexed seal marker fingerprint mismatch".into())
        }
    }
}

/// One read-only snapshot of agent-wide data presence and both seal markers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentDataObservation {
    pub has_data: bool,
    pub durable_marker: Option<SealMarker>,
    pub ephemeral_marker: Option<SealMarker>,
}

/// Retains the first snapshot and permanently latches any intervening difference.
#[derive(Debug, Default)]
pub struct AgentObservationSink {
    state: Mutex<(Option<AgentDataObservation>, bool)>,
}

impl AgentObservationSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn first(&self) -> Option<AgentDataObservation> {
        self.state.lock().unwrap().0
    }

    pub fn is_stable(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.0.is_some() && !state.1
    }

    pub fn observe(&self, observation: AgentDataObservation) {
        let mut state = self.state.lock().unwrap();
        match state.0 {
            Some(first) => state.1 |= first != observation,
            None => state.0 = Some(observation),
        }
    }
}

impl AgentDataObservation {
    fn from_raw(
        has_data: bool,
        durable: Option<Vec<u8>>,
        ephemeral: Option<Vec<u8>>,
    ) -> Result<Self, IndexedStorageError> {
        Ok(Self {
            has_data,
            durable_marker: durable
                .as_deref()
                .map(SealMarker::decode)
                .transpose()
                .map_err(IndexedStorageError::Other)?,
            ephemeral_marker: ephemeral
                .as_deref()
                .map(SealMarker::decode)
                .transpose()
                .map_err(IndexedStorageError::Other)?,
        })
    }
}

#[derive(Clone, Copy)]
enum ObservedRead {
    Exists,
    Length,
    Range(u64, u64),
    First,
    Last,
    LastId,
    Closest(u64),
}

/// The scope of epoch validation and data presence for an epoch claim.
#[derive(Debug, Clone, Copy)]
pub enum KeyEpochScope<'a> {
    Namespaces(&'a [IndexedStorageNamespace]),
    Agent,
}

/// The indexed part of a seal record, with the configured compressed levels needed on unseal.
#[derive(Debug, Clone)]
pub struct AgentIndexedState {
    pub owned_agent_id: OwnedAgentId,
    pub agent_mode: AgentMode,
    pub compressed_layers: usize,
    pub manifests: BTreeMap<usize, Arc<[(u64, Bytes)]>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AgentIndexedRowKind {
    History,
    Manifest,
    SealMarker,
    Other,
}

fn indexed_rows_equal<T: Ord>(
    actual: impl IntoIterator<Item = T>,
    expected: impl IntoIterator<Item = T>,
) -> bool {
    let mut actual: Vec<_> = actual.into_iter().collect();
    let mut expected: Vec<_> = expected.into_iter().collect();
    actual.sort();
    expected.sort();
    actual == expected
}

fn present_unseal_result(exact_rows: bool, exact_epochs: bool) -> UnsealAgentResult {
    if exact_rows && exact_epochs {
        UnsealAgentResult::Unsealed
    } else {
        UnsealAgentResult::AlreadyPresent
    }
}

impl AgentIndexedState {
    fn classify_sql_namespace(
        &self,
        name: &str,
        configured_namespaces: &[String],
    ) -> AgentIndexedRowKind {
        // SQL queries restrict rows to this list. Configured levels are contiguous,
        // so the list length bounds every configured compressed and manifest level.
        self.classify_namespace(name, 0..configured_namespaces.len(), indexed_namespace_name)
    }

    fn classify_namespace(
        &self,
        name: &str,
        levels: impl IntoIterator<Item = usize> + Clone,
        encode: impl Fn(IndexedStorageNamespace) -> String,
    ) -> AgentIndexedRowKind {
        for agent_mode in [AgentMode::Durable, AgentMode::Ephemeral] {
            let state = Self {
                owned_agent_id: self.owned_agent_id.clone(),
                agent_mode,
                compressed_layers: self.compressed_layers,
                manifests: BTreeMap::new(),
            };
            if name == encode(state.marker_namespace()) {
                return AgentIndexedRowKind::SealMarker;
            }
            if name == encode(state.primary_namespace()) {
                return AgentIndexedRowKind::History;
            }
            for level in levels.clone() {
                if name
                    == encode(IndexedStorageNamespace::CompressedOpLog {
                        owned_agent_id: self.owned_agent_id.clone(),
                        agent_mode,
                        level,
                    })
                {
                    return AgentIndexedRowKind::History;
                }
                if name == encode(state.manifest_namespace(level)) {
                    return AgentIndexedRowKind::Manifest;
                }
            }
        }
        AgentIndexedRowKind::Other
    }

    fn matching_restoration_marker(
        &self,
        namespace: &str,
        id: u64,
        value: &[u8],
        fingerprint: AgentFingerprint,
        encode: impl Fn(IndexedStorageNamespace) -> String,
    ) -> Result<Option<SealMarker>, String> {
        if self.classify_namespace(namespace, std::iter::empty(), &encode)
            == AgentIndexedRowKind::SealMarker
        {
            let marker = SealMarker::decode(value)?;
            if namespace == encode(self.marker_namespace())
                && id == 0
                && marker.fingerprint == fingerprint
            {
                return Ok(Some(marker));
            }
        }
        Ok(None)
    }

    pub fn primary_namespace(&self) -> IndexedStorageNamespace {
        IndexedStorageNamespace::OpLog {
            owned_agent_id: self.owned_agent_id.clone(),
            agent_mode: self.agent_mode,
        }
    }

    pub fn marker_namespace(&self) -> IndexedStorageNamespace {
        IndexedStorageNamespace::SealedPresent {
            owned_agent_id: self.owned_agent_id.clone(),
            agent_mode: self.agent_mode,
        }
    }

    pub fn manifest_namespace(&self, level: usize) -> IndexedStorageNamespace {
        IndexedStorageNamespace::BlobOplogManifest {
            owned_agent_id: self.owned_agent_id.clone(),
            agent_mode: self.agent_mode,
            level,
        }
    }

    pub fn fence_namespace(&self) -> IndexedStorageNamespace {
        match self.agent_mode {
            AgentMode::Durable => self.primary_namespace(),
            AgentMode::Ephemeral if self.compressed_layers > 0 => {
                IndexedStorageNamespace::CompressedOpLog {
                    owned_agent_id: self.owned_agent_id.clone(),
                    agent_mode: self.agent_mode,
                    level: 1,
                }
            }
            AgentMode::Ephemeral => self.manifest_namespace(0),
        }
    }

    pub fn epoch_namespaces(&self) -> Vec<IndexedStorageNamespace> {
        let mut namespaces: Vec<_> = std::iter::once(self.primary_namespace())
            .chain((1..=self.compressed_layers).map(|level| {
                IndexedStorageNamespace::CompressedOpLog {
                    owned_agent_id: self.owned_agent_id.clone(),
                    agent_mode: self.agent_mode,
                    level,
                }
            }))
            .chain(
                self.manifests
                    .keys()
                    .map(|level| self.manifest_namespace(*level)),
            )
            .collect();
        let fence = self.fence_namespace();
        if !namespaces.contains(&fence) {
            namespaces.push(fence);
        }
        namespaces
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseAgentResult {
    Released,
    NotReleased,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsealAgentResult {
    Unsealed,
    AlreadyPresent,
    Expired,
}

/// Generic indexed storage interface
///
/// The storage holds indexes identified by keys. Each index is a sequence of entries,
/// where each entry has a numeric identifier and an arbitrary binary payload. The numeric
/// identifiers are unique and monotonically increasing within each index, but not necessarily
/// contiguous.
///
/// Keys portable across all backends use [`OwnedAgentId::storage_key`]:
/// `{environment-uuid}/{agent-uuid}`, with canonical lowercase, hyphenated UUIDs.
/// Staged indexes use `{environment-uuid}/{stage-uuid}` independently of the namespace owner.
/// Postgres requires this canonical format and returns
/// [`IndexedStorageError::Other`] for other keys; other backends may accept arbitrary strings.
/// This restriction applies to index keys, not literal scan prefixes or marker bounds.
///
/// Indexed data in any namespace is the agent's authority; bare epoch rows
/// are fences, not presence. Atomic release hands authority to a verified blob seal record;
/// unseal restores it with a new marker generation. Readers compare whole-agent observations
/// around reads to detect release/unseal ABA. Resident appends keep their exact-epoch fence.
/// PostgreSQL serializes whole-agent transitions and unfenced mutations with a per-agent
/// transaction advisory lock; fenced writers retain their epoch-row lock. SQLite serializes
/// writers and memory uses one state lock. Redis and multi-SQLite do not support release.
#[async_trait]
pub trait IndexedStorage: Debug + Sync {
    /// Whether whole-agent transitions are atomic on this backend. Callers skip seal otherwise.
    fn supports_release(&self) -> bool;

    /// Atomically observes data presence and both mode markers, without writes.
    /// The presence lookup covers all namespaces and modes for the agent's key.
    /// Independent stage keys do not contribute to their target agent's presence.
    /// Any data row is presence, including a seal marker; bare epoch rows are not presence.
    /// Malformed marker payloads and backends without release support return an error.
    async fn observe_agent(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        owned_agent_id: &OwnedAgentId,
    ) -> Result<AgentDataObservation, IndexedStorageError>;

    /// Inserts the marker while atomically checking the agent's fence key at exactly `epoch`.
    /// The first mark stores a fresh generation; same-fingerprint marks preserve it.
    /// A different fingerprint requires the exact marker proved stale by readable Create identity.
    async fn mark_sealed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        state: &AgentIndexedState,
        epoch: ShardEpoch,
        fingerprint: AgentFingerprint,
        superseded_marker: Option<SealMarker>,
    ) -> Result<(), IndexedStorageError>;

    /// Removes all indexed data and epochs at the agent's key in both modes in one step.
    /// Independent stage keys are outside this scope.
    /// The fence must equal `epoch`, every other epoch must be at most it, primary/compressed
    /// entries must be empty, and the complete manifests must equal `state.manifests`.
    /// A state mismatch returns `NotReleased`; an epoch mismatch returns `Fenced`. Neither mutates.
    /// A retry after a successful release returns `Released` when no data or epochs remain.
    async fn release_agent(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        state: &AgentIndexedState,
        epoch: ShardEpoch,
    ) -> Result<ReleaseAgentResult, IndexedStorageError>;

    /// Deletes all data and epochs for the exact agent key across modes and namespaces.
    /// An asserted epoch requires an exact owning fence and no higher epoch anywhere.
    /// Missing fences refuse even on empty retries. Retention keeps only the asserted fence.
    /// Unfenced deletion is unconditional and removes the fence.
    async fn delete_agent(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        state: &AgentIndexedState,
        fence: DeleteFence,
    ) -> Result<(), IndexedStorageError>;

    /// Restores manifests, the primary presence marker, seal marker and epochs atomically.
    /// Any data row is presence; epoch rows alone are fences and may be raised. A higher epoch
    /// or an epoch below `record_epoch` returns `Fenced`, without mutation. The server checks
    /// `valid_until` in the epoch insertion statement, under a short statement timeout.
    /// A restoration stores the fingerprint and a fresh marker generation. An exact committed
    /// retry, including the fingerprint, returns `Unsealed` without writes and preserves that
    /// generation, even after the deadline.
    async fn unseal_agent(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        state: &AgentIndexedState,
        epoch: ShardEpoch,
        record_epoch: ShardEpoch,
        valid_until: SystemTime,
        fingerprint: AgentFingerprint,
    ) -> Result<UnsealAgentResult, IndexedStorageError>;

    /// Removes only this epoch row, conditional on its epoch and no data anywhere for the agent.
    async fn remove_key_epoch_if_empty(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        epoch: ShardEpoch,
    ) -> Result<bool, IndexedStorageError>;

    /// Gets the number of available replicas in the storage cluster
    async fn number_of_replicas(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
    ) -> Result<u8, IndexedStorageError>;

    /// Wait until all write operations are propagated to at least the given number of replicas,
    /// or the maximum `number_of_replicas` if it is smaller.
    async fn wait_for_replicas(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        replicas: u8,
        timeout: Duration,
    ) -> Result<u8, IndexedStorageError>;

    /// Checks if a key exists, including an empty key retained by `drop_prefix`.
    async fn exists(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<bool, IndexedStorageError>;

    /// Reads data and whole-agent authority from the same snapshot, including empty results.
    async fn exists_observed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<bool, IndexedStorageError>;

    async fn read_observed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        start_id: u64,
        end_id: u64,
        observation: &AgentObservationSink,
    ) -> Result<Vec<(u64, Vec<u8>)>, IndexedStorageError>;

    async fn first_observed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError>;

    async fn last_observed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError>;

    async fn last_id_observed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<Option<u64>, IndexedStorageError>;

    async fn closest_observed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        id: u64,
        observation: &AgentObservationSink,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError>;

    /// Completes a namespace-local monotonic claim without asserting agent presence.
    async fn claim_key_epoch(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        epoch: ShardEpoch,
    ) -> Result<EpochClaimToken, IndexedStorageError>;

    /// Pages the keys of a namespace so that the caller can delete the keys it was handed without
    /// the walk skipping any.
    ///
    /// `prefix` is a literal, case-sensitive UTF-8 prefix. `resume` is `None` for the first page,
    /// then whatever the previous call returned; the returned token is `None` once the walk is
    /// done. A backend that pages in key order only learns that from a short page, so it may take
    /// one extra, empty call. A key present for the whole walk is returned at least once; a key the
    /// caller deletes may or may not be.
    async fn scan_stable(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageMetaNamespace,
        prefix: Option<&str>,
        resume: Option<ScanResume>,
        count: u64,
    ) -> Result<(Option<ScanResume>, Vec<String>), IndexedStorageError>;

    /// Appends an entry to the given key with the given id. `fence` is checked as in
    /// [`Self::append_many`].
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
    ) -> Result<(), IndexedStorageError>;

    /// Appends multiple entries to the given key with the given ids, all or nothing.
    async fn append_many(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: &IndexedStorageNamespace,
        key: &str,
        pairs: Arc<[(u64, Bytes)]>,
        fence: WriteFence,
    ) -> Result<(), IndexedStorageError>;

    /// Atomically moves a stopped source index to a previously absent target index. The source
    /// must contain exactly ids 1..=expected_last_id. On release-capable backends, when
    /// `fence` is `Epoch`, the target epoch must equal it and no target data may
    /// exist in any namespace. `Unfenced` retains the generic target-index absence check.
    /// The move never claims an epoch. Redis and multi-SQLite ignore `fence`.
    /// Returns false without mutation if the target exists.
    /// An indeterminate result must be reconciled against the target, not blindly retried.
    async fn move_if_absent(
        &self,
        _svc_name: &'static str,
        _api_name: &'static str,
        _source_namespace: IndexedStorageNamespace,
        _source_key: &str,
        _target_namespace: IndexedStorageNamespace,
        _target_key: &str,
        _expected_last_id: u64,
        _fence: WriteFence,
    ) -> Result<bool, IndexedStorageError> {
        Err(IndexedStorageError::Other(
            "atomic index moves are unsupported".to_string(),
        ))
    }

    /// Gets the number of entries in the index of the given key
    async fn length(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<u64, IndexedStorageError>;

    /// Counts entries and reads whole-agent authority in the same storage statement.
    async fn length_observed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<u64, IndexedStorageError>;

    /// Deletes the index and its key existence, allowing the name to be reused.
    async fn delete(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<(), IndexedStorageError>;

    /// Reads a closed range of entries from the index of the given key
    async fn read(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        start_id: u64,
        end_id: u64,
    ) -> Result<Vec<(u64, Vec<u8>)>, IndexedStorageError>;

    /// Gets the first entry in the index of the given key
    async fn first(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError>;

    /// Gets the last entry in the index of the given key
    async fn last(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError>;

    /// Gets the id of the last entry in the index of the given key, without reading its payload,
    /// which can be arbitrarily large.
    async fn last_id(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<Option<u64>, IndexedStorageError>;

    /// Gets the entry with the closest id to the given id in the index of the given key,
    /// in a way that `id` is less or equal to the id of the returned entry.
    async fn closest(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        id: u64,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError>;

    /// Deletes the entry with the closest id to the given id in the index of the given key,
    /// in a way that `last_dropped_id` is greater to the id of the deleted entries.
    /// Primary oplog keys remain present even when every entry is removed, preserving the creation
    /// fence. Archive level keys (compressed chunks and blob manifests) are removed atomically
    /// when trimming leaves them empty, so a later retry may append the same final chunk id; their
    /// epoch record stays. Missing keys stay missing.
    ///
    /// Fenced on the writer generation as an append is, checked in the same atomic step as the
    /// trim: refused with [`IndexedStorageError::Fenced`], removing nothing, when `fence`
    /// is `Epoch` and is not exactly the generation recorded for the key (an absent record refuses
    /// too). `Unfenced` trims unconditionally.
    async fn drop_prefix(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        last_dropped_id: u64,
        fence: WriteFence,
    ) -> Result<(), IndexedStorageError>;

    /// Deletes the given key only if it holds no entries, keeping the writer generation recorded
    /// for it. Answers `true` when the key held no entries and is now gone, `false` when it still
    /// holds entries and was left alone. The epoch is checked in the same atomic step as the emptiness
    /// test: refused with [`IndexedStorageError::Fenced`], deleting nothing, when `fence`
    /// is `Epoch` and is not exactly the recorded generation (an absent record refuses too).
    ///
    /// For a writer that trimmed a key empty and must keep writing it later: [`Self::delete`]
    /// could remove entries a newer writer has added since the trim, and
    /// [`Self::delete_with_epoch`] would also remove the record, refusing the writer's own next
    /// append.
    async fn delete_empty_with_epoch(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        fence: WriteFence,
    ) -> Result<bool, IndexedStorageError>;

    /// Records the writer generation for the given key. A monotonic compare-and-set - accepted when
    /// `epoch` is at least the stored one, and refused with [`IndexedStorageError::Fenced`]
    /// otherwise. Inserts the record if the key has none. On backends with [`Self::supports_release`],
    /// returns data presence across the claimed namespace and the scope's namespaces, checked
    /// atomically with the claim. Epoch rows do not
    /// count as presence. Reports whether the claim inserted, raised or left the epoch unchanged.
    /// When `remove_if_absent` is set, an absent claim removes only an epoch inserted by this
    /// call, in the same transaction. Existing fences survive, including those raised by this call.
    /// Agent scope checks all agent epochs before mutation and observes data in all namespaces
    /// and modes. Independent stage keys and epoch rows do not count as data.
    /// Backends without release support retain their namespace-local claim behavior, ignore
    /// these two lifecycle options, and must not be used to open a sealed agent.
    async fn set_key_epoch(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        epoch: ShardEpoch,
        scope: KeyEpochScope<'_>,
        remove_if_absent: bool,
    ) -> Result<KeyEpochClaim, IndexedStorageError>;

    /// Deletes the index of the given key, as [`Self::delete`] does, together with the writer
    /// generation recorded for it, in one step. `RetainFence` keeps the asserted
    /// epoch instead and removes the seal marker in that same transaction. This is deletion's
    /// fence against a former owner's unseal until tombstone collection removes it.
    async fn delete_with_epoch(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        fence: DeleteFence,
    ) -> Result<(), IndexedStorageError>;
}

pub trait IndexedStorageLabelledApi<T: IndexedStorage + ?Sized> {
    fn with(&self, svc_name: &'static str, api_name: &'static str)
    -> LabelledIndexedStorage<'_, T>;

    fn with_entity(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
    ) -> LabelledEntityIndexedStorage<'_, T>;
}

impl<T: ?Sized + IndexedStorage> IndexedStorageLabelledApi<T> for T {
    fn with(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
    ) -> LabelledIndexedStorage<'_, T> {
        LabelledIndexedStorage::new(svc_name, api_name, self)
    }
    fn with_entity(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
    ) -> LabelledEntityIndexedStorage<'_, T> {
        LabelledEntityIndexedStorage::new(svc_name, api_name, entity_name, self)
    }
}

pub struct LabelledIndexedStorage<'a, S: IndexedStorage + ?Sized> {
    svc_name: &'static str,
    api_name: &'static str,
    storage: &'a S,
}

impl<'a, S: ?Sized + IndexedStorage> LabelledIndexedStorage<'a, S> {
    fn record(&self, operation: &'static str) {
        golem_service_base::metrics::storage::record_logical_operation(
            "indexed",
            operation,
            self.svc_name,
            self.api_name,
            "",
        );
    }

    pub fn new(svc_name: &'static str, api_name: &'static str, storage: &'a S) -> Self {
        Self {
            svc_name,
            api_name,
            storage,
        }
    }

    pub async fn observe_agent(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> Result<AgentDataObservation, IndexedStorageError> {
        self.record("observe_agent");
        self.storage
            .observe_agent(self.svc_name, self.api_name, owned_agent_id)
            .await
    }

    pub async fn number_of_replicas(&self) -> Result<u8, IndexedStorageError> {
        self.record("number_of_replicas");
        self.storage
            .number_of_replicas(self.svc_name, self.api_name)
            .await
    }

    pub async fn wait_for_replicas(
        &self,
        replicas: u8,
        timeout: Duration,
    ) -> Result<u8, IndexedStorageError> {
        self.record("wait_for_replicas");
        self.storage
            .wait_for_replicas(self.svc_name, self.api_name, replicas, timeout)
            .await
    }

    pub async fn exists(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<bool, IndexedStorageError> {
        self.record("exists");
        self.storage
            .exists(self.svc_name, self.api_name, namespace, key)
            .await
    }

    pub async fn exists_observed(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<bool, IndexedStorageError> {
        self.record("exists");
        self.storage
            .exists_observed(self.svc_name, self.api_name, namespace, key, observation)
            .await
    }

    pub async fn claim_key_epoch(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        epoch: ShardEpoch,
    ) -> Result<EpochClaimToken, IndexedStorageError> {
        self.record("claim_key_epoch");
        self.storage
            .claim_key_epoch(self.svc_name, self.api_name, namespace, key, epoch)
            .await
    }

    pub async fn move_if_absent(
        &self,
        source_namespace: IndexedStorageNamespace,
        source_key: &str,
        target_namespace: IndexedStorageNamespace,
        target_key: &str,
        expected_last_id: u64,
        fence: WriteFence,
    ) -> Result<bool, IndexedStorageError> {
        self.record("move_if_absent");
        self.storage
            .move_if_absent(
                self.svc_name,
                self.api_name,
                source_namespace,
                source_key,
                target_namespace,
                target_key,
                expected_last_id,
                fence,
            )
            .await
    }

    pub async fn scan_stable(
        &self,
        namespace: IndexedStorageMetaNamespace,
        prefix: Option<&str>,
        resume: Option<ScanResume>,
        count: u64,
    ) -> Result<(Option<ScanResume>, Vec<String>), IndexedStorageError> {
        self.record("scan");
        self.storage
            .scan_stable(
                self.svc_name,
                self.api_name,
                namespace,
                prefix,
                resume,
                count,
            )
            .await
    }

    pub async fn length(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<u64, IndexedStorageError> {
        self.record("length");
        self.storage
            .length(self.svc_name, self.api_name, namespace, key)
            .await
    }

    pub async fn length_observed(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<u64, IndexedStorageError> {
        self.record("length");
        self.storage
            .length_observed(self.svc_name, self.api_name, namespace, key, observation)
            .await
    }

    pub async fn delete(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<(), IndexedStorageError> {
        self.record("delete");
        self.storage
            .delete(self.svc_name, self.api_name, namespace, key)
            .await
    }

    pub async fn delete_with_epoch(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        fence: DeleteFence,
    ) -> Result<(), IndexedStorageError> {
        self.record("delete");
        self.storage
            .delete_with_epoch(self.svc_name, self.api_name, namespace, key, fence)
            .await
    }

    pub async fn delete_empty_with_epoch(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        fence: WriteFence,
    ) -> Result<bool, IndexedStorageError> {
        self.record("delete");
        self.storage
            .delete_empty_with_epoch(self.svc_name, self.api_name, namespace, key, fence)
            .await
    }

    pub async fn drop_prefix(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        last_dropped_id: u64,
        fence: WriteFence,
    ) -> Result<(), IndexedStorageError> {
        self.record("drop_prefix");
        self.storage
            .drop_prefix(
                self.svc_name,
                self.api_name,
                namespace,
                key,
                last_dropped_id,
                fence,
            )
            .await
    }
}

pub struct LabelledEntityIndexedStorage<'a, S: IndexedStorage + ?Sized> {
    svc_name: &'static str,
    api_name: &'static str,
    entity_name: &'static str,
    storage: &'a S,
}

impl<'a, S: ?Sized + IndexedStorage> LabelledEntityIndexedStorage<'a, S> {
    pub async fn read_raw_observed(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        start: u64,
        end: u64,
        observation: &AgentObservationSink,
    ) -> Result<Vec<(u64, Vec<u8>)>, IndexedStorageError> {
        self.record("read");
        self.storage
            .read_observed(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
                start,
                end,
                observation,
            )
            .await
    }

    pub async fn read_try_decode_observed<V: BinaryDeserializer>(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        start: u64,
        end: u64,
        observation: &AgentObservationSink,
    ) -> Result<Vec<(u64, Result<V, DecodeError>)>, IndexedStorageError> {
        Ok(self
            .read_raw_observed(namespace, key, start, end, observation)
            .await?
            .into_iter()
            .map(|(id, bytes)| (id, decode(&bytes)))
            .collect())
    }

    pub async fn read_observed<V: BinaryDeserializer>(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        start: u64,
        end: u64,
        observation: &AgentObservationSink,
    ) -> Result<Vec<(u64, V)>, IndexedStorageError> {
        self.read_try_decode_observed(namespace, key, start, end, observation)
            .await?
            .into_iter()
            .map(|(id, value)| Self::expect_decoded(key, id, value).map(|value| (id, value)))
            .collect()
    }

    pub async fn first_raw_observed(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        self.record("first");
        self.storage
            .first_observed(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
                observation,
            )
            .await
    }

    pub async fn first_try_decode_observed<V: BinaryDeserializer>(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<Option<(u64, Result<V, DecodeError>)>, IndexedStorageError> {
        Ok(self
            .first_raw_observed(namespace, key, observation)
            .await?
            .map(|(id, bytes)| (id, decode(&bytes))))
    }

    pub async fn first_observed<V: BinaryDeserializer>(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<Option<(u64, V)>, IndexedStorageError> {
        self.first_try_decode_observed(namespace, key, observation)
            .await?
            .map(|(id, value)| Self::expect_decoded(key, id, value).map(|value| (id, value)))
            .transpose()
    }

    pub async fn first_id_observed(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<Option<u64>, IndexedStorageError> {
        Ok(self
            .first_raw_observed(namespace, key, observation)
            .await?
            .map(|(id, _)| id))
    }

    pub async fn last_raw_observed(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        self.record("last");
        self.storage
            .last_observed(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
                observation,
            )
            .await
    }

    pub async fn last_try_decode_observed<V: BinaryDeserializer>(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<Option<(u64, Result<V, DecodeError>)>, IndexedStorageError> {
        Ok(self
            .last_raw_observed(namespace, key, observation)
            .await?
            .map(|(id, bytes)| (id, decode(&bytes))))
    }

    pub async fn last_observed<V: BinaryDeserializer>(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<Option<(u64, V)>, IndexedStorageError> {
        self.last_try_decode_observed(namespace, key, observation)
            .await?
            .map(|(id, value)| Self::expect_decoded(key, id, value).map(|value| (id, value)))
            .transpose()
    }

    pub async fn last_id_observed(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<Option<u64>, IndexedStorageError> {
        self.record("last");
        self.storage
            .last_id_observed(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
                observation,
            )
            .await
    }

    pub async fn closest_raw_observed(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        id: u64,
        observation: &AgentObservationSink,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        self.record("closest");
        self.storage
            .closest_observed(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
                id,
                observation,
            )
            .await
    }

    pub async fn closest_try_decode_observed<V: BinaryDeserializer>(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        id: u64,
        observation: &AgentObservationSink,
    ) -> Result<Option<(u64, Result<V, DecodeError>)>, IndexedStorageError> {
        Ok(self
            .closest_raw_observed(namespace, key, id, observation)
            .await?
            .map(|(id, bytes)| (id, decode(&bytes))))
    }

    pub async fn closest_observed<V: BinaryDeserializer>(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        id: u64,
        observation: &AgentObservationSink,
    ) -> Result<Option<(u64, V)>, IndexedStorageError> {
        self.closest_try_decode_observed(namespace, key, id, observation)
            .await?
            .map(|(id, value)| Self::expect_decoded(key, id, value).map(|value| (id, value)))
            .transpose()
    }

    pub async fn closest_id_observed(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        id: u64,
        observation: &AgentObservationSink,
    ) -> Result<Option<u64>, IndexedStorageError> {
        Ok(self
            .closest_raw_observed(namespace, key, id, observation)
            .await?
            .map(|(id, _)| id))
    }

    fn record(&self, operation: &'static str) {
        golem_service_base::metrics::storage::record_logical_operation(
            "indexed",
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

    /// Appends an entry to the given key with the given id, serializing the value first
    pub async fn append<V: BinarySerializer>(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        id: u64,
        value: &V,
        fence: WriteFence,
    ) -> Result<(), IndexedStorageError> {
        self.record("append");
        self.storage
            .append(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
                id,
                serialize(value).map_err(IndexedStorageError::Other)?,
                fence,
            )
            .await
    }

    /// Appends an entry to the given key with the given id
    pub async fn append_raw(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        id: u64,
        value: Vec<u8>,
        fence: WriteFence,
    ) -> Result<(), IndexedStorageError> {
        self.record("append");
        self.storage
            .append(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
                id,
                value,
                fence,
            )
            .await
    }

    /// Appends multiple entries to the given key with the given id.
    /// Returns the total number of bytes written to storage.
    pub async fn append_many<V: BinarySerializer>(
        &self,
        namespace: &IndexedStorageNamespace,
        key: &str,
        pairs: &[(u64, &V)],
        fence: WriteFence,
    ) -> Result<u64, IndexedStorageError> {
        let mut serialized_pairs = Vec::with_capacity(pairs.len());
        let mut total_bytes = 0u64;
        for (id, value) in pairs {
            let bytes = serialize(value).map_err(IndexedStorageError::Other)?;
            total_bytes += bytes.len() as u64;
            serialized_pairs.push((*id, Bytes::from(bytes)));
        }
        self.append_many_raw(namespace, key, serialized_pairs.into(), fence)
            .await?;
        Ok(total_bytes)
    }

    /// Appends an already serialized batch without repeating serialization in a retry loop.
    pub async fn append_many_raw(
        &self,
        namespace: &IndexedStorageNamespace,
        key: &str,
        pairs: Arc<[(u64, Bytes)]>,
        fence: WriteFence,
    ) -> Result<(), IndexedStorageError> {
        self.record("append_many");
        self.storage
            .append_many(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
                pairs,
                fence,
            )
            .await
    }

    /// Reads a closed range of entries from the index of the given key, deserializing each entry
    pub async fn read<V: BinaryDeserializer>(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        start_id: u64,
        end_id: u64,
    ) -> Result<Vec<(u64, V)>, IndexedStorageError> {
        self.read_try_decode(namespace, key, start_id, end_id)
            .await?
            .into_iter()
            .map(|(id, value)| Self::expect_decoded(key, id, value).map(|value| (id, value)))
            .collect()
    }

    /// Reads a closed range, keeping each entry's decode result separate from storage errors.
    pub async fn read_try_decode<V: BinaryDeserializer>(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        start_id: u64,
        end_id: u64,
    ) -> Result<Vec<(u64, Result<V, DecodeError>)>, IndexedStorageError> {
        let values = self.read_raw(namespace, key, start_id, end_id).await?;
        Ok(values
            .into_iter()
            .map(|(id, bytes)| (id, decode(&bytes)))
            .collect())
    }

    /// Reads a closed range of entries from the index of the given key, returning the raw bytes
    pub async fn read_raw(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        from: u64,
        count: u64,
    ) -> Result<Vec<(u64, Vec<u8>)>, IndexedStorageError> {
        self.record("read");
        self.storage
            .read(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
                from,
                count,
            )
            .await
    }

    /// Gets the first entry in the index of the given key, returning as raw bytes
    pub async fn first_raw(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        self.record("first");
        self.storage
            .first(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
            )
            .await
    }

    /// Gets the first entry in the index of the given key, deserializing the value
    pub async fn first<V: BinaryDeserializer>(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<Option<(u64, V)>, IndexedStorageError> {
        self.first_try_decode(namespace, key)
            .await?
            .map(|(id, value)| Self::expect_decoded(key, id, value).map(|value| (id, value)))
            .transpose()
    }

    /// Gets the first entry, keeping its decode result separate from storage errors.
    pub async fn first_try_decode<V: BinaryDeserializer>(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<Option<(u64, Result<V, DecodeError>)>, IndexedStorageError> {
        Ok(self
            .first_raw(namespace, key)
            .await?
            .map(|(id, bytes)| (id, decode(&bytes))))
    }

    /// Gets the first entry in the index of the given key, returning only its id
    pub async fn first_id(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<Option<u64>, IndexedStorageError> {
        self.first_raw(namespace, key).await.map(|r| r.map(|p| p.0))
    }

    /// Gets the last entry in the index of the given key, deserializing the value
    pub async fn last<V: BinaryDeserializer>(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<Option<(u64, V)>, IndexedStorageError> {
        self.last_try_decode(namespace, key)
            .await?
            .map(|(id, value)| Self::expect_decoded(key, id, value).map(|value| (id, value)))
            .transpose()
    }

    /// Gets the last entry, keeping its decode result separate from storage errors.
    pub async fn last_try_decode<V: BinaryDeserializer>(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<Option<(u64, Result<V, DecodeError>)>, IndexedStorageError> {
        self.record("last");
        Ok(self
            .storage
            .last(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
            )
            .await?
            .map(|(id, bytes)| (id, decode(&bytes))))
    }

    /// Gets the last entry in the index of the given key, returning only its id
    pub async fn last_id(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<Option<u64>, IndexedStorageError> {
        self.record("last");
        self.storage
            .last_id(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
            )
            .await
    }

    /// Gets the entry with the closest id to the given id in the index of the given key,
    /// in a way that `id` is less or equal to the id of the returned entry, returning as raw bytes
    pub async fn closest_raw(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        id: u64,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        self.record("closest");
        self.storage
            .closest(
                self.svc_name,
                self.api_name,
                self.entity_name,
                namespace,
                key,
                id,
            )
            .await
    }

    /// Gets the entry with the closest id to the given id in the index of the given key,
    /// in a way that `id` is less or equal to the id of the returned entry, deserializing the value
    pub async fn closest<V: BinaryDeserializer>(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        id: u64,
    ) -> Result<Option<(u64, V)>, IndexedStorageError> {
        self.closest_try_decode(namespace, key, id)
            .await?
            .map(|(id, value)| Self::expect_decoded(key, id, value).map(|value| (id, value)))
            .transpose()
    }

    /// Gets the closest entry, keeping its decode result separate from storage errors.
    pub async fn closest_try_decode<V: BinaryDeserializer>(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        id: u64,
    ) -> Result<Option<(u64, Result<V, DecodeError>)>, IndexedStorageError> {
        Ok(self
            .closest_raw(namespace, key, id)
            .await?
            .map(|(id, bytes)| (id, decode(&bytes))))
    }

    fn expect_decoded<V>(
        key: &str,
        id: u64,
        value: Result<V, DecodeError>,
    ) -> Result<V, IndexedStorageError> {
        value.map_err(|error| {
            IndexedStorageError::Other(format!(
                "Failed to decode entry {id} for key '{key}': {error}"
            ))
        })
    }

    /// Gets the entry with the closest id to the given id in the index of the given key,
    /// in a way that `id` is less or equal to the id of the returned entry, returning only its id
    pub async fn closest_id(
        &self,
        namespace: IndexedStorageNamespace,
        key: &str,
        id: u64,
    ) -> Result<Option<u64>, IndexedStorageError> {
        self.closest_raw(namespace, key, id)
            .await
            .map(|r| r.map(|p| p.0))
    }
}

/// Various namespaces for indexed storage
#[derive(Debug, Clone, PartialEq, Eq, Ord, PartialOrd, Hash)]
pub enum IndexedStorageNamespace {
    SealedPresent {
        owned_agent_id: OwnedAgentId,
        agent_mode: AgentMode,
    },
    OpLog {
        owned_agent_id: OwnedAgentId,
        agent_mode: AgentMode,
    },
    /// The owner routes multi-SQLite to the target's database; the key identifies the stage.
    StagedOpLog {
        owned_agent_id: OwnedAgentId,
        agent_mode: AgentMode,
    },
    CompressedOpLog {
        owned_agent_id: OwnedAgentId,
        agent_mode: AgentMode,
        level: usize,
    },
    /// The chunks a blob archive level holds for an agent: the chunk bytes live in blob storage,
    /// and only the chunks listed here are part of the oplog.
    BlobOplogManifest {
        owned_agent_id: OwnedAgentId,
        agent_mode: AgentMode,
        level: usize,
    },
}

/// Various namespaces for operations working on multiple indexed storage namespaces such as scan
#[derive(Debug, Clone, PartialEq, Eq, Ord, PartialOrd, Hash)]
pub enum IndexedStorageMetaNamespace {
    Oplog { agent_mode: AgentMode },
    CompressedOplog { agent_mode: AgentMode, level: usize },
    BlobOplogManifest { agent_mode: AgentMode, level: usize },
}

/// The resume token for a page of an ordered walk: the last key handed back, or `None` once a
/// short page shows the namespace is exhausted. Shared by every backend that pages in key order.
pub fn last_key_resume(keys: &[String], count: u64) -> Option<ScanResume> {
    if (keys.len() as u64) < count {
        None
    } else {
        keys.last().map(|key| ScanResume::Marker(key.clone()))
    }
}

/// Returns the symmetric per-mode prefix used by all indexed-storage backends.
pub fn agent_mode_prefix(mode: AgentMode) -> &'static str {
    match mode {
        AgentMode::Durable => "durable",
        AgentMode::Ephemeral => "ephemeral",
    }
}

fn namespace_name(mode: AgentMode, suffix: &str) -> String {
    format!("{}-worker-{suffix}", agent_mode_prefix(mode))
}

pub fn indexed_meta_namespace_name(namespace: IndexedStorageMetaNamespace) -> String {
    match namespace {
        IndexedStorageMetaNamespace::Oplog { agent_mode } => namespace_name(agent_mode, "oplog"),
        IndexedStorageMetaNamespace::CompressedOplog { agent_mode, level } => {
            namespace_name(agent_mode, &format!("c{level}-oplog"))
        }
        IndexedStorageMetaNamespace::BlobOplogManifest { agent_mode, level } => {
            namespace_name(agent_mode, &format!("b{level}-oplog"))
        }
    }
}

pub fn indexed_namespace_name(namespace: IndexedStorageNamespace) -> String {
    match namespace {
        IndexedStorageNamespace::SealedPresent { agent_mode, .. } => {
            namespace_name(agent_mode, "sealed-present")
        }
        IndexedStorageNamespace::StagedOpLog { agent_mode, .. } => {
            namespace_name(agent_mode, "staged-oplog")
        }
        IndexedStorageNamespace::OpLog { agent_mode, .. } => {
            indexed_meta_namespace_name(IndexedStorageMetaNamespace::Oplog { agent_mode })
        }
        IndexedStorageNamespace::CompressedOpLog {
            agent_mode, level, ..
        } => indexed_meta_namespace_name(IndexedStorageMetaNamespace::CompressedOplog {
            agent_mode,
            level,
        }),
        IndexedStorageNamespace::BlobOplogManifest {
            agent_mode, level, ..
        } => indexed_meta_namespace_name(IndexedStorageMetaNamespace::BlobOplogManifest {
            agent_mode,
            level,
        }),
    }
}

/// All data and fence namespaces addressed by an agent-wide SQL operation.
/// Reducing the configured layer counts is unsupported: removed layers are no longer readable.
pub fn agent_namespace_names(
    indexed_storage_layers: usize,
    blob_storage_layers: usize,
) -> Vec<String> {
    let mut names = Vec::new();
    for agent_mode in [AgentMode::Durable, AgentMode::Ephemeral] {
        let layers =
            std::iter::once(IndexedStorageMetaNamespace::Oplog { agent_mode })
                .chain((1..indexed_storage_layers).map(|level| {
                    IndexedStorageMetaNamespace::CompressedOplog { agent_mode, level }
                }))
                .chain((0..blob_storage_layers).map(|level| {
                    IndexedStorageMetaNamespace::BlobOplogManifest { agent_mode, level }
                }));
        for name in layers
            .map(indexed_meta_namespace_name)
            .chain(std::iter::once(namespace_name(agent_mode, "staged-oplog")))
        {
            names.push(format!("{name}-present"));
            names.push(name);
        }
        names.push(namespace_name(agent_mode, "sealed-present"));
    }
    names.sort();
    names
}

#[cfg(test)]
mod tests {
    use super::{
        IndexedStorage, IndexedStorageError, IndexedStorageLabelledApi, IndexedStorageNamespace,
        ScanResume, WriteFence, memory::InMemoryIndexedStorage, scan_prefix_upper_bound,
        stable_scan_key_bounds,
    };
    use golem_common::model::agent::AgentMode;
    use golem_common::model::{AgentId, OwnedAgentId};
    use golem_common::serialization::{DecodeError, serialize};
    use proptest::prelude::*;
    use test_r::test;

    test_r::enable!();

    #[test]
    fn agent_namespace_list_covers_all_variants_and_configured_levels() {
        let owned_agent_id = OwnedAgentId::new(
            golem_common::model::environment::EnvironmentId::new(),
            &AgentId::from_parts(7, 2125),
        );
        for (indexed_layers, blob_layers) in [(0, 0), (1, 0), (2, 1), (4, 3)] {
            let names = super::agent_namespace_names(indexed_layers, blob_layers);
            let mut expected = Vec::new();
            for (mode, prefix) in [
                (AgentMode::Durable, "durable-worker-"),
                (AgentMode::Ephemeral, "ephemeral-worker-"),
            ] {
                let mut variants = vec![
                    (
                        "oplog".to_string(),
                        IndexedStorageNamespace::OpLog {
                            owned_agent_id: owned_agent_id.clone(),
                            agent_mode: mode,
                        },
                    ),
                    (
                        "staged-oplog".to_string(),
                        IndexedStorageNamespace::StagedOpLog {
                            owned_agent_id: owned_agent_id.clone(),
                            agent_mode: mode,
                        },
                    ),
                    (
                        "sealed-present".to_string(),
                        IndexedStorageNamespace::SealedPresent {
                            owned_agent_id: owned_agent_id.clone(),
                            agent_mode: mode,
                        },
                    ),
                ];
                variants.extend((1..indexed_layers).map(|level| {
                    (
                        format!("c{level}-oplog"),
                        IndexedStorageNamespace::CompressedOpLog {
                            owned_agent_id: owned_agent_id.clone(),
                            agent_mode: mode,
                            level,
                        },
                    )
                }));
                variants.extend((0..blob_layers).map(|level| {
                    (
                        format!("b{level}-oplog"),
                        IndexedStorageNamespace::BlobOplogManifest {
                            owned_agent_id: owned_agent_id.clone(),
                            agent_mode: mode,
                            level,
                        },
                    )
                }));
                for (suffix, namespace) in variants {
                    let name = format!("{prefix}{suffix}");
                    assert_eq!(super::indexed_namespace_name(namespace), name);
                    if suffix != "sealed-present" {
                        expected.push(format!("{name}-present"));
                    }
                    expected.push(name);
                }
            }
            expected.sort();
            assert_eq!(names, expected);
            assert_eq!(
                names
                    .iter()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len(),
                names.len()
            );
            if (indexed_layers, blob_layers) == (2, 1) {
                assert_eq!(names.len(), 18);
            }
        }
    }

    #[test]
    async fn claim_reconciliation_requires_a_successful_bound_observed_read() {
        let storage = InMemoryIndexedStorage::new();
        let id = OwnedAgentId::new(
            golem_common::model::environment::EnvironmentId::new(),
            &AgentId::from_parts(7, 2125),
        );
        let namespace = IndexedStorageNamespace::OpLog {
            owned_agent_id: id.clone(),
            agent_mode: AgentMode::Durable,
        };
        let key = id.storage_key();
        let claim = || {
            storage.claim_key_epoch(
                "test",
                "claim",
                namespace.clone(),
                &key,
                super::ShardEpoch(6),
            )
        };
        let token = claim().await.unwrap();
        let observation = super::AgentObservationSink::new();
        let (result, reconciled) = token
            .reconcile_observed_read(&id, &observation, async {
                Err::<bool, _>(IndexedStorageError::Transient(
                    "read failed before observation".into(),
                ))
            })
            .await;
        assert!(
            matches!(result, Err(IndexedStorageError::Transient(message)) if message == "read failed before observation")
        );
        assert!(reconciled.is_none());

        let token = claim().await.unwrap();
        let (result, reconciled) = token
            .reconcile_observed_read(&id, &observation, async {
                Ok::<_, IndexedStorageError>(false)
            })
            .await;
        assert!(!result.unwrap());
        assert!(
            reconciled.is_none(),
            "an unobserved empty result is not reconciliation"
        );

        let token = claim().await.unwrap();
        let (result, reconciled) = token
            .reconcile_observed_read(
                &id,
                &observation,
                storage.exists_observed("test", "read", namespace.clone(), &key, &observation),
            )
            .await;
        assert!(!result.unwrap());
        assert!(
            reconciled.is_some(),
            "an observed empty result reconciles absence"
        );
    }

    #[test]
    fn agent_observation_rejects_malformed_marker_generations() {
        let durable = super::SealMarker::fresh(golem_common::model::AgentFingerprint::new());
        let ephemeral = super::SealMarker::fresh(golem_common::model::AgentFingerprint::new());
        let observation = super::AgentDataObservation::from_raw(
            true,
            Some(durable.encode().unwrap()),
            Some(ephemeral.encode().unwrap()),
        )
        .unwrap();
        assert_eq!(observation.durable_marker, Some(durable));
        assert_eq!(observation.ephemeral_marker, Some(ephemeral));
        let encoded = durable.encode().unwrap();
        let mut trailing = encoded.clone();
        trailing.push(0);
        for malformed in [
            Vec::new(),
            vec![0; 15],
            uuid::Uuid::new_v4().as_bytes().to_vec(),
            encoded[..encoded.len() - 1].to_vec(),
            trailing,
        ] {
            assert!(matches!(
                super::AgentDataObservation::from_raw(true, Some(malformed.clone()), None),
                Err(IndexedStorageError::Other(_))
            ));
            assert!(matches!(
                super::AgentDataObservation::from_raw(true, None, Some(malformed)),
                Err(IndexedStorageError::Other(_))
            ));
        }
    }

    #[test]
    async fn indexed_reads_expose_decode_errors_without_panicking() {
        let storage = InMemoryIndexedStorage::new();
        let labelled = storage.with_entity("test", "decode", "entry");
        let namespace = IndexedStorageNamespace::OpLog {
            owned_agent_id: OwnedAgentId::new(
                golem_common::model::environment::EnvironmentId(uuid::Uuid::from_u128(1)),
                &AgentId::from_parts(7, 1),
            ),
            agent_mode: AgentMode::Durable,
        };
        for (key, bytes, expected) in [
            ("valid", serialize(&37u64).unwrap(), Ok(37u64)),
            ("empty", vec![], Err(DecodeError::MissingVersion)),
            ("unknown", vec![255], Err(DecodeError::UnknownVersion(255))),
            (
                "unsupported",
                vec![1],
                Err(DecodeError::UnsupportedVersion(1)),
            ),
        ] {
            labelled
                .append_raw(namespace.clone(), key, 7, bytes, WriteFence::Unfenced)
                .await
                .unwrap();
            assert_eq!(
                labelled
                    .read_try_decode::<u64>(namespace.clone(), key, 2, 9)
                    .await
                    .unwrap(),
                vec![(7, expected.clone())]
            );
            assert_eq!(
                labelled
                    .first_try_decode::<u64>(namespace.clone(), key)
                    .await
                    .unwrap(),
                Some((7, expected.clone()))
            );
            assert_eq!(
                labelled
                    .last_try_decode::<u64>(namespace.clone(), key)
                    .await
                    .unwrap(),
                Some((7, expected.clone()))
            );
            assert_eq!(
                labelled
                    .closest_try_decode::<u64>(namespace.clone(), key, 3)
                    .await
                    .unwrap(),
                Some((7, expected.clone()))
            );
            let reads = [
                labelled.read::<u64>(namespace.clone(), key, 2, 9).await,
                labelled
                    .first::<u64>(namespace.clone(), key)
                    .await
                    .map(|entry| entry.into_iter().collect()),
                labelled
                    .last::<u64>(namespace.clone(), key)
                    .await
                    .map(|entry| entry.into_iter().collect()),
                labelled
                    .closest::<u64>(namespace.clone(), key, 3)
                    .await
                    .map(|entry| entry.into_iter().collect()),
            ];
            reads.into_iter().for_each(|read| match &expected {
                Ok(value) => assert_eq!(read.unwrap(), vec![(7, *value)]),
                Err(expected) => {
                    let error = read.unwrap_err();
                    assert!(matches!(error, IndexedStorageError::Other(_)));
                    let message = error.to_string();
                    assert!(message.contains(key), "{message}");
                    assert!(message.contains("entry 7"), "{message}");
                    assert!(message.contains(&expected.to_string()), "{message}");
                }
            });
        }
        assert!(
            labelled
                .closest_try_decode::<u64>(namespace.clone(), "valid", 8)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            labelled
                .read::<u64>(namespace.clone(), "valid", 2, 9)
                .await
                .unwrap(),
            vec![(7, 37)]
        );
        labelled
            .append_raw(
                namespace.clone(),
                "malformed",
                7,
                vec![3],
                WriteFence::Unfenced,
            )
            .await
            .unwrap();
        assert!(matches!(
            labelled
                .closest_try_decode::<u64>(namespace.clone(), "malformed", 3)
                .await
                .unwrap(),
            Some((7, Err(DecodeError::InvalidData(_))))
        ));
        for key in ["unsupported", "malformed"] {
            assert!(matches!(
                labelled.read::<u64>(namespace.clone(), key, 2, 9).await,
                Err(IndexedStorageError::Other(_))
            ));
        }
    }

    #[test]
    fn transient_indexed_storage_initialization_failure_is_retryable() {
        let error = IndexedStorageError::initialization_failed(
            "pool initialization failed",
            anyhow::Error::from(sqlx::Error::Io(std::io::Error::from(
                std::io::ErrorKind::WouldBlock,
            ))),
        );

        assert!(matches!(error, IndexedStorageError::Transient(_)));
        assert!(error.is_retriable());
    }

    #[test]
    fn permanent_indexed_storage_initialization_failure_is_not_retried() {
        let error = IndexedStorageError::initialization_failed(
            "migration failed",
            anyhow::Error::from(sqlx::Error::RowNotFound),
        );

        assert!(matches!(error, IndexedStorageError::Other(_)));
        assert!(!error.is_retriable());
    }

    #[test]
    fn scan_prefix_upper_bound_handles_unicode_boundaries() {
        let cases = [
            ("", None),
            ("abc", Some("abd")),
            ("\u{7f}", Some("\u{80}")),
            ("\u{ff}", Some("\u{100}")),
            ("\u{7ff}", Some("\u{800}")),
            ("\u{d7ff}", Some("\u{e000}")),
            ("\u{ffff}", Some("\u{10000}")),
            ("a\u{10ffff}", Some("b")),
            ("\u{10ffff}a", Some("\u{10ffff}b")),
            ("\u{10ffff}\u{10ffff}", None),
        ];

        for (prefix, expected) in cases {
            assert_eq!(scan_prefix_upper_bound(prefix).as_deref(), expected);
        }
    }

    #[test]
    fn stable_scan_uses_prefix_as_inclusive_first_lower_bound() {
        assert_eq!(
            stable_scan_key_bounds(Some("component:"), None, "test").unwrap(),
            super::StableScanKeyBounds {
                lower: "component:".to_string(),
                inclusive: true,
                upper: Some("component;".to_string()),
            }
        );
        assert_eq!(
            stable_scan_key_bounds(
                Some("component:"),
                Some(ScanResume::Marker("component:agent".to_string())),
                "test",
            )
            .unwrap(),
            super::StableScanKeyBounds {
                lower: "component:agent".to_string(),
                inclusive: false,
                upper: Some("component;".to_string()),
            }
        );
    }

    proptest! {
        #[test]
        fn prefix_interval_matches_starts_with(prefix in any::<String>(), keys in prop::collection::vec(any::<String>(), 0..64)) {
            let upper = scan_prefix_upper_bound(&prefix);
            for key in keys {
                let in_interval = key.as_str() >= prefix.as_str()
                    && upper.as_ref().is_none_or(|upper| key.as_str() < upper.as_str());
                prop_assert_eq!(in_interval, key.starts_with(&prefix));
            }
        }

        #[test]
        fn effective_bounds_match_prefix_and_resume(
            prefix in any::<String>(),
            marker in any::<String>().prop_filter("markers cannot contain NUL", |value| !value.contains('\0')),
            keys in prop::collection::vec(any::<String>(), 0..64),
        ) {
            let bounds = stable_scan_key_bounds(
                Some(&prefix),
                Some(ScanResume::Marker(marker.clone())),
                "test",
            ).unwrap();

            for key in keys {
                let above_lower = if bounds.inclusive {
                    key.as_str() >= bounds.lower.as_str()
                } else {
                    key.as_str() > bounds.lower.as_str()
                };
                let in_bounds = above_lower
                    && bounds.upper.as_ref().is_none_or(|upper| key.as_str() < upper.as_str());
                prop_assert_eq!(in_bounds, key.starts_with(&prefix) && key > marker);
            }
        }
    }
}

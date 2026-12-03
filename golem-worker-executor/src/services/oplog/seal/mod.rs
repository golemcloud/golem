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

use super::OplogArchiveError;
use super::blob::BlobChunkRef;
use crate::storage::indexed::{AgentObservationSink, EpochClaimToken, ReconciledEpochClaim};
use desert_rust::BinaryCodec;
use golem_common::model::agent::AgentMode;
use golem_common::model::oplog::OplogIndex;
use golem_common::model::{AgentFingerprint, AgentId, AgentMetadata, OwnedAgentId, ShardEpoch};
use golem_common::serialization::decode;
use golem_service_base::storage::blob::{
    BlobPageEntry, BlobStorage, BlobStorageLabelledApi, BlobStorageNamespace, agent_path_segment,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use tracing::warn;
use uuid::Uuid;

mod service;
pub use service::AgentSealState;
pub use service::SealService;

const SEAL_RECORD_PAGE_SIZE: u32 = 1000;

pub enum AcquisitionReadOwnership {
    Claimed(EpochClaimToken),
    Reusable(super::PinnedReusableOplog),
}

enum ReadOwnership {
    ReadOnly,
    Claimed(tokio::sync::Mutex<Option<EpochClaimToken>>),
    Reusable(super::PinnedReusableOplog),
}

#[derive(Default)]
pub struct PresentReadSelection {
    identity: OnceLock<Option<AgentFingerprint>>,
    moved: tokio::sync::OnceCell<Option<Box<SealRecord>>>,
}

pub enum ReadSelection {
    Present(PresentReadSelection),
    Sealed(Box<SealRecord>),
    Absent,
}

enum AuthoritySelectionError {
    Changed(&'static str),
    Storage(OplogArchiveError),
}

impl From<OplogArchiveError> for AuthoritySelectionError {
    fn from(error: OplogArchiveError) -> Self {
        Self::Storage(error)
    }
}

/// A selected authority for one cold construction attempt. Never retained by a live oplog.
pub struct OplogReadAttempt {
    id: OwnedAgentId,
    mode: Option<AgentMode>,
    observation: Arc<AgentObservationSink>,
    source: tokio::sync::OnceCell<ReadSelection>,
    frozen_read_failed: std::sync::atomic::AtomicBool,
    creation: bool,
    ownership: ReadOwnership,
    claim: tokio::sync::Mutex<Option<ReconciledEpochClaim>>,
    blobs: Arc<dyn BlobStorage + Send + Sync>,
}

impl OplogReadAttempt {
    fn new(
        id: &OwnedAgentId,
        mode: Option<AgentMode>,
        creation: bool,
        ownership: ReadOwnership,
        enabled: bool,
        blobs: Arc<dyn BlobStorage + Send + Sync>,
    ) -> Self {
        Self {
            id: id.clone(),
            mode,
            observation: Arc::new(AgentObservationSink::new()),
            source: if enabled {
                tokio::sync::OnceCell::new()
            } else {
                tokio::sync::OnceCell::new_with(Some(ReadSelection::Present(
                    PresentReadSelection::default(),
                )))
            },
            frozen_read_failed: Default::default(),
            creation,
            ownership,
            claim: Default::default(),
            blobs,
        }
    }

    pub fn observation(&self) -> &Arc<AgentObservationSink> {
        &self.observation
    }

    async fn take_pending_claim(&self) -> Option<EpochClaimToken> {
        match &self.ownership {
            ReadOwnership::Claimed(claim) => claim.lock().await.take(),
            _ => None,
        }
    }

    pub fn reusable(&self) -> Option<&super::PinnedReusableOplog> {
        match &self.ownership {
            ReadOwnership::Reusable(pin) => Some(pin),
            _ => None,
        }
    }

    pub fn reusable_is_live(&self) -> bool {
        self.reusable().is_none_or(|pin| {
            pin.is_live()
                && self
                    .observation
                    .first()
                    .is_none_or(|observation| observation.has_data)
        })
    }

    pub async fn validate_reusable(&self, lifecycle: &super::OplogLifecycleGuard) -> bool {
        self.reusable_is_live()
            && match self.reusable() {
                Some(pin) => pin.validate(lifecycle).await,
                None => true,
            }
    }

    pub async fn take_claim(&self) -> Option<ReconciledEpochClaim> {
        self.claim.lock().await.take()
    }

    pub async fn open_claimed_archive(
        &self,
        layer: &dyn super::OplogArchiveService,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
    ) -> Result<Option<Arc<dyn super::OplogArchive + Send + Sync>>, OplogArchiveError> {
        self.claim
            .lock()
            .await
            .as_ref()
            .map(|claim| layer.open_after_claim(&self.id, mode, claim, fingerprint))
            .transpose()
    }

    pub fn is_creation(&self) -> bool {
        self.creation
    }

    pub fn frozen_read_failed(&self) -> bool {
        self.frozen_read_failed
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn invalidated() -> golem_service_base::error::worker_executor::WorkerExecutorError {
        golem_service_base::error::worker_executor::WorkerExecutorError::OplogReadInvalidated
    }

    pub fn is_invalidated_error(
        error: &golem_service_base::error::worker_executor::WorkerExecutorError,
    ) -> bool {
        matches!(
            error,
            golem_service_base::error::worker_executor::WorkerExecutorError::OplogReadInvalidated
        )
    }
}

impl OplogReadAttempt {
    pub async fn get_last_index(
        &self,
        service: &dyn super::OplogService,
        id: &OwnedAgentId,
        mode: AgentMode,
    ) -> Result<OplogIndex, super::UnreadableOplog> {
        if self.source.get().is_none() || self.is_present() {
            let read = service.get_last_index(id, mode, Some(&self.observation));
            let result = if let Some(claim) = self.take_pending_claim().await {
                let (result, claim) = claim
                    .reconcile_observed_read(id, &self.observation, read)
                    .await;
                *self.claim.lock().await = claim;
                result
            } else {
                read.await
            };
            if result.is_err() && self.observation.first().is_none() {
                return result;
            }
            self.select(service).await?;
            if self.is_present() {
                return result;
            }
        }
        Ok(self
            .record()
            .filter(|record| record.metadata.agent_mode == mode)
            .map_or(OplogIndex::NONE, |record| {
                record.metadata.last_known_status.oplog_idx
            }))
    }

    pub async fn read_source(
        &self,
        service: &dyn super::OplogService,
        id: &OwnedAgentId,
        mode: AgentMode,
        idx: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, golem_common::model::oplog::OplogEntry>, super::UnreadableOplog>
    {
        if n == 0 {
            return Ok(BTreeMap::new());
        }
        if self.source.get().is_none() || self.is_present() {
            let read = service.read_source(
                id,
                mode,
                idx,
                n,
                Some(super::OplogReadObservation::Indexed(&self.observation)),
            );
            let result = if let Some(claim) = self.take_pending_claim().await {
                let (result, claim) = claim
                    .reconcile_observed_read(id, &self.observation, read)
                    .await;
                *self.claim.lock().await = claim;
                result
            } else {
                read.await
            };
            if result.is_err() && self.observation.first().is_none() {
                return result;
            }
            self.select(service).await?;
            if self.is_present() {
                return result;
            }
        }
        let Some(record) = self
            .record()
            .filter(|record| record.metadata.agent_mode == mode)
        else {
            return Ok(BTreeMap::new());
        };
        if super::retention::OplogRetention::read_needs_start(idx, n) {
            service
                .retention(id, mode, Some(super::OplogReadContext::Attempt(self)))
                .await?
                .check_agent_read(&id.agent_id, idx, n)?;
        }
        let result =
            super::sealed_reader::read_sealed_source(self.blobs.as_ref(), id, record, idx, n)
                .await
                .map_err(|error| super::UnreadableOplog::new(&id.agent_id, error));
        if result.is_err() {
            self.frozen_read_failed
                .store(true, std::sync::atomic::Ordering::Release);
        }
        result
    }

    pub async fn read_exact(
        &self,
        service: &dyn super::OplogService,
        id: &OwnedAgentId,
        mode: AgentMode,
        idx: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, golem_common::model::oplog::OplogEntry>, super::UnreadableOplog>
    {
        if self.source.get().is_none() || self.is_present() {
            if n == 0 {
                return Ok(BTreeMap::new());
            }
            let read = service.read_exact(
                id,
                mode,
                idx,
                n,
                Some(super::OplogReadObservation::Indexed(&self.observation)),
            );
            let result = if let Some(claim) = self.take_pending_claim().await {
                let (result, claim) = claim
                    .reconcile_observed_read(id, &self.observation, read)
                    .await;
                *self.claim.lock().await = claim;
                result
            } else {
                read.await
            };
            if result.is_err() && self.observation.first().is_none() {
                return result;
            }
            self.select(service).await?;
            if self.is_present() {
                return result;
            }
        }
        let entries = self.read_source(service, id, mode, idx, n).await?;
        let result = super::reader::exact_from_source(
            super::OplogReadSource::Other("selected sealed"),
            idx,
            n,
            entries,
        )
        .map_err(|error| super::UnreadableOplog::new(&id.agent_id, error));
        if result.is_err() {
            self.frozen_read_failed
                .store(true, std::sync::atomic::Ordering::Release);
        }
        match result {
            Err(error) if !super::retention::OplogRetention::read_needs_start(idx, n) => Err(
                match service
                    .retention(id, mode, Some(super::OplogReadContext::Attempt(self)))
                    .await
                {
                    Ok(retention) => retention.classify_unreadable(error),
                    Err(_) => error,
                },
            ),
            other => other,
        }
    }

    pub fn record(&self) -> Option<&SealRecord> {
        match self.source.get() {
            Some(ReadSelection::Sealed(record)) => Some(record),
            _ => None,
        }
    }

    pub fn selected_source(
        &self,
    ) -> Result<&ReadSelection, golem_service_base::error::worker_executor::WorkerExecutorError>
    {
        if !self.observation.is_stable() {
            return Err(Self::invalidated());
        }
        self.source.get().ok_or_else(Self::invalidated)
    }

    pub fn is_absent(&self) -> bool {
        matches!(self.source.get(), Some(ReadSelection::Absent))
    }

    pub fn is_present(&self) -> bool {
        matches!(self.source.get(), Some(ReadSelection::Present(_)))
    }

    pub fn is_selected(&self) -> bool {
        self.source.get().is_some()
    }

    pub fn pin_identity(&self, fingerprint: Option<AgentFingerprint>) {
        if let Some(ReadSelection::Present(present)) = self.source.get() {
            let _ = present.identity.set(fingerprint);
        }
    }

    async fn select(
        &self,
        service: &dyn super::OplogService,
    ) -> Result<(), super::UnreadableOplog> {
        if self.source.get().is_some() {
            return Ok(());
        }
        let seal = service.seal_service();
        let result = self
            .source
            .get_or_try_init(|| self.select_after_read(seal.as_deref(), true))
            .await
            .map(|_| ());
        result.map_err(|error| {
            let error = match error {
                AuthoritySelectionError::Changed(details) => {
                    OplogArchiveError::Unavailable(details.into())
                }
                AuthoritySelectionError::Storage(error) => error,
            };
            super::UnreadableOplog::new(
                &self.id.agent_id,
                super::reader::OplogReadError::of_archive(
                    super::reader::OplogReadSource::Other("authority selection"),
                    error,
                ),
            )
        })
    }

    async fn lookup_record(
        &self,
        seal: &SealService,
        parallel_modes: bool,
    ) -> Result<Option<Box<SealRecord>>, OplogArchiveError> {
        match self.mode.filter(|_| !self.creation) {
            Some(mode) => seal.record_in_mode(&self.id, mode).await,
            None if parallel_modes => tokio::try_join!(
                seal.record_in_mode(&self.id, AgentMode::Durable),
                seal.record_in_mode(&self.id, AgentMode::Ephemeral),
            )
            .map(|(durable, ephemeral)| durable.or(ephemeral)),
            None => seal.record(&self.id).await,
        }
    }

    /// Select only after the caller's indexed read supplied its whole-read observation.
    /// Calling an authority-aware service read here would recurse into selection.
    async fn select_after_read(
        &self,
        seal: Option<&SealService>,
        parallel_modes: bool,
    ) -> Result<ReadSelection, AuthoritySelectionError> {
        let observation = self.observation.first().ok_or_else(|| {
            OplogArchiveError::Unavailable("Oplog read supplied no authority observation".into())
        })?;
        if !self.observation.is_stable() {
            return Err(AuthoritySelectionError::Changed(
                "Oplog authority changed during read",
            ));
        }
        if observation.has_data {
            return Ok(ReadSelection::Present(PresentReadSelection::default()));
        }
        if self.reusable().is_some() {
            return Err(AuthoritySelectionError::Changed(
                "Pinned oplog lost indexed presence",
            ));
        }
        let seal = seal.ok_or_else(|| {
            OplogArchiveError::Unavailable("Oplog authority selection is unavailable".into())
        })?;
        let record = self.lookup_record(seal, parallel_modes).await;
        if !self.creation && seal.observe(&self.id).await? != observation {
            return Err(AuthoritySelectionError::Changed(
                "Oplog authority changed during selection",
            ));
        }
        Ok(record?.map_or(ReadSelection::Absent, ReadSelection::Sealed))
    }

    async fn confirm_frozen_record(
        &self,
        seal: &SealService,
        nonce: Uuid,
    ) -> Result<bool, OplogArchiveError> {
        let Some(before) = self.observation.first() else {
            return Ok(false);
        };
        if seal.observe(&self.id).await? != before {
            return Ok(false);
        }
        let current = self.lookup_record(seal, false).await;
        if seal.observe(&self.id).await? != before {
            return Ok(false);
        }
        Ok(current?.is_some_and(|current| current.writer_nonce == nonce))
    }

    pub fn mode(&self) -> Option<AgentMode> {
        self.mode
    }
}

/// The manifest codec is shared with the PostgreSQL-backed blob archive.
pub type SealManifest = BTreeMap<usize, BTreeMap<OplogIndex, BlobChunkRef>>;

#[derive(Debug, Clone, PartialEq, BinaryCodec)]
pub struct SealRecord {
    pub writer_nonce: Uuid,
    pub writer_epoch: ShardEpoch,
    pub manifest: SealManifest,
    /// Includes the status folded through its `oplog_idx`.
    pub metadata: AgentMetadata,
    pub completed_promises: BTreeMap<OplogIndex, Vec<u8>>,
    /// Only ephemeral agents move pending promises out of PostgreSQL.
    pub pending_promises: BTreeSet<OplogIndex>,
    pub rejected_periodic_snapshots: BTreeSet<OplogIndex>,
    pub durable_retention: Option<super::retention::OplogRetention>,
    pub ephemeral_retention: Option<super::retention::OplogRetention>,
}

impl SealRecord {
    pub fn retention(&self, mode: AgentMode) -> super::retention::OplogRetention {
        match mode {
            AgentMode::Durable => self.durable_retention,
            AgentMode::Ephemeral => self.ephemeral_retention,
        }
        .unwrap_or(super::retention::OplogRetention::FULL)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, BinaryCodec)]
pub struct DeletionRecord {
    pub writer_nonce: Uuid,
    pub writer_epoch: ShardEpoch,
    pub fingerprint: AgentFingerprint,
}

/// Variant order deliberately puts deletion above every deadline at the same epoch and seq.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SealRecordKind {
    Sealed { valid_until_ms: u64 },
    Deleted { valid_until_ms: u64 },
}

/// Within an agent, order by epoch, sequence, kind/deadline, then fingerprint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SealRecordKey {
    pub agent_id: AgentId,
    pub epoch: ShardEpoch,
    pub seq: u64,
    pub kind: SealRecordKind,
    pub fingerprint: AgentFingerprint,
}

impl SealRecordKey {
    pub fn path(&self) -> PathBuf {
        let name = match self.kind {
            SealRecordKind::Sealed { valid_until_ms } => format!(
                "{:020}-{:020}-0-{:020}-{}.sealed",
                self.epoch.0, self.seq, valid_until_ms, self.fingerprint.0
            ),
            SealRecordKind::Deleted { valid_until_ms } => format!(
                "{:020}-{:020}-1-{:020}-{}.deleted",
                self.epoch.0, self.seq, valid_until_ms, self.fingerprint.0
            ),
        };
        seal_prefix(&self.agent_id).join(name)
    }

    pub fn parse(path: &Path) -> Option<Self> {
        let mut parts = path.to_str()?.split('/');
        if parts.next()? != "seals" {
            return None;
        }
        let agent = parts.next()?;
        let agent_id: AgentId = agent.parse().ok()?;
        if agent_path_segment(&agent_id) != agent {
            return None;
        }
        let name = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        let (numbers, sealed) = if let Some(numbers) = name.strip_suffix(".sealed") {
            (numbers, true)
        } else {
            (name.strip_suffix(".deleted")?, false)
        };
        let mut numbers = numbers.splitn(5, '-');
        let epoch = ShardEpoch(parse_number(numbers.next()?)?);
        let seq = parse_number(numbers.next()?)?;
        let tag = numbers.next()?;
        let valid_until_ms = parse_number(numbers.next()?)?;
        let kind = match (sealed, tag) {
            (true, "0") => SealRecordKind::Sealed { valid_until_ms },
            (false, "1") => SealRecordKind::Deleted { valid_until_ms },
            _ => return None,
        };
        let fingerprint = numbers.next()?;
        let uuid = Uuid::parse_str(fingerprint).ok()?;
        if uuid.to_string() != fingerprint {
            return None;
        }
        Some(Self {
            agent_id,
            epoch,
            seq,
            kind,
            fingerprint: AgentFingerprint(uuid),
        })
    }

    /// Sequence allocation includes raw keys; only admissible tombstones delimit GC regions.
    /// Both compare epoch and sequence independently of kind, deadline and fingerprint.
    pub fn position(&self) -> (ShardEpoch, u64) {
        (self.epoch, self.seq)
    }
}

fn parse_number(number: &str) -> Option<u64> {
    (number.len() == 20 && number.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| number.parse().ok())
        .flatten()
}

pub fn seal_prefix(agent_id: &AgentId) -> PathBuf {
    Path::new("seals").join(agent_path_segment(agent_id))
}

pub fn seal_namespace(
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
) -> BlobStorageNamespace {
    BlobStorageNamespace::SealRecords {
        environment_id: owned_agent_id.environment_id(),
        type_tag: owned_agent_id.agent_id.type_tag(),
        agent_mode,
    }
}

#[derive(Debug, Clone)]
pub struct ListedSealRecord {
    pub key: SealRecordKey,
    pub entry: BlobPageEntry,
}

impl ListedSealRecord {
    pub fn admissible(&self) -> bool {
        let valid_until_ms = match self.key.kind {
            SealRecordKind::Sealed { valid_until_ms }
            | SealRecordKind::Deleted { valid_until_ms } => valid_until_ms,
        };
        let timestamp: prost_types::Timestamp = self.entry.last_modified_at.into();
        let Ok(seconds) = u128::try_from(timestamp.seconds) else {
            return false;
        };
        let nanos = seconds * 1_000_000_000 + timestamp.nanos as u128;
        let resolution = self.entry.timestamp_resolution.as_nanos();
        resolution != 0 && nanos + resolution <= u128::from(valid_until_ms) * 1_000_000
    }
}

pub fn valid_record(records: &[ListedSealRecord]) -> Option<&ListedSealRecord> {
    records
        .iter()
        .filter(|record| record.admissible())
        .max_by_key(|record| record.key)
}

fn next_sequence(sequences: impl Iterator<Item = u64>) -> Option<u64> {
    sequences.max().map_or(Some(0), |seq| seq.checked_add(1))
}

/// Moved data remains owned by the indexed incarnation while PostgreSQL is authoritative.
pub fn newest_seal_for_fingerprint(
    records: &[ListedSealRecord],
    fingerprint: AgentFingerprint,
) -> Option<&ListedSealRecord> {
    records
        .iter()
        .filter(|record| {
            record.key.fingerprint == fingerprint
                && matches!(record.key.kind, SealRecordKind::Sealed { .. })
                && record.admissible()
        })
        .max_by_key(|record| record.key)
}

/// All well-formed keys, including inadmissible ones, for sequence allocation and GC.
/// Malformed objects are deliberately not returned to callers that delete records.
pub async fn list_records(
    storage: &dyn BlobStorage,
    owned_agent_id: &OwnedAgentId,
    mode: AgentMode,
    operation: &'static str,
) -> Result<Vec<ListedSealRecord>, OplogArchiveError> {
    let prefix = seal_prefix(&owned_agent_id.agent_id);
    let mut cursor: Option<PathBuf> = None;
    let mut result = Vec::new();
    loop {
        let page = storage
            .with("oplog_seal", operation)
            .list_page(
                seal_namespace(owned_agent_id, mode),
                &prefix,
                cursor.as_deref(),
                SEAL_RECORD_PAGE_SIZE,
            )
            .await
            .map_err(|error| {
                OplogArchiveError::of_blob(
                    &error,
                    format!("failed to list seal records of {owned_agent_id}: {error}"),
                )
            })?;
        let full = page.len() == SEAL_RECORD_PAGE_SIZE as usize;
        if let Some(last) = page.last() {
            cursor = Some(last.path.to_path_buf());
        }
        for entry in page {
            match SealRecordKey::parse(&entry.path) {
                Some(key) if key.agent_id == owned_agent_id.agent_id => {
                    result.push(ListedSealRecord { key, entry })
                }
                _ => {
                    warn!(agent_id = %owned_agent_id, path = %entry.path.display(), "Ignoring malformed seal record key")
                }
            }
        }
        if !full {
            return Ok(result);
        }
    }
}

fn invalid_record(listed: &ListedSealRecord, detail: impl std::fmt::Display) -> OplogArchiveError {
    OplogArchiveError::Corruption(format!(
        "invalid seal record {}: {detail}",
        listed.entry.path.display()
    ))
}

/// Fetches only the selected head. A corrupt or missing head is an error, not permission to
/// resurrect an older incarnation. Timestamps always come from the listing, never HEAD.
async fn read_record_bytes(
    storage: &dyn BlobStorage,
    owned_agent_id: &OwnedAgentId,
    mode: AgentMode,
    listed: &ListedSealRecord,
) -> Result<Vec<u8>, OplogArchiveError> {
    if listed.key.agent_id != owned_agent_id.agent_id || !listed.admissible() {
        return Err(invalid_record(
            listed,
            "record is not admissible for this agent",
        ));
    }
    storage
        .with("oplog_seal", "read_record")
        .get_raw(seal_namespace(owned_agent_id, mode), &listed.entry.path)
        .await
        .map_err(|error| {
            OplogArchiveError::of_blob(
                &error,
                format!("failed to read seal record of {owned_agent_id}: {error}"),
            )
        })?
        .ok_or_else(|| invalid_record(listed, "listed object is missing"))
}

pub async fn read_deletion_record(
    storage: &dyn BlobStorage,
    owned_agent_id: &OwnedAgentId,
    mode: AgentMode,
    listed: &ListedSealRecord,
) -> Result<DeletionRecord, OplogArchiveError> {
    let bytes = read_record_bytes(storage, owned_agent_id, mode, listed).await?;
    let body: DeletionRecord = decode(&bytes).map_err(|error| invalid_record(listed, error))?;
    if !matches!(listed.key.kind, SealRecordKind::Deleted { .. })
        || body.writer_epoch != listed.key.epoch
        || body.fingerprint != listed.key.fingerprint
    {
        return Err(invalid_record(listed, "body identity does not match key"));
    }
    Ok(body)
}

pub async fn read_sealed_record(
    storage: &dyn BlobStorage,
    owned_agent_id: &OwnedAgentId,
    mode: AgentMode,
    listed: &ListedSealRecord,
) -> Result<Box<SealRecord>, OplogArchiveError> {
    let bytes = read_record_bytes(storage, owned_agent_id, mode, listed).await?;
    let mut body: SealRecord = decode(&bytes).map_err(|error| invalid_record(listed, error))?;
    if !matches!(listed.key.kind, SealRecordKind::Sealed { .. })
        || body.writer_epoch != listed.key.epoch
        || body.metadata.fingerprint != listed.key.fingerprint
        || body.metadata.agent_mode != mode
        || body.metadata.owned_agent_id() != *owned_agent_id
        || (body.metadata.agent_mode == AgentMode::Durable && !body.pending_promises.is_empty())
        || body
            .pending_promises
            .iter()
            .any(|idx| body.completed_promises.contains_key(idx))
    {
        return Err(invalid_record(
            listed,
            "body identity or snapshot does not match key",
        ));
    }
    for retention in [body.durable_retention, body.ephemeral_retention]
        .into_iter()
        .flatten()
    {
        retention
            .validate()
            .map_err(|error| invalid_record(listed, error))?;
    }
    body.metadata.last_known_status.agent_mode = body.metadata.agent_mode;
    Ok(Box::new(body))
}

#[cfg(test)]
mod tests;

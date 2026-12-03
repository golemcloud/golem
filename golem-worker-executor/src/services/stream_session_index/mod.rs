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

use crate::durable_host::durable_stream::metadata::{
    ProducerMetadataKey, ProducerMetadataProjection, ProducerMetadataRow, ProjectionError,
    project_producer_metadata, read_projection, unanswered_index_read,
};
use crate::durable_host::durable_stream::{SessionControlMetadata, SessionError};
use crate::metrics::workers::record_derived_cache_publication_failed;
use crate::services::activity::spawn_with_activity;
use crate::services::oplog::retention::OplogRetention;
use crate::services::oplog::{
    OpenContext, Oplog, OplogError, OplogLifecycleGuard, OplogPayloadDownloadError, OplogReadError,
    OplogReadSource, OplogService, OplogServiceOps, RawOplogPayloadDownloadError, ScanPage,
    UnreadableOplog,
};
use crate::services::shutdown::join_or_park_at_runtime_shutdown;
use crate::services::worker::DERIVED_CACHE_EXPIRY;
use crate::services::worker::DurableStreamRecoveryMetadata;
use crate::services::worker_fork::lineage::StreamForkLineage;
use crate::storage::keyvalue::memory::InMemoryKeyValueStorage;
use crate::storage::keyvalue::{
    KeyValueStorage, KeyValueStorageLabelledApi, KeyValueStorageNamespace,
};
use bytes::Bytes;
use golem_common::base_model::durable_stream::{
    LocalStreamReaderId, StreamRegistrationInvocation, StreamSessionKey, StreamSessionRecord,
};
use golem_common::model::agent::AgentMode;
use golem_common::model::oplog::{OplogEntry, OplogIndex, OplogPayload};
use golem_common::model::{
    AgentFingerprint, DurableStreamPublicBinding, DurableStreamSessionStatus, InvocationId,
    OwnedAgentId,
};
use golem_common::serialization::{DecodeError, decode, serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

pub(super) const METADATA_FIELD: &str = "coverage";
const SESSION_FIELD_PREFIX: &str = "session:";
const PUBLIC_BINDING_FIELD_PREFIX: &str = "public-binding:";
pub(crate) const CONSUMER_JOURNAL_INDEX_PAGE_SIZE: u64 = 256;
const RECOVERY_CATALOGUE_PAGE_SIZE: u64 = 256;

/// The oplog index through which a refold rebuilds the index.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RefoldTarget {
    /// Rebuild through this index.
    Through(OplogIndex),
    /// The stored coverage is unknown. Rebuild through the committed oplog tail, and not below
    /// `minimum`.
    CommittedTail { minimum: OplogIndex },
}

/// Selects the refold target. The target is never below `minimum` or the stored coverage, so a
/// refold that wins its compare-and-set never moves the stored coverage back. When the coverage
/// is absent or does not decode, only the committed oplog tail is known to be at least the
/// coverage that another reader published.
fn refold_target(minimum: OplogIndex, coverage: Option<OplogIndex>) -> RefoldTarget {
    match coverage {
        Some(covered) => RefoldTarget::Through(minimum.max(covered)),
        None => RefoldTarget::CommittedTail { minimum },
    }
}

fn recovery_catalogue_field(page: u64) -> String {
    format!("recovery:{page}")
}

fn stream_resume_index_field(
    key: &StreamSessionKey,
    attempt: golem_common::model::durable_stream::AttemptId,
) -> Result<String, SessionError> {
    Ok(format!(
        "resume:{}",
        hex::encode(serialize(&(key, attempt))?)
    ))
}

fn stream_control_index_field(key: &StreamSessionKey) -> Result<String, SessionError> {
    Ok(format!("control:{}", hex::encode(serialize(key)?)))
}

fn consumer_journal_index_field(
    key: &StreamSessionKey,
    reader: LocalStreamReaderId,
    page: u64,
) -> Result<String, SessionError> {
    Ok(format!(
        "journal:{}:{}:{page}",
        hex::encode(serialize(key)?),
        hex::encode(serialize(&reader)?)
    ))
}

#[derive(Clone, Debug, Default, desert_rust::BinaryCodec)]
pub(super) struct Metadata {
    pub(super) generation: Uuid,
    pub(super) covered_through: OplogIndex,
    pub(super) recovery_session_count: u64,
    pub(super) producer_fingerprint: Option<AgentFingerprint>,
    pub(super) lineage_discovered_through: OplogIndex,
    pub(super) stream_fork_lineage: StreamForkLineage,
    pub(super) export_fork_initialized_sessions: HashSet<InvocationId>,
    /// Sessions awaiting an invocation terminal, independent of the bounded recent status index.
    pub(super) session_invocations: HashSet<InvocationId>,
}

/// Producer identity read from the same projection as stream metadata. `covered_through` is at
/// least the oplog horizon observed by the lookup, so the fingerprint belongs to that identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProducerIdentityLookup {
    pub covered_through: OplogIndex,
    pub producer_fingerprint: AgentFingerprint,
}

#[derive(Clone, Debug)]
pub struct StreamSessionIndexService {
    kv: Arc<dyn KeyValueStorage + Send + Sync>,
    oplog: IndexSource,
    locks: Arc<StdMutex<HashMap<OwnedAgentId, Weak<AsyncMutex<()>>>>>,
}

#[derive(Clone, Debug)]
enum IndexSource {
    Service(Weak<dyn OplogService>),
    Frozen {
        oplog: Weak<dyn Oplog>,
        id: OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        horizon: OplogIndex,
    },
}

impl IndexSource {
    fn upgrade(&self) -> Option<Arc<dyn OplogService>> {
        match self {
            Self::Service(service) => service.upgrade(),
            Self::Frozen {
                oplog,
                id,
                mode,
                horizon,
                ..
            } => Some(Arc::new(FrozenIndexSource {
                oplog: oplog.upgrade()?,
                id: id.clone(),
                mode: *mode,
                horizon: *horizon,
            })),
        }
    }

    fn validate_identity(
        &self,
        id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> Result<(), SessionError> {
        if let Self::Frozen {
            id: expected,
            fingerprint: expected_fingerprint,
            ..
        } = self
            && (id != expected || fingerprint != *expected_fingerprint)
        {
            return Err("frozen stream index identity mismatch".into());
        }
        Ok(())
    }

    fn validate(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        horizon: OplogIndex,
    ) -> Result<(), SessionError> {
        self.validate_identity(id, fingerprint)?;
        if let Self::Frozen {
            mode: expected_mode,
            horizon: maximum,
            ..
        } = self
            && (mode != *expected_mode || horizon > *maximum)
        {
            return Err("frozen stream index mode or horizon mismatch".into());
        }
        Ok(())
    }
}

/// Adapts bounded frozen reads to the existing producer projection's service interface.
/// It exists only during a lookup; the index itself retains a weak open handle.
#[derive(Debug)]
struct FrozenIndexSource {
    oplog: Arc<dyn Oplog>,
    id: OwnedAgentId,
    mode: AgentMode,
    horizon: OplogIndex,
}

impl FrozenIndexSource {
    fn validate(&self, id: &OwnedAgentId, mode: AgentMode) -> Result<(), UnreadableOplog> {
        if id != &self.id || mode != self.mode {
            return Err(UnreadableOplog::new(
                &id.agent_id,
                OplogReadError::source_failure(
                    OplogReadSource::Other("frozen stream index"),
                    "frozen stream source identity mismatch",
                ),
            ));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl OplogService for FrozenIndexSource {
    async fn lock_lifecycle(&self, _id: &golem_common::model::AgentId) -> OplogLifecycleGuard {
        panic!("frozen stream source has no lifecycle operations")
    }

    async fn pin_reusable(
        &self,
        _lifecycle: &OplogLifecycleGuard,
        _agent_id: &golem_common::model::AgentId,
        _epoch: golem_common::model::ShardEpoch,
    ) -> Option<crate::services::oplog::PinnedReusableOplog> {
        // This read-only source owns no activation handle.
        None
    }

    fn set_stream_session_index(&self, _index: Arc<StreamSessionIndexService>) {
        panic!("frozen stream source cannot install an index")
    }
    fn stream_session_index(&self) -> Option<Arc<StreamSessionIndexService>> {
        None
    }
    async fn staged_exists(
        &self,
        _id: &OwnedAgentId,
        _mode: AgentMode,
        _stage: Uuid,
    ) -> Result<bool, String> {
        Err("frozen stream source has no staged oplogs".into())
    }
    async fn create(
        &self,
        _lifecycle: &mut OplogLifecycleGuard,
        _context: &mut OpenContext,
        _id: &OwnedAgentId,
        _mode: AgentMode,
        _entry: OplogEntry,
        _metadata: golem_common::model::AgentMetadata,
        _status: golem_common::read_only_lock::arc_swap::ReadOnlyView<
            golem_common::model::AgentStatusRecord,
        >,
        _execution: golem_common::read_only_lock::std::ReadOnlyLock<crate::model::ExecutionStatus>,
        _epoch: Option<golem_common::model::ShardEpoch>,
    ) -> Result<Arc<dyn Oplog>, golem_service_base::error::worker_executor::WorkerExecutorError>
    {
        Err(
            golem_service_base::error::worker_executor::WorkerExecutorError::runtime(
                "frozen stream source is read-only",
            ),
        )
    }
    async fn create_fresh(
        &self,
        lifecycle: &mut OplogLifecycleGuard,
        context: &mut OpenContext,
        id: &OwnedAgentId,
        mode: AgentMode,
        entry: OplogEntry,
        metadata: golem_common::model::AgentMetadata,
        status: golem_common::read_only_lock::arc_swap::ReadOnlyView<
            golem_common::model::AgentStatusRecord,
        >,
        execution: golem_common::read_only_lock::std::ReadOnlyLock<crate::model::ExecutionStatus>,
        epoch: Option<golem_common::model::ShardEpoch>,
    ) -> Result<Arc<dyn Oplog>, golem_service_base::error::worker_executor::WorkerExecutorError>
    {
        self.create(
            lifecycle, context, id, mode, entry, metadata, status, execution, epoch,
        )
        .await
    }
    async fn open(
        &self,
        _lifecycle: &mut OplogLifecycleGuard,
        _context: &mut OpenContext,
        _id: &OwnedAgentId,
        _mode: AgentMode,
        _last: Option<OplogIndex>,
        _metadata: golem_common::model::AgentMetadata,
        _status: golem_common::read_only_lock::arc_swap::ReadOnlyView<
            golem_common::model::AgentStatusRecord,
        >,
        _execution: golem_common::read_only_lock::std::ReadOnlyLock<crate::model::ExecutionStatus>,
        _epoch: Option<golem_common::model::ShardEpoch>,
    ) -> Result<Arc<dyn Oplog>, golem_service_base::error::worker_executor::WorkerExecutorError>
    {
        Err(
            golem_service_base::error::worker_executor::WorkerExecutorError::runtime(
                "frozen stream source cannot open oplogs",
            ),
        )
    }
    async fn get_last_index(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        _observation: Option<&crate::storage::indexed::AgentObservationSink>,
    ) -> Result<OplogIndex, UnreadableOplog> {
        self.validate(id, mode)?;
        Ok(self.horizon)
    }

    async fn retention(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        _context: Option<crate::services::oplog::OplogReadContext<'_>>,
    ) -> Result<OplogRetention, UnreadableOplog> {
        self.validate(id, mode)?;
        Ok(self.oplog.retention())
    }

    async fn try_exists(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        _observation: Option<&crate::storage::indexed::AgentObservationSink>,
    ) -> Result<bool, String> {
        self.exists(id, mode)
            .await
            .map_err(|error| error.to_string())
    }
    async fn delete(
        &self,
        _lifecycle: &mut OplogLifecycleGuard,
        _id: &OwnedAgentId,
        _mode: AgentMode,
        _fingerprint: AgentFingerprint,
        _epoch: Option<golem_common::model::ShardEpoch>,
    ) -> Result<(), OplogError> {
        panic!("frozen stream source cannot delete oplogs")
    }
    async fn assert_owning_epoch(
        &self,
        _id: &OwnedAgentId,
        _mode: AgentMode,
        _epoch: golem_common::model::ShardEpoch,
    ) -> Result<(), OplogError> {
        panic!("frozen stream source has no writer epoch")
    }
    async fn read_exact(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        start: OplogIndex,
        count: u64,
        _observation: Option<crate::services::oplog::OplogReadObservation<'_>>,
    ) -> Result<std::collections::BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
        self.validate(id, mode)?;
        if count > 0
            && start
                .as_u64()
                .checked_add(count - 1)
                .is_none_or(|end| end > self.horizon.as_u64())
        {
            return Err(UnreadableOplog::new(
                &id.agent_id,
                OplogReadError::InvalidRange { start, count },
            ));
        }
        self.oplog.read_exact(start, count).await
    }
    async fn exists(&self, id: &OwnedAgentId, mode: AgentMode) -> Result<bool, UnreadableOplog> {
        self.validate(id, mode)?;
        Ok(true)
    }
    async fn scan_for_type(
        &self,
        _environment: &golem_common::model::environment::EnvironmentId,
        _type_id: golem_common::model::type_id::TypeId,
        _modes: Option<AgentMode>,
        _cursor: golem_common::model::ScanCursor,
        _count: u64,
    ) -> Result<ScanPage, golem_service_base::error::worker_executor::WorkerExecutorError> {
        Err(
            golem_service_base::error::worker_executor::WorkerExecutorError::runtime(
                "frozen stream source cannot scan agents",
            ),
        )
    }
    async fn upload_raw_payload(
        &self,
        _id: &OwnedAgentId,
        _mode: AgentMode,
        _data: Vec<u8>,
    ) -> Result<golem_common::model::oplog::RawOplogPayload, String> {
        Err("frozen stream source is read-only".into())
    }
    async fn download_raw_payload(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        payload: golem_common::model::oplog::PayloadId,
        hash: Vec<u8>,
    ) -> Result<Vec<u8>, String> {
        self.validate(id, mode).map_err(|error| error.to_string())?;
        self.oplog.download_raw_payload(payload, hash).await
    }
    async fn download_raw_payload_classified(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        payload: golem_common::model::oplog::PayloadId,
        hash: Vec<u8>,
    ) -> Result<Vec<u8>, RawOplogPayloadDownloadError> {
        self.validate(id, mode).map_err(|error| {
            RawOplogPayloadDownloadError::Backend(anyhow::anyhow!(error.to_string()))
        })?;
        self.oplog
            .download_raw_payload_classified(payload, hash)
            .await
    }
}

struct IndexLock {
    registry: Arc<StdMutex<HashMap<OwnedAgentId, Weak<AsyncMutex<()>>>>>,
    id: OwnedAgentId,
    inner: Arc<AsyncMutex<()>>,
}

#[derive(Clone, Copy)]
enum SessionLookup {
    Exact(OplogIndex),
    Offsets(OplogIndex),
    Latest,
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        let mut locks = self.registry.lock().unwrap();
        if Arc::strong_count(&self.inner) == 1
            && locks
                .get(&self.id)
                .is_some_and(|entry| entry.ptr_eq(&Arc::downgrade(&self.inner)))
        {
            locks.remove(&self.id);
        }
    }
}

impl StreamSessionIndexService {
    /// Reads `fields` together with the coverage marker. `fields[0]` is the marker.
    /// `decode_fields` receives the other fields. A cache miss refolds the index from the oplog
    /// and reads again.
    async fn cached_snapshot<T>(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        api_name: &'static str,
        entity_name: &'static str,
        fields: Arc<[String]>,
        decode_fields: impl Fn(&[Option<Bytes>]) -> Result<T, ProjectionError> + Sync,
    ) -> Result<(Bytes, Metadata, T), SessionError> {
        let namespace = Self::namespace(id, fingerprint);
        let mut minimum = OplogIndex::NONE;
        loop {
            let values = self
                .kv
                .with_entity("stream_session_index", api_name, entity_name)
                .get_many_raw(namespace.clone(), fields.clone())
                .await
                .map_err(|error| unanswered_index_read(&namespace, error))?;
            let expected = values[0].clone();
            let metadata = expected
                .as_deref()
                .and_then(|bytes| decode::<Metadata>(bytes).ok());
            let coverage = metadata.as_ref().map(|value| value.covered_through);
            let result = match (expected.clone(), metadata) {
                (Some(marker), Some(metadata)) => {
                    decode_fields(&values[1..]).map(|value| (marker, metadata, value))
                }
                _ => Err(ProjectionError::CacheMiss),
            };
            // A read is ready only when the marker and every row decode and the coverage is at
            // least the minimum. A refold continues with a new read, because its compare-and-set
            // can lose to another writer.
            match result {
                Err(ProjectionError::Other(error)) => return Err(*error),
                Ok(value) if coverage.is_some_and(|covered| covered >= minimum) => {
                    return Ok(value);
                }
                _ => {}
            }
            let target = refold_target(minimum, coverage);
            minimum = minimum.max(coverage.unwrap_or(minimum));
            let through = self
                .refold_and_publish(
                    id,
                    mode,
                    fingerprint,
                    target,
                    &namespace,
                    expected.as_deref(),
                )
                .await?;
            minimum = minimum.max(through);
        }
    }

    pub async fn lookup_producer_identity(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
    ) -> Result<ProducerIdentityLookup, SessionError> {
        let oplog = self.oplog.upgrade().ok_or("oplog service is unavailable")?;
        let horizon = oplog.get_last_index(id, mode, None).await?;
        self.catch_up(id, mode, fingerprint, horizon).await?;
        let (_, metadata, ()) = self
            .cached_snapshot(
                id,
                mode,
                fingerprint,
                "lookup_identity",
                "metadata",
                vec![METADATA_FIELD.into()].into(),
                |_| Ok(()),
            )
            .await?;
        if metadata.covered_through < horizon {
            return Err("producer identity coverage is unavailable".into());
        }
        Ok(ProducerIdentityLookup {
            covered_through: metadata.covered_through,
            producer_fingerprint: metadata
                .producer_fingerprint
                .ok_or("producer identity is missing from covered metadata")?,
        })
    }

    #[tracing::instrument(
        name = "stream_session_index.lookup_producer",
        level = "debug",
        skip_all
    )]
    pub async fn lookup_producer_metadata(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        keys: Vec<ProducerMetadataKey>,
    ) -> Result<(OplogIndex, Vec<Option<ProducerMetadataRow>>), SessionError> {
        let this = self.clone();
        let id = id.clone();
        join_or_park_at_runtime_shutdown(spawn_with_activity(async move {
            let oplog = this.oplog.upgrade().ok_or("oplog service is unavailable")?;
            let horizon = oplog.get_last_index(&id, mode, None).await?;
            this.catch_up_inner(&id, mode, fingerprint, horizon).await?;
            loop {
                let mut fields = vec![METADATA_FIELD.to_string()];
                for key in &keys {
                    fields.push(key.field()?);
                }
                let (expected, metadata, values) = this
                    .cached_snapshot(
                        &id,
                        mode,
                        fingerprint,
                        "lookup_producer",
                        "metadata",
                        fields.into(),
                        |values| {
                            keys.iter()
                                .zip(values)
                                .map(|(key, value)| {
                                    if matches!(key, ProducerMetadataKey::Lineage) {
                                        Ok(None)
                                    } else {
                                        value
                                            .as_deref()
                                            .map(|bytes| {
                                                ProducerMetadataRow::decode_for_key(key, bytes)
                                            })
                                            .transpose()
                                    }
                                })
                                .collect::<Result<Vec<_>, ProjectionError>>()
                        },
                    )
                    .await?;
                let covered = metadata.covered_through;
                if covered < horizon {
                    return Err("producer metadata coverage is unavailable".into());
                }
                let result = keys
                    .iter()
                    .zip(values)
                    .try_fold(Vec::with_capacity(keys.len()), |mut rows, (key, value)| {
                        let row = if matches!(key, ProducerMetadataKey::Lineage) {
                            Some(ProducerMetadataRow::Lineage(
                                metadata.stream_fork_lineage.through(covered)?,
                            ))
                        } else {
                            value
                        };
                        rows.push(row);
                        Ok::<_, SessionError>(rows)
                    })
                    .map(|rows| (covered, rows));
                let current = this
                    .kv
                    .with_entity("stream_session_index", "lookup_producer", "metadata")
                    .get_raw(Self::namespace(&id, fingerprint), METADATA_FIELD)
                    .await
                    .map_err(|error| {
                        unanswered_index_read(&Self::namespace(&id, fingerprint), error)
                    })?;
                if current.as_ref() == Some(&expected) {
                    return result;
                }
            }
        }))
        .await
        .map_err(|error| format!("producer metadata lookup task failed: {error}"))?
    }

    pub async fn lookup_resume_offset(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        key: &StreamSessionKey,
        attempt: golem_common::model::durable_stream::AttemptId,
    ) -> Result<Option<OplogIndex>, SessionError> {
        let this = self.clone();
        let id = id.clone();
        let key = key.clone();
        join_or_park_at_runtime_shutdown(spawn_with_activity(async move {
            let oplog = this.oplog.upgrade().ok_or("oplog service is unavailable")?;
            let horizon = oplog.get_last_index(&id, mode, None).await?;
            let resume_field = stream_resume_index_field(&key, attempt)?;
            loop {
                this.catch_up_inner(&id, mode, fingerprint, horizon).await?;
                let (_, metadata, offset) = this
                    .cached_snapshot(
                        &id,
                        mode,
                        fingerprint,
                        "lookup_resume",
                        "attempt",
                        vec![METADATA_FIELD.into(), resume_field.clone()].into(),
                        |values| Ok(values[0].as_deref().map(decode::<OplogIndex>).transpose()?),
                    )
                    .await?;
                if metadata.covered_through < horizon {
                    continue;
                }
                return Ok(offset.filter(|index| *index <= horizon));
            }
        }))
        .await
        .map_err(|error| format!("durable resume lookup task failed: {error}"))?
    }

    pub async fn lookup_recovery_metadata(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
    ) -> Result<DurableStreamRecoveryMetadata, SessionError> {
        let this = self.clone();
        let id = id.clone();
        join_or_park_at_runtime_shutdown(spawn_with_activity(async move {
            let oplog = this.oplog.upgrade().ok_or("oplog service is unavailable")?;
            let horizon = oplog.get_last_index(&id, mode, None).await?;
            this.catch_up_inner(&id, mode, fingerprint, horizon).await?;
            'snapshot: loop {
                let mut requested_pages = 0;
                let (covered_through, keys, consumer_deleting) = loop {
                    let mut names = vec![METADATA_FIELD.into(), "consumer-deleting".into()];
                    names.extend((0..requested_pages).map(recovery_catalogue_field));
                    let (_, metadata, (deleting, pages)) = this
                        .cached_snapshot(
                            &id,
                            mode,
                            fingerprint,
                            "read_recovery",
                            "page",
                            names.into(),
                            |fields| {
                                Ok((
                                    fields[0].as_deref().map(decode).transpose()?.flatten(),
                                    fields
                                        .iter()
                                        .skip(1)
                                        .map(|value| {
                                            value
                                                .as_deref()
                                                .map(decode::<Vec<StreamSessionKey>>)
                                                .transpose()
                                        })
                                        .collect::<Result<Vec<_>, DecodeError>>()?,
                                ))
                            },
                        )
                        .await?;
                    if metadata.covered_through < horizon {
                        return Err("recovery catalogue coverage is unavailable".into());
                    }
                    let needed_pages = metadata
                        .recovery_session_count
                        .div_ceil(RECOVERY_CATALOGUE_PAGE_SIZE);
                    if needed_pages > requested_pages {
                        requested_pages = needed_pages;
                        continue;
                    }
                    let mut keys = Vec::new();
                    pages
                        .into_iter()
                        .take(needed_pages as usize)
                        .enumerate()
                        .try_for_each(|(page, entries)| {
                            let entries = entries.ok_or("recovery catalogue page is missing")?;
                            let needed = (metadata.recovery_session_count
                                - page as u64 * RECOVERY_CATALOGUE_PAGE_SIZE)
                                .min(RECOVERY_CATALOGUE_PAGE_SIZE);
                            if entries.len() as u64 != needed {
                                return Err("recovery catalogue page does not match its coverage");
                            }
                            keys.extend(entries);
                            Ok(())
                        })?;
                    break (metadata.covered_through, keys, deleting);
                };
                let mut sessions = Vec::with_capacity(keys.len());
                for keys in keys.chunks(RECOVERY_CATALOGUE_PAGE_SIZE as usize) {
                    let mut fields = vec![METADATA_FIELD.into()];
                    fields.extend(
                        keys.iter()
                            .map(stream_control_index_field)
                            .collect::<Result<Vec<_>, _>>()?,
                    );
                    let (_, coverage, values) = this
                        .cached_snapshot(
                            &id,
                            mode,
                            fingerprint,
                            "read_recovery",
                            "session",
                            fields.into(),
                            |values| {
                                Ok(values
                                    .iter()
                                    .map(|value| {
                                        value
                                            .as_deref()
                                            .map(decode::<SessionControlMetadata>)
                                            .transpose()
                                    })
                                    .collect::<Result<Vec<_>, DecodeError>>()?)
                            },
                        )
                        .await?;
                    if coverage.covered_through != covered_through {
                        continue 'snapshot;
                    }
                    keys.iter().zip(values).try_for_each(|(key, value)| {
                        let mut control = value.ok_or("recovery catalogue session is missing")?;
                        control.advance_coverage(coverage.covered_through);
                        sessions.push((key.clone(), control));
                        Ok::<_, &str>(())
                    })?;
                }
                return Ok(DurableStreamRecoveryMetadata {
                    covered_through,
                    sessions,
                    consumer_deleting,
                });
            }
        }))
        .await
        .map_err(|error| format!("durable recovery metadata task failed: {error}"))?
    }

    async fn recovery_page<'a>(
        &self,
        namespace: &KeyValueStorageNamespace,
        pages: &'a mut HashMap<u64, Vec<StreamSessionKey>>,
        page: u64,
    ) -> Result<&'a mut Vec<StreamSessionKey>, ProjectionError> {
        if let std::collections::hash_map::Entry::Vacant(e) = pages.entry(page) {
            let keys = read_projection(
                self.kv.as_ref(),
                namespace.clone(),
                "read_recovery",
                "page",
                &recovery_catalogue_field(page),
            )
            .await?
            .unwrap_or_default();
            e.insert(keys);
        }
        Ok(pages.get_mut(&page).unwrap())
    }

    async fn update_recovery_catalogue(
        &self,
        id: &OwnedAgentId,
        namespace: &KeyValueStorageNamespace,
        controls: &mut HashMap<StreamSessionKey, SessionControlMetadata>,
        metadata: &mut Metadata,
    ) -> Result<HashMap<u64, Vec<StreamSessionKey>>, ProjectionError> {
        let mut pages = HashMap::new();
        let keys: Vec<_> = controls.keys().cloned().collect();
        for key in keys {
            let control = controls.get(&key).unwrap();
            match (control.recovery_slot(), control.needs_recovery(id, &key)) {
                (None, true) => {
                    let slot = metadata.recovery_session_count;
                    let page = self
                        .recovery_page(namespace, &mut pages, slot / RECOVERY_CATALOGUE_PAGE_SIZE)
                        .await?;
                    if page.len() as u64 != slot % RECOVERY_CATALOGUE_PAGE_SIZE {
                        return Err("recovery catalogue page does not match its coverage".into());
                    }
                    page.push(key.clone());
                    controls
                        .get_mut(&key)
                        .unwrap()
                        .assign_recovery_slot(Some(slot));
                    metadata.recovery_session_count =
                        slot.checked_add(1).ok_or("recovery catalogue overflow")?;
                }
                (Some(slot), false) => {
                    let last = metadata
                        .recovery_session_count
                        .checked_sub(1)
                        .ok_or("empty recovery catalogue has a session slot")?;
                    let moved = self
                        .recovery_page(namespace, &mut pages, last / RECOVERY_CATALOGUE_PAGE_SIZE)
                        .await?
                        .pop()
                        .ok_or("recovery catalogue tail is missing")?;
                    if slot != last {
                        let page = self
                            .recovery_page(
                                namespace,
                                &mut pages,
                                slot / RECOVERY_CATALOGUE_PAGE_SIZE,
                            )
                            .await?;
                        let entry = page
                            .get_mut((slot % RECOVERY_CATALOGUE_PAGE_SIZE) as usize)
                            .ok_or("recovery catalogue session slot is missing")?;
                        if entry != &key {
                            return Err(
                                "recovery catalogue session slot identifies another session".into(),
                            );
                        }
                        *entry = moved.clone();
                        if !controls.contains_key(&moved) {
                            let control = read_projection(
                                self.kv.as_ref(),
                                namespace.clone(),
                                "read_recovery",
                                "session",
                                &stream_control_index_field(&moved)?,
                            )
                            .await?
                            .ok_or("recovery catalogue refers to a missing session")?;
                            controls.insert(moved.clone(), control);
                        }
                        controls
                            .get_mut(&moved)
                            .unwrap()
                            .assign_recovery_slot(Some(slot));
                    } else if moved != key {
                        return Err("recovery catalogue tail identifies another session".into());
                    }
                    controls.get_mut(&key).unwrap().assign_recovery_slot(None);
                    metadata.recovery_session_count = last;
                }
                _ => {}
            }
        }
        Ok(pages)
    }

    pub async fn read_consumer_page(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        key: &StreamSessionKey,
        reader: LocalStreamReaderId,
        page: u64,
    ) -> Result<Vec<OplogIndex>, SessionError> {
        self.oplog.validate_identity(id, fingerprint)?;
        page.checked_mul(CONSUMER_JOURNAL_INDEX_PAGE_SIZE)
            .ok_or("consumer journal page overflow")?;
        let (_, _, row) = self
            .cached_snapshot(
                id,
                mode,
                fingerprint,
                "read_consumer_journal",
                "page",
                vec![
                    METADATA_FIELD.into(),
                    consumer_journal_index_field(key, reader, page)?,
                ]
                .into(),
                |values| {
                    let row = values[0]
                        .as_deref()
                        .map(decode::<Vec<OplogIndex>>)
                        .transpose()?;
                    if let Some(ref row) = row
                        && row.len() as u64 > CONSUMER_JOURNAL_INDEX_PAGE_SIZE
                    {
                        return Err("consumer journal index page exceeds its bound".into());
                    }
                    Ok(row)
                },
            )
            .await?;
        row.ok_or_else(|| "consumer journal index page is missing".into())
    }

    async fn read_consumer_page_inner(
        &self,
        namespace: &KeyValueStorageNamespace,
        key: &StreamSessionKey,
        reader: LocalStreamReaderId,
        page: u64,
    ) -> Result<Option<Vec<OplogIndex>>, ProjectionError> {
        page.checked_mul(CONSUMER_JOURNAL_INDEX_PAGE_SIZE)
            .ok_or("consumer journal page overflow")?;
        let row: Option<Vec<OplogIndex>> = read_projection(
            self.kv.as_ref(),
            namespace.clone(),
            "read_consumer_journal",
            "page",
            &consumer_journal_index_field(key, reader, page)?,
        )
        .await?;
        if let Some(ref row) = row
            && row.len() as u64 > CONSUMER_JOURNAL_INDEX_PAGE_SIZE
        {
            return Err("consumer journal index page exceeds its bound".into());
        }
        Ok(row)
    }

    pub async fn lookup_control_metadata(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        key: &StreamSessionKey,
    ) -> Result<SessionControlMetadata, SessionError> {
        let this = self.clone();
        let id = id.clone();
        let key = key.clone();
        join_or_park_at_runtime_shutdown(spawn_with_activity(async move {
            let oplog = this
                .oplog
                .upgrade()
                .ok_or_else(|| "oplog service is unavailable".to_string())?;
            let horizon = oplog.get_last_index(&id, mode, None).await?;
            this.catch_up_inner(&id, mode, fingerprint, horizon).await?;
            let lock = this.index_lock(&id);
            let _guard = lock.inner.lock().await;
            let (_, metadata, (mut snapshot, consumer_deleting)) = this
                .cached_snapshot(
                    &id,
                    mode,
                    fingerprint,
                    "lookup_control",
                    "session",
                    vec![
                        METADATA_FIELD.into(),
                        stream_control_index_field(&key)?,
                        "consumer-deleting".into(),
                    ]
                    .into(),
                    |fields| {
                        Ok((
                            fields[0]
                                .as_deref()
                                .map(decode::<SessionControlMetadata>)
                                .transpose()?
                                .unwrap_or_default(),
                            fields[1].as_deref().map(decode).transpose()?.flatten(),
                        ))
                    },
                )
                .await?;
            if metadata.covered_through < horizon {
                return Err("durable stream control metadata coverage is unavailable".into());
            }
            snapshot.restore_index_state(metadata.covered_through, consumer_deleting);
            Ok(snapshot)
        }))
        .await
        .map_err(|error| format!("durable stream metadata lookup task failed: {error}"))?
    }

    pub fn new(kv: Arc<dyn KeyValueStorage + Send + Sync>, oplog: Weak<dyn OplogService>) -> Self {
        Self {
            kv,
            oplog: IndexSource::Service(oplog),
            locks: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    pub fn new_frozen(
        oplog: Weak<dyn Oplog>,
        id: OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        horizon: OplogIndex,
    ) -> Self {
        Self {
            kv: Arc::new(InMemoryKeyValueStorage::new()),
            oplog: IndexSource::Frozen {
                oplog,
                id,
                mode,
                fingerprint,
                horizon,
            },
            locks: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    pub async fn catch_up(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        horizon: OplogIndex,
    ) -> Result<(), SessionError> {
        let this = self.clone();
        let id = id.clone();
        join_or_park_at_runtime_shutdown(spawn_with_activity(async move {
            this.catch_up_inner(&id, mode, fingerprint, horizon).await
        }))
        .await
        .map_err(|err| format!("stream session index task failed: {err}"))?
    }

    pub async fn lookup_persisted(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        horizon: OplogIndex,
        key: &InvocationId,
    ) -> Result<Option<DurableStreamSessionStatus>, SessionError> {
        let this = self.clone();
        let id = id.clone();
        let key = *key;
        join_or_park_at_runtime_shutdown(spawn_with_activity(async move {
            this.lookup_inner(&id, mode, fingerprint, &key, SessionLookup::Exact(horizon))
                .await
        }))
        .await
        .map_err(|err| format!("stream session index task failed: {err}"))?
    }

    /// Looks up only the four lifecycle oplog offsets. If storage has advanced beyond `horizon`, all
    /// attachment identity fields are discarded because they cannot be rewound from the index.
    pub async fn lookup_persisted_offsets(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        horizon: OplogIndex,
        key: &InvocationId,
    ) -> Result<Option<DurableStreamSessionStatus>, SessionError> {
        let this = self.clone();
        let id = id.clone();
        let key = *key;
        join_or_park_at_runtime_shutdown(spawn_with_activity(async move {
            this.lookup_inner(
                &id,
                mode,
                fingerprint,
                &key,
                SessionLookup::Offsets(horizon),
            )
            .await
        }))
        .await
        .map_err(|err| format!("stream session index task failed: {err}"))?
    }

    pub async fn lookup_latest(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        key: &InvocationId,
    ) -> Result<Option<DurableStreamSessionStatus>, SessionError> {
        let this = self.clone();
        let id = id.clone();
        let key = *key;
        join_or_park_at_runtime_shutdown(spawn_with_activity(async move {
            this.lookup_inner(&id, mode, fingerprint, &key, SessionLookup::Latest)
                .await
        }))
        .await
        .map_err(|err| format!("stream session index task failed: {err}"))?
    }

    pub async fn lookup_public_binding(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        route_scope: &str,
        public_session_id: &str,
    ) -> Result<Option<DurableStreamPublicBinding>, SessionError> {
        let oplog = self.oplog.upgrade().ok_or("oplog service is unavailable")?;
        let horizon = oplog.get_last_index(id, mode, None).await?;
        self.catch_up(id, mode, fingerprint, horizon).await?;
        let lock = self.index_lock(id);
        let _guard = lock.inner.lock().await;
        let (_, metadata, binding) = self
            .cached_snapshot(
                id,
                mode,
                fingerprint,
                "lookup",
                "public_binding",
                vec![
                    METADATA_FIELD.into(),
                    Self::public_binding_field(route_scope, public_session_id),
                ]
                .into(),
                |values| {
                    Ok(values[0]
                        .as_deref()
                        .map(decode::<DurableStreamPublicBinding>)
                        .transpose()?)
                },
            )
            .await?;
        if metadata.covered_through < horizon {
            return Err("stream session index coverage regressed after catch-up".into());
        }
        Ok(binding)
    }

    pub async fn clear(
        &self,
        id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> Result<(), SessionError> {
        self.oplog.validate_identity(id, fingerprint)?;
        let this = self.clone();
        let id = id.clone();
        join_or_park_at_runtime_shutdown(spawn_with_activity(async move {
            let lock = this.index_lock(&id);
            let _guard = lock.inner.lock().await;
            Self::clear_stored(this.kv.as_ref(), &id, fingerprint).await
        }))
        .await
        .map_err(|err| format!("stream session index task failed: {err}"))?
    }

    pub(super) fn namespace(
        id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> KeyValueStorageNamespace {
        KeyValueStorageNamespace::AgentDurableStreamSessionIndex {
            owned_agent_id: id.clone(),
            fingerprint,
        }
    }

    pub(super) fn field(key: &InvocationId) -> String {
        format!("{SESSION_FIELD_PREFIX}{key}")
    }

    pub(super) fn public_binding_field(route_scope: &str, public_session_id: &str) -> String {
        let identity = serde_json::to_string(&(route_scope, public_session_id))
            .expect("string tuple is serializable");
        format!("{PUBLIC_BINDING_FIELD_PREFIX}{identity}")
    }

    fn index_lock(&self, id: &OwnedAgentId) -> IndexLock {
        let mut locks = self.locks.lock().unwrap();
        let inner = locks.get(id).and_then(Weak::upgrade).unwrap_or_else(|| {
            let lock = Arc::new(AsyncMutex::new(()));
            locks.insert(id.clone(), Arc::downgrade(&lock));
            lock
        });
        IndexLock {
            registry: self.locks.clone(),
            id: id.clone(),
            inner,
        }
    }

    pub async fn clear_stored(
        kv: &(dyn KeyValueStorage + Send + Sync),
        id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> Result<(), SessionError> {
        let namespace = Self::namespace(id, fingerprint);
        loop {
            let expected = kv
                .with_entity("stream_session_index", "snapshot_clear", "metadata")
                .get_raw(namespace.clone(), METADATA_FIELD)
                .await
                .map_err(|error| unanswered_index_read(&namespace, error))?;
            let mut keys = kv
                .with("stream_session_index", "snapshot_clear")
                .keys(namespace.clone())
                .await
                .map_err(|error| unanswered_index_read(&namespace, error))?;
            if expected.is_none() && keys.is_empty() {
                return Ok(());
            }
            if !keys.iter().any(|key| key == METADATA_FIELD) {
                keys.push(METADATA_FIELD.into());
            }
            let deletions: Vec<_> = keys.iter().map(String::as_str).collect();
            if kv
                .with_entity("stream_session_index", "clear", "metadata")
                .compare_and_mutate_many_raw(
                    namespace.clone(),
                    METADATA_FIELD,
                    expected.as_deref(),
                    &[],
                    &deletions,
                    DERIVED_CACHE_EXPIRY,
                )
                .await?
            {
                return Ok(());
            }
        }
    }

    #[tracing::instrument(name = "stream_session_index.catch_up", level = "debug", skip_all)]
    async fn catch_up_inner(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        horizon: OplogIndex,
    ) -> Result<(), SessionError> {
        self.oplog.validate(id, mode, fingerprint, horizon)?;
        let lock = self.index_lock(id);
        let _guard = lock.inner.lock().await;
        let mut horizon = horizon;
        let namespace = Self::namespace(id, fingerprint);
        let oplog = self
            .oplog
            .upgrade()
            .ok_or_else(|| "oplog service is unavailable".to_string())?;
        let payload_error = |index, error| {
            UnreadableOplog::of_payload(&id.agent_id, "stream index payload", index, error)
        };
        // A covered index needs no authority lookup. An expired range supplies the boundary
        // from the same read attempt before the index skips its removed prefix.
        let mut retention = OplogRetention::FULL;
        loop {
            let mut expected = self
                .kv
                .with_entity("stream_session_index", "read", "metadata")
                .get_raw(namespace.clone(), METADATA_FIELD)
                .await
                .map_err(|error| unanswered_index_read(&namespace, error))?;
            if expected.is_none() {
                let initial = Metadata {
                    generation: Uuid::new_v4(),
                    covered_through: OplogIndex::NONE,
                    ..Default::default()
                };
                let initial = serialize(&initial)?;
                if !self
                    .kv
                    .with_entity("stream_session_index", "initialize", "metadata")
                    .compare_and_mutate_many_raw(
                        namespace.clone(),
                        METADATA_FIELD,
                        None,
                        &[(METADATA_FIELD, initial.as_slice())],
                        &[],
                        DERIVED_CACHE_EXPIRY,
                    )
                    .await
                    .inspect_err(|_err| {
                        record_derived_cache_publication_failed("durable_stream_index");
                    })?
                {
                    continue;
                }
                expected = Some(initial.into());
            }
            let Some(mut metadata) = expected
                .as_deref()
                .and_then(|bytes| decode::<Metadata>(bytes).ok())
            else {
                horizon = self
                    .refold_and_publish(
                        id,
                        mode,
                        fingerprint,
                        refold_target(horizon, None),
                        &namespace,
                        expected.as_deref(),
                    )
                    .await?;
                continue;
            };
            if metadata.covered_through >= horizon {
                return Ok(());
            }
            // A horizon below the retained start leaves nothing to index.
            let Some(chunk) = retention.chunk(metadata.covered_through.next(), horizon, 1024)
            else {
                return Ok(());
            };
            let receipt = crate::services::oplog::OplogReadReceipt::default();
            let mut entries = match oplog
                .read_exact(
                    id,
                    mode,
                    chunk.start,
                    chunk.count,
                    Some(crate::services::oplog::OplogReadObservation::Automatic(
                        &receipt,
                    )),
                )
                .await
            {
                Ok(entries) => entries,
                Err(error) if matches!(error.error, OplogReadError::Expired { retained_start } if retained_start > retention.start()) =>
                {
                    let advanced = oplog
                        .retention(
                            id,
                            mode,
                            receipt
                                .attempt()
                                .map(crate::services::oplog::OplogReadContext::Attempt),
                        )
                        .await?;
                    if advanced.start() <= retention.start() {
                        return Err(error.into());
                    }
                    retention = advanced;
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            retention = oplog
                .retention(
                    id,
                    mode,
                    receipt
                        .attempt()
                        .map(crate::services::oplog::OplogReadContext::Attempt),
                )
                .await?;
            let reader = receipt
                .attempt()
                .map(crate::services::oplog::OplogReadContext::Attempt);
            if entries.is_empty() {
                return Err(
                    format!("empty oplog range while indexing stream sessions for {id}").into(),
                );
            }
            let previously_discovered = metadata.lineage_discovered_through;
            if metadata.producer_fingerprint.is_none() {
                let create = match retention.create_read() {
                    Some(create) => {
                        oplog
                            .read_exact(id, mode, create.start, create.count, None)
                            .await?
                    }
                    None => Default::default(),
                };
                metadata.producer_fingerprint =
                    create
                        .values()
                        .chain(entries.values())
                        .find_map(|entry| match entry {
                            OplogEntry::Create { parameters, .. } => {
                                Some(AgentFingerprint(parameters.instance_id))
                            }
                            _ => None,
                        });
            }
            if let Some(fingerprint) = metadata.producer_fingerprint
                && metadata.lineage_discovered_through < horizon
            {
                let rebuild = if metadata.lineage_discovered_through == OplogIndex::NONE {
                    true
                } else if entries.keys().max().is_some_and(|index| *index >= horizon) {
                    let mut found = false;
                    for (index, entry) in
                        entries.range(metadata.lineage_discovered_through.next()..=horizon)
                    {
                        if matches!(entry, OplogEntry::Revert { .. }) {
                            found = true;
                            break;
                        }
                        if let OplogEntry::StreamSession { record, .. } = entry
                            && matches!(
                                oplog
                                    .download_payload(id, mode, record.clone())
                                    .await
                                    .map_err(|error| payload_error(*index, error))?,
                                StreamSessionRecord::ForkCut(_)
                            )
                        {
                            found = true;
                            break;
                        }
                    }
                    found
                } else {
                    StreamForkLineage::suffix_contains_fork_cut_with_reader(
                        oplog.as_ref(),
                        id,
                        mode,
                        metadata.lineage_discovered_through.next(),
                        horizon,
                        reader,
                    )
                    .await?
                };
                if rebuild {
                    metadata.stream_fork_lineage = if let IndexSource::Frozen { oplog, .. } =
                        &self.oplog
                    {
                        let open = oplog.upgrade().ok_or("frozen oplog is unavailable")?;
                        StreamForkLineage::load_at_horizon(open.as_ref(), id, fingerprint, horizon)
                            .await?
                    } else {
                        StreamForkLineage::load_from_service_with_reader(
                            oplog.as_ref(),
                            id,
                            mode,
                            fingerprint,
                            horizon,
                            reader,
                        )
                        .await?
                    };
                }
                metadata.lineage_discovered_through = horizon;
            }
            if metadata
                .stream_fork_lineage
                .cuts()
                .iter()
                .any(|(index, _)| {
                    *index > previously_discovered && metadata.covered_through != OplogIndex::NONE
                })
            {
                self.refold_and_publish(
                    id,
                    mode,
                    fingerprint,
                    refold_target(horizon, Some(metadata.covered_through)),
                    &namespace,
                    expected.as_deref(),
                )
                .await?;
                continue;
            }
            let mut physical_chunk_end = *entries.keys().max().unwrap();
            entries.retain(|index, _| {
                !metadata
                    .stream_fork_lineage
                    .deleted_regions()
                    .is_in_deleted_region(*index)
            });
            while let Some((index, OplogEntry::StreamRegistered { record, .. })) =
                entries.last_key_value()
            {
                let record = oplog
                    .download_payload(id, mode, record.clone())
                    .await
                    .map_err(|error| payload_error(*index, error))?;
                if !matches!(
                    record.coordinate,
                    golem_common::model::durable_stream::StreamRegistrationRecordCoordinate::Nested { .. }
                ) || physical_chunk_end >= horizon
                {
                    break;
                }
                let next_index = physical_chunk_end.next();
                let next = oplog.read_exact(id, mode, next_index, 1, None).await?;
                if next.is_empty() {
                    return Err(
                        "missing enclosing item while extending producer metadata chunk".into(),
                    );
                }
                physical_chunk_end = next_index;
                entries.extend(next.into_iter().filter(|(index, _)| {
                    !metadata
                        .stream_fork_lineage
                        .deleted_regions()
                        .is_in_deleted_region(*index)
                }));
            }
            if let Some((marker, _)) = metadata
                .stream_fork_lineage
                .cuts()
                .iter()
                .find(|(index, _)| entries.contains_key(index))
            {
                let marker_is_first = entries
                    .first_key_value()
                    .is_some_and(|(index, _)| index == marker);
                entries.retain(|index, _| {
                    if marker_is_first {
                        index == marker
                    } else {
                        index < marker
                    }
                });
                physical_chunk_end = *entries.keys().max().unwrap();
            }
            let fields = async {
                let producer_fields = if let Some(fingerprint) = metadata.producer_fingerprint {
                    project_producer_metadata(
                        self.kv.as_ref(),
                        namespace.clone(),
                        oplog.as_ref(),
                        id,
                        mode,
                        fingerprint,
                        retention,
                        &entries,
                        &metadata.stream_fork_lineage,
                    )
                    .await?
                } else {
                    ProducerMetadataProjection::default()
                };
                let mut updates = HashMap::<InvocationId, DurableStreamSessionStatus>::new();
                let mut public_bindings =
                    HashMap::<String, Option<DurableStreamPublicBinding>>::new();
                let mut controls = HashMap::<StreamSessionKey, SessionControlMetadata>::new();
                let mut journal_pages = HashMap::<String, Vec<OplogIndex>>::new();
                let mut resume_offsets = HashMap::<String, OplogIndex>::new();
                let mut consumer_deleting = None;
                for (idx, entry) in &entries {
                    if let OplogEntry::PendingAgentInvocation {
                        invocation_id: idempotency_key, ..
                    } = entry
                    {
                        if !updates.contains_key(idempotency_key) {
                            let old: Option<DurableStreamSessionStatus> = read_projection(
                                self.kv.as_ref(), namespace.clone(), "read", "session", &Self::field(idempotency_key),
                            ).await?;
                            if let Some(old) = old {
                                updates.insert(*idempotency_key, old);
                            }
                        }
                        if let Some(status) = updates.get_mut(idempotency_key) {
                            status.apply_pending_invocation(*idx, idempotency_key);
                        }
                        continue;
                    }
                    if let OplogEntry::AgentInvocationFailed { invocation_id, .. } = entry {
                        metadata.session_invocations.remove(invocation_id);
                        continue;
                    }
                    if let OplogEntry::AgentInvocationReturned { invocation_id, .. }
                    | OplogEntry::AgentInvocationFinished { invocation_id, .. } = entry {
                        let has_session = if matches!(entry, OplogEntry::AgentInvocationFinished { .. }) {
                            metadata.session_invocations.remove(invocation_id)
                        } else {
                            metadata.session_invocations.contains(invocation_id)
                        };
                        if !has_session {
                            continue;
                        }
                        let fingerprint = metadata.producer_fingerprint.ok_or("invocation result requires producer fingerprint metadata")?;
                        let key = StreamRegistrationInvocation::Local(*invocation_id).qualify(id.environment_id, &id.agent_id, fingerprint);
                        if !updates.contains_key(invocation_id) {
                            let old: Option<DurableStreamSessionStatus> = read_projection(
                                self.kv.as_ref(), namespace.clone(), "read", "session", &Self::field(invocation_id),
                            ).await?;
                            if let Some(old) = old { updates.insert(*invocation_id, old); }
                        }
                        if let Some(status) = updates.get_mut(invocation_id) {
                            status.apply_invocation_result(*idx, *invocation_id);
                        }
                        if !controls.contains_key(&key) {
                            let old: Option<SessionControlMetadata> = read_projection(
                                self.kv.as_ref(), namespace.clone(), "read_control", "session", &stream_control_index_field(&key)?,
                            ).await?;
                            controls.insert(key.clone(), old.unwrap_or_default());
                        }
                        let bindings = if let OplogEntry::AgentInvocationReturned { result, .. } = entry {
                            oplog.download_payload(id, mode, result.clone()).await.map_err(|error| payload_error(*idx, error))?.stream_bindings
                        } else { Vec::new() };
                        controls.get_mut(&key).unwrap().apply_invocation_returned(*idx, &bindings);
                        continue;
                    }
                    let OplogEntry::StreamSession { record, .. } = entry else {
                        continue;
                    };
                    let producer_fingerprint = metadata.producer_fingerprint.ok_or_else(|| {
                        "stream session records require producer fingerprint metadata".to_string()
                    })?;
                    let decoded;
                    let record = match record {
                        OplogPayload::Inline(value) => value.as_ref(),
                        OplogPayload::SerializedInline {
                            cached: Some(value),
                            ..
                        }
                        | OplogPayload::External {
                            cached: Some(value),
                            ..
                        } => value.as_ref(),
                        OplogPayload::SerializedInline {
                            bytes,
                            cached: None,
                        } => {
                            decoded = decode(bytes).map_err(|error| payload_error(*idx, OplogPayloadDownloadError::Corrupt(anyhow::Error::new(error))))?;
                            &decoded
                        }
                        OplogPayload::External { cached: None, .. } => {
                            decoded = oplog.download_payload(id, mode, record.clone()).await.map_err(|error| payload_error(*idx, error))?;
                            &decoded
                        }
                    };
                    if let StreamSessionRecord::ExportForkInitialized(record) = record {
                        metadata
                            .export_fork_initialized_sessions
                            .insert(record.session_key);
                    }
                    if let StreamSessionRecord::ForkCut(cut) = record {
                        for key in metadata.export_fork_initialized_sessions.clone() {
                            if let std::collections::hash_map::Entry::Vacant(entry) = updates.entry(key) {
                                let status: Option<DurableStreamSessionStatus> = read_projection(
                                    self.kv.as_ref(), namespace.clone(), "read", "session", &Self::field(&key),
                                ).await?;
                                if let Some(status) = status {
                                    entry.insert(status);
                                }
                            }
                            if let Some(status) = updates.get_mut(&key) {
                                status.apply_record(*idx, record);
                            }
                        }
                        if let Some(fork) = producer_fields.fork.as_ref() {
                            for key in &fork.sessions {
                                let old = if let Some(control) = controls.remove(key) {
                                    control
                                } else {
                                    read_projection(
                                        self.kv.as_ref(), namespace.clone(), "read_control", "session", &stream_control_index_field(key)?,
                                    )
                                        .await?
                                        .unwrap_or_default()
                                };
                                let mut projected = old.for_fork(cut)?;
                                projected.assign_recovery_slot(old.recovery_slot());
                                controls.insert(key.clone(), projected);
                                if let std::collections::hash_map::Entry::Vacant(entry) = updates.entry(key.idempotency_key) {
                                    let status: Option<DurableStreamSessionStatus> = read_projection(
                                        self.kv.as_ref(), namespace.clone(), "read", "session", &Self::field(&key.idempotency_key),
                                    ).await?;
                                    if let Some(status) = status {
                                        entry.insert(status);
                                    }
                                }
                                if let Some(status) = updates.get_mut(&key.idempotency_key) {
                                    status.apply_record(*idx, record);
                                }
                            }
                        }
                        consumer_deleting = Some(None);
                        continue;
                    }
                    if metadata.stream_fork_lineage.resets_control(*idx, record) {
                        continue;
                    }
                    let inherited = metadata
                        .stream_fork_lineage
                        .cuts()
                        .iter()
                        .rev()
                        .find(|(_, cut)| cut.revert.is_none())
                        .is_some_and(|(marker, _)| idx < marker);
                    let public_session_id = if inherited {
                        None
                    } else {
                        match record {
                            StreamSessionRecord::Attached(record) => {
                                record.acceptance.route_scope.as_ref().map(|scope| Self::public_binding_field(scope, &record.acceptance.public_session_id))
                            }
                            StreamSessionRecord::ExportForkInitialized(record) => {
                                Some(Self::public_binding_field(&record.route_scope, &record.public_session_id))
                            }
                            StreamSessionRecord::ExpiryRefreshed(record) => {
                                Some(Self::public_binding_field(&record.route_scope, &record.public_session_id))
                            }
                            StreamSessionRecord::Expired(record) => {
                                Some(Self::public_binding_field(&record.route_scope, &record.public_session_id))
                            }
                            _ => None,
                        }
                    };
                    if let Some(public_session_id) = public_session_id {
                        if !public_bindings.contains_key(&public_session_id) {
                            let old = read_projection(
                                self.kv.as_ref(), namespace.clone(), "read", "public_binding", &public_session_id,
                            ).await?;
                            public_bindings.insert(public_session_id.clone(), old);
                        }
                        let current = public_bindings
                            .get(&public_session_id)
                            .and_then(Option::as_ref);
                        let binding = DurableStreamPublicBinding::fold(current, record);
                        public_bindings.insert(public_session_id.clone(), binding);
                    }
                    if let StreamSessionRecord::ConsumerDeleting(record) = record {
                        consumer_deleting = Some(Some(record.clone()));
                    }
                    if let StreamSessionRecord::ResumeAttempt(record) = record {
                        let field = stream_resume_index_field(
                            &StreamSessionKey {
                                callee_environment_id: id.environment_id,
                                callee: id.agent_id,
                                callee_fingerprint: producer_fingerprint,
                                idempotency_key: record.session_key,
                            },
                            record.attempt.attempt_id,
                        )?;
                        if let std::collections::hash_map::Entry::Vacant(entry) =
                            resume_offsets.entry(field)
                        {
                            let old: Option<OplogIndex> = read_projection(
                                self.kv.as_ref(), namespace.clone(), "read_resume", "attempt", entry.key(),
                            ).await?;
                            entry.insert(old.unwrap_or(*idx));
                        }
                    }
                    for key in crate::worker::stream_session_record_keys(
                        record,
                        id.environment_id,
                        &id.agent_id,
                        producer_fingerprint,
                    ) {
                        if !controls.contains_key(&key) {
                            let old: Option<SessionControlMetadata> = read_projection(
                                self.kv.as_ref(), namespace.clone(), "read_control", "session", &stream_control_index_field(&key)?,
                            ).await?;
                            controls.insert(key.clone(), old.unwrap_or_default());
                        }
                        let control = controls.get_mut(&key).unwrap();
                        let reader = match record {
                            StreamSessionRecord::ConsumerItemValue(record) => {
                                Some(record.reader_id)
                            }
                            StreamSessionRecord::ConsumerTerminal(record)
                            | StreamSessionRecord::ConsumerOutcome(record) => {
                                Some(record.reader_id)
                            }
                            StreamSessionRecord::SourceUnavailable(record) => {
                                Some(record.reader_id)
                            }
                            _ => None,
                        };
                        if let Some(reader) = reader {
                            let count = control.consumer_record_count(reader);
                            let field = consumer_journal_index_field(
                                &key,
                                reader,
                                count / CONSUMER_JOURNAL_INDEX_PAGE_SIZE,
                            )?;
                            if !journal_pages.contains_key(&field) {
                                let old = self.read_consumer_page_inner(&namespace, &key, reader, count / CONSUMER_JOURNAL_INDEX_PAGE_SIZE).await?;
                                journal_pages.insert(field.clone(), old.unwrap_or_default());
                            }
                            let page = journal_pages.get_mut(&field).unwrap();
                            if page.len() as u64 != count % CONSUMER_JOURNAL_INDEX_PAGE_SIZE {
                                return Err(
                                    "consumer journal index page does not match its coverage"
                                        .into(),
                                );
                            }
                            page.push(*idx);
                        }
                        control.apply(
                            *idx,
                            &key,
                            record,
                            id.environment_id,
                            &id.agent_id,
                            producer_fingerprint,
                        );
                    }
                    let Some(key) = record.local_session_key().cloned() else {
                        continue;
                    };
                    if let std::collections::hash_map::Entry::Vacant(entry) = updates.entry(key) {
                        let old: Option<DurableStreamSessionStatus> = read_projection(
                            self.kv.as_ref(), namespace.clone(), "read", "session", &Self::field(&key),
                        ).await?;
                        entry.insert(old.unwrap_or_default());
                    }
                    let status = updates.get_mut(&key).unwrap();
                    let had_lifecycle = status.first_prepared.is_some()
                        || status.initial_attachment_epoch.is_some()
                        || status.export_fork_initialized;
                    if let StreamSessionRecord::Attached(attached) = record
                        && status.lifecycle_error.is_none()
                        && status.validated_initial_pending_invocation.is_none()
                    {
                        if !status.validate_initial_attachment_reference(*idx, attached) {
                            continue;
                        }
                        let persisted_referent;
                        let referent = if let Some(entry) =
                            entries.get(&attached.pending_invocation_oplog_index)
                        {
                            Some(entry)
                        } else {
                            persisted_referent = oplog
                                .read_exact(
                                    id,
                                    mode,
                                    attached.pending_invocation_oplog_index,
                                    1,
                                    None,
                                )
                                .await?;
                            persisted_referent.get(&attached.pending_invocation_oplog_index)
                        };
                        match referent {
                            Some(OplogEntry::PendingAgentInvocation {
                                invocation_id: idempotency_key, ..
                            }) => status.apply_pending_invocation(
                                attached.pending_invocation_oplog_index,
                                idempotency_key,
                            ),
                            _ => {
                                status.lifecycle_error = Some(
                                    "durable Attached record references a missing or invalid pending invocation"
                                        .into(),
                                )
                            }
                        }
                    }
                    if status.first_prepared.is_some()
                        || status.initial_attachment_epoch.is_some()
                        || status.export_fork_initialized
                        || matches!(
                            record,
                            StreamSessionRecord::Prepared(_)
                                | StreamSessionRecord::Attached(_)
                                | StreamSessionRecord::ExportForkInitialized(_)
                        )
                    {
                        status.apply_record(*idx, record);
                    }
                    if !had_lifecycle
                        && status.lifecycle_error.is_none()
                        && (status.first_prepared.is_some()
                            || status.initial_attachment_epoch.is_some()
                            || status.export_fork_initialized)
                    {
                        metadata.session_invocations.insert(key);
                    }
                }
                let recovery_pages = self
                    .update_recovery_catalogue(id, &namespace, &mut controls, &mut metadata)
                    .await?;
                metadata.covered_through = physical_chunk_end;
                let mut fields: Vec<(String, Vec<u8>)> = updates
                    .into_iter()
                    .filter(|(_, value)| {
                        value.first_prepared.is_some() || value.initial_attachment_epoch.is_some() || value.export_fork_initialized
                    })
                    .map(|(key, value)| Ok((Self::field(&key), serialize(&value)?)))
                    .collect::<Result<_, SessionError>>()?;
                for (public_session_id, binding) in public_bindings {
                    if let Some(binding) = binding {
                        fields.push((
                            public_session_id,
                            serialize(&binding)?,
                        ));
                    }
                }
                fields.extend(producer_fields.rows);
                for (key, value) in controls {
                    fields.push((stream_control_index_field(&key)?, serialize(&value)?));
                }
                for (field, page) in journal_pages {
                    fields.push((field, serialize(&page)?));
                }
                for (field, offset) in resume_offsets {
                    fields.push((field, serialize(&offset)?));
                }
                for (page, keys) in recovery_pages {
                    fields.push((recovery_catalogue_field(page), serialize(&keys)?));
                }
                if let Some(record) = consumer_deleting {
                    fields.push(("consumer-deleting".into(), serialize(&record)?));
                }
                fields.push((METADATA_FIELD.into(), serialize(&metadata)?));
                Ok::<_, ProjectionError>(fields)
            }
            .await;
            let fields = match fields {
                Ok(fields) => fields,
                Err(ProjectionError::CacheMiss) => {
                    self.refold_and_publish(
                        id,
                        mode,
                        fingerprint,
                        refold_target(horizon, Some(metadata.covered_through)),
                        &namespace,
                        expected.as_deref(),
                    )
                    .await?;
                    continue;
                }
                Err(ProjectionError::Other(error)) => {
                    // Separate row reads may straddle another executor's atomic update.
                    let current = self
                        .kv
                        .with_entity("stream_session_index", "read", "metadata")
                        .get_raw(namespace.clone(), METADATA_FIELD)
                        .await
                        .map_err(|error| unanswered_index_read(&namespace, error))?;
                    if current == expected {
                        return Err(*error);
                    }
                    continue;
                }
            };
            let refs: Vec<_> = fields
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_slice()))
                .collect();
            self.kv
                .with_entity("stream_session_index", "advance", "session")
                .compare_and_mutate_many_raw(
                    namespace.clone(),
                    METADATA_FIELD,
                    expected.as_deref(),
                    &refs,
                    &[],
                    DERIVED_CACHE_EXPIRY,
                )
                .await
                .inspect_err(|_err| {
                    record_derived_cache_publication_failed("durable_stream_index");
                })?;
            // Reload after either winning the CAS or observing another executor's progress.
        }
    }

    async fn refold_and_publish(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        target: RefoldTarget,
        namespace: &KeyValueStorageNamespace,
        expected: Option<&[u8]>,
    ) -> Result<OplogIndex, SessionError> {
        let horizon = match target {
            RefoldTarget::Through(covered) => covered,
            RefoldTarget::CommittedTail { minimum } => {
                let oplog = self.oplog.upgrade().ok_or("oplog service is unavailable")?;
                minimum.max(oplog.get_last_index(id, mode, None).await?)
            }
        };
        let scratch: Arc<dyn KeyValueStorage + Send + Sync> =
            Arc::new(InMemoryKeyValueStorage::new());
        let scratch_service = Self {
            kv: scratch.clone(),
            oplog: self.oplog.clone(),
            locks: Arc::new(StdMutex::new(HashMap::new())),
        };
        Box::pin(scratch_service.catch_up_inner(id, mode, fingerprint, horizon)).await?;

        let scratch_keys = scratch
            .with("stream_session_index", "refold_read")
            .keys(namespace.clone())
            .await
            .map_err(|error| unanswered_index_read(namespace, error))?;
        let scratch_values = scratch
            .with_entity("stream_session_index", "refold_read", "session")
            .get_many_raw(namespace.clone(), scratch_keys.clone().into())
            .await
            .map_err(|error| unanswered_index_read(namespace, error))?;
        let retained = scratch_keys.iter().cloned().collect::<HashSet<_>>();
        let old_keys = self
            .kv
            .with("stream_session_index", "refold_publish")
            .keys(namespace.clone())
            .await
            .map_err(|error| unanswered_index_read(namespace, error))?;
        let deletes = old_keys
            .iter()
            .filter(|key| !retained.contains(*key))
            .map(String::as_str)
            .collect::<Vec<_>>();
        let pairs = scratch_keys
            .iter()
            .zip(scratch_values.iter())
            .map(|(key, value)| {
                Ok((
                    key.as_str(),
                    value
                        .as_deref()
                        .ok_or("scratch stream index row is missing")?,
                ))
            })
            .collect::<Result<Vec<_>, SessionError>>()?;
        self.kv
            .with_entity("stream_session_index", "refold_publish", "session")
            .compare_and_mutate_many_raw(
                namespace.clone(),
                METADATA_FIELD,
                expected,
                &pairs,
                &deletes,
                DERIVED_CACHE_EXPIRY,
            )
            .await?;
        // The next read uses shared storage, whether the CAS won or lost.
        Ok(horizon)
    }

    /// Folds the snapshot of an exact lookup in private storage. The shared index keeps its
    /// coverage.
    async fn scratch_lookup(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        key: &InvocationId,
        lookup: SessionLookup,
    ) -> Result<Option<DurableStreamSessionStatus>, SessionError> {
        let scratch = Self {
            kv: Arc::new(InMemoryKeyValueStorage::new()),
            oplog: self.oplog.clone(),
            locks: Arc::new(StdMutex::new(HashMap::new())),
        };
        Box::pin(scratch.lookup_in(id, mode, fingerprint, key, lookup, false)).await
    }

    async fn lookup_inner(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        key: &InvocationId,
        lookup: SessionLookup,
    ) -> Result<Option<DurableStreamSessionStatus>, SessionError> {
        self.lookup_in(id, mode, fingerprint, key, lookup, true)
            .await
    }

    /// With `private_fold`, an exact lookup that the shared index cannot answer at its horizon
    /// folds the horizon in private storage. Only coverage that was already above the horizon
    /// when the lookup began is an error.
    #[tracing::instrument(name = "stream_session_index.lookup", level = "debug", skip_all)]
    async fn lookup_in(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        key: &InvocationId,
        lookup: SessionLookup,
        private_fold: bool,
    ) -> Result<Option<DurableStreamSessionStatus>, SessionError> {
        let horizon = match lookup {
            SessionLookup::Exact(horizon) | SessionLookup::Offsets(horizon) => horizon,
            SessionLookup::Latest => {
                self.oplog
                    .upgrade()
                    .ok_or_else(|| "oplog service is unavailable".to_string())?
                    .get_last_index(id, mode, None)
                    .await?
            }
        };
        let namespace = Self::namespace(id, fingerprint);
        let exact = matches!(lookup, SessionLookup::Exact(_));
        if exact && private_fold {
            let marker = self
                .kv
                .with_entity("stream_session_index", "read", "metadata")
                .get_raw(namespace.clone(), METADATA_FIELD)
                .await
                .map_err(|error| unanswered_index_read(&namespace, error))?;
            match marker.map(|bytes| decode::<Metadata>(&bytes)) {
                // A refold of an unreadable coverage rebuilds through the committed tail, which
                // can be above the horizon and can fail on an entry above it. Other reads repair
                // the shared index.
                Some(Err(_)) => {
                    return self
                        .scratch_lookup(id, mode, fingerprint, key, lookup)
                        .await;
                }
                Some(Ok(metadata)) if metadata.covered_through > horizon => {
                    return Err("stream session index is newer than the requested horizon".into());
                }
                _ => {}
            }
        }
        let snapshot = async {
            self.catch_up_inner(id, mode, fingerprint, horizon).await?;
            let lock = self.index_lock(id);
            let _guard = lock.inner.lock().await;
            self.cached_snapshot(
                id,
                mode,
                fingerprint,
                "lookup",
                "session",
                vec![METADATA_FIELD.into(), Self::field(key)].into(),
                |values| {
                    Ok(values[0]
                        .as_deref()
                        .map(decode::<DurableStreamSessionStatus>)
                        .transpose()?)
                },
            )
            .await
        }
        .await;
        let (_, metadata, value) = match snapshot {
            // The shared index can fail on history above the horizon, for example when its
            // coverage became unreadable after the probe and its repair reads the committed tail.
            Err(SessionError::Unreadable(_)) if exact && private_fold => {
                return self
                    .scratch_lookup(id, mode, fingerprint, key, lookup)
                    .await;
            }
            snapshot => snapshot?,
        };
        if metadata.covered_through < horizon {
            return Err("stream session index coverage regressed after catch-up".into());
        }
        if metadata.covered_through > horizon && exact {
            // The coverage was not above the horizon when the lookup began: a repair or another
            // writer moved it past the horizon since.
            if private_fold {
                return self
                    .scratch_lookup(id, mode, fingerprint, key, lookup)
                    .await;
            }
            return Err("stream session index is newer than the requested horizon".into());
        }
        let Some(mut value) = value else {
            return Ok(None);
        };
        if matches!(lookup, SessionLookup::Offsets(_)) {
            for field in [
                &mut value.first_prepared,
                &mut value.prepared,
                &mut value.invocation_result,
                &mut value.finished,
                &mut value.validated_initial_pending_invocation,
            ] {
                if field.is_some_and(|idx| idx > horizon) {
                    *field = None;
                }
            }
            if metadata.covered_through > horizon {
                value.session_key = None;
                value.prepared_attempt_id = None;
                value.initial_attachment_epoch = None;
                value.initial_attachment_attempt_id = None;
                value.initial_pending_invocation_oplog_index = None;
                value.validated_initial_pending_invocation = None;
                value.attachment_epoch = None;
                value.attachment_attempt_id = None;
                value.attachment_attached = None;
                value.lifecycle_error = None;
                value.public_session_id = None;
                value.route_scope = None;
                value.expiry_policy =
                    golem_common::model::durable_stream::StreamSessionExpiryPolicy::None;
                value.expiry_deadline_millis = None;
                value.expired = false;
                value.export_fork_initialized = false;
                value.export_source_invocation = None;
            }
        }
        Ok((value.first_prepared.is_some()
            || value.initial_attachment_epoch.is_some()
            || value.export_fork_initialized)
            .then_some(value))
    }
}

#[cfg(test)]
mod tests;

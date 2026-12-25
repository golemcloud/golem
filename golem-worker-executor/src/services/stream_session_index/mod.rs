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
use crate::services::oplog::{
    OplogPayloadDownloadError, OplogService, OplogServiceOps, UnreadableOplog,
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
use golem_common::model::agent::{AgentMode, InvocationPayloadRef};
use golem_common::model::oplog::{OplogEntry, OplogIndex, OplogPayload};
use golem_common::model::{
    AgentFingerprint, DurableStreamSessionStatus, InvocationId, OwnedAgentId,
};
use golem_common::serialization::{DecodeError, decode, serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

pub(super) const METADATA_FIELD: &str = "coverage";
const SESSION_FIELD_PREFIX: &str = "session:";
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

/// The last ordinal is inclusive so a partially consumed packed read still blocks disposal.
#[derive(Clone, Copy, Debug, desert_rust::BinaryCodec)]
pub struct ConsumerPosition {
    pub index: OplogIndex,
    pub guest_last_ordinal: Option<u64>,
}

impl ConsumerPosition {
    pub fn new(index: OplogIndex, record: &StreamSessionRecord) -> Self {
        use golem_common::model::durable_stream::StreamConsumerObservation;
        let guest_last_ordinal = match record {
            StreamSessionRecord::ConsumerItemValue(value)
                if matches!(value.observation, StreamConsumerObservation::Guest { .. }) =>
            {
                value
                    .consumer_read_ordinal
                    .checked_add(value.logical_item_count() as u64 - 1)
            }
            StreamSessionRecord::ConsumerTerminal(terminal)
                if matches!(
                    terminal.observation,
                    StreamConsumerObservation::Guest { .. }
                ) =>
            {
                Some(terminal.consumer_read_ordinal)
            }
            _ => None,
        };
        Self {
            index,
            guest_last_ordinal,
        }
    }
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

pub struct SessionFoldRead(());

#[derive(Clone, Debug)]
pub struct StreamSessionIndexService {
    kv: Arc<dyn KeyValueStorage + Send + Sync>,
    oplog: Weak<dyn OplogService>,
    locks: Arc<StdMutex<HashMap<OwnedAgentId, Weak<AsyncMutex<()>>>>>,
    scratch: Option<Arc<tokio::sync::SemaphorePermit<'static>>>,
}

// Refold publication is a single CAS. Reserve for both the private rows and the copy
// read for publication. Never wait for another fold while holding an index lock.
static REFOLDS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
const REFOLD_BYTES: usize = 64 * 1024 * 1024;

#[derive(Default)]
struct RefoldRows {
    sizes: HashMap<String, usize>,
    bytes: usize,
}

impl RefoldRows {
    fn account(
        &mut self,
        fields: &[(String, Vec<u8>)],
        removals: &HashSet<String>,
    ) -> Result<(), SessionError> {
        for key in removals {
            self.bytes -= self.sizes.remove(key).unwrap_or_default();
        }
        for (key, value) in fields {
            // Include the namespace prefix and the per-row directory, not just the payload.
            let size = value.len() + 2 * key.len() + 512;
            let previous = self.sizes.insert(key.clone(), size).unwrap_or_default();
            self.bytes = self.bytes - previous + size;
            if self.bytes > REFOLD_BYTES {
                return Err(format!(
                    "stream index refold needs {} bytes, limit {REFOLD_BYTES}",
                    self.bytes
                )
                .into());
            }
        }
        Ok(())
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
        let horizon = oplog.get_last_index(id, mode).await?;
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
            let horizon = oplog.get_last_index(&id, mode).await?;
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
            let horizon = oplog.get_last_index(&id, mode).await?;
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
            let horizon = oplog.get_last_index(&id, mode).await?;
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

    /// Fetch only retained stream payload references. Deleted observations can still be the
    /// original of a visible re-observation, but never appear in the reader's position pages.
    pub async fn session_payloads(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        positions: &[OplogIndex],
    ) -> Result<Vec<OplogPayload<StreamSessionRecord>>, SessionError> {
        let oplog = self.oplog.upgrade().ok_or("oplog service is unavailable")?;
        let retention = oplog.retention(id, mode).await?;
        let mut fields = vec![METADATA_FIELD.into()];
        for index in positions {
            retention.check_agent_from(&id.agent_id, *index)?;
            fields.push(format!("session-record:{index}"));
        }
        if let Some(&horizon) = positions.iter().max() {
            self.catch_up(id, mode, fingerprint, horizon).await?;
        }
        let (_, metadata, records) = self
            .cached_snapshot(
                id,
                mode,
                fingerprint,
                "read_session",
                "payload",
                fields.into(),
                |values| {
                    values
                        .iter()
                        .map(|value| {
                            let bytes = value
                                .as_deref()
                                .ok_or("session metadata points at a non-session record")?;
                            Ok(decode(bytes)?)
                        })
                        .collect()
                },
            )
            .await?;
        if positions
            .iter()
            .any(|index| *index > metadata.covered_through)
        {
            return Err("session record exceeds index coverage".into());
        }
        Ok(records)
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
        Ok(self
            .consumer_positions(id, mode, fingerprint, key, reader, page)
            .await?
            .into_iter()
            .map(|position| position.index)
            .collect())
    }

    pub async fn consumer_positions(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        key: &StreamSessionKey,
        reader: LocalStreamReaderId,
        page: u64,
    ) -> Result<Vec<ConsumerPosition>, SessionError> {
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
                        .map(decode::<Vec<ConsumerPosition>>)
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
    ) -> Result<Option<Vec<ConsumerPosition>>, ProjectionError> {
        page.checked_mul(CONSUMER_JOURNAL_INDEX_PAGE_SIZE)
            .ok_or("consumer journal page overflow")?;
        let row: Option<Vec<ConsumerPosition>> = read_projection(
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
            let horizon = oplog.get_last_index(&id, mode).await?;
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
            oplog,
            locks: Arc::new(StdMutex::new(HashMap::new())),
            scratch: None,
        }
    }

    fn private_fold(&self) -> Result<Self, SessionError> {
        if self.scratch.is_some() {
            return Err("a private stream index fold cannot refold itself".into());
        }
        let permit = REFOLDS
            .try_acquire()
            .map_err(|_| SessionError::RecoveryRequired)?;
        let mut service = Self::new(Arc::new(InMemoryKeyValueStorage::new()), self.oplog.clone());
        service.scratch = Some(Arc::new(permit));
        Ok(service)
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

    /// Queued methods can attach before Prepared, across a commit boundary.
    pub async fn lookup_pending(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        horizon: OplogIndex,
        key: &InvocationId,
    ) -> Result<Option<(OplogIndex, InvocationPayloadRef)>, SessionError> {
        self.catch_up(id, mode, fingerprint, horizon).await?;
        let (_, metadata, pending) = self
            .cached_snapshot(
                id,
                mode,
                fingerprint,
                "lookup",
                "pending",
                vec![METADATA_FIELD.into(), format!("pending:{key}")].into(),
                |values| Ok(values[0].as_deref().map(decode).transpose()?),
            )
            .await?;
        if metadata.covered_through != horizon {
            return Err(
                "pending stream request coverage differs from the requested horizon".into(),
            );
        }
        Ok(pending)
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

    pub async fn clear(
        &self,
        id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> Result<(), SessionError> {
        let this = self.clone();
        let id = id.clone();
        join_or_park_at_runtime_shutdown(spawn_with_activity(async move {
            let lock = this.index_lock(&id);
            let _guard = lock.inner.lock().await;
            this.clear_inner(&id, fingerprint).await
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

    async fn clear_inner(
        &self,
        id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> Result<(), SessionError> {
        let namespace = Self::namespace(id, fingerprint);
        loop {
            let expected = self
                .kv
                .with_entity("stream_session_index", "snapshot_clear", "metadata")
                .get_raw(namespace.clone(), METADATA_FIELD)
                .await
                .map_err(|error| unanswered_index_read(&namespace, error))?;
            let mut keys = self
                .kv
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
            if self
                .kv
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
        // The index covers the retained oplog: the entries before its start are gone. The
        // `Create` entry is kept below the start, and names the producer.
        let retention = oplog.retention(id, mode).await?;
        let mut rows = self.scratch.as_ref().map(|_| RefoldRows::default());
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
            let mut entries = oplog
                .read_exact(
                    &SessionFoldRead(()).into(),
                    id,
                    mode,
                    chunk.start,
                    chunk.count,
                )
                .await?;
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
                            .read_exact(
                                &SessionFoldRead(()).into(),
                                id,
                                mode,
                                create.start,
                                create.count,
                            )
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
                    StreamForkLineage::suffix_contains_fork_cut(
                        oplog.as_ref(),
                        id,
                        mode,
                        metadata.lineage_discovered_through.next(),
                        horizon,
                    )
                    .await?
                };
                if rebuild {
                    metadata.stream_fork_lineage = StreamForkLineage::load_from_service(
                        oplog.as_ref(),
                        id,
                        mode,
                        fingerprint,
                        horizon,
                    )
                    .await?;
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
            let mut originals = Vec::new();
            entries.retain(|index, entry| {
                let deleted = metadata
                    .stream_fork_lineage
                    .deleted_regions()
                    .is_in_deleted_region(*index);
                if deleted && matches!(entry, OplogEntry::StreamSession { .. }) {
                    originals.push((*index, entry.clone()));
                }
                !deleted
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
                let next = oplog
                    .read_exact(&SessionFoldRead(()).into(), id, mode, next_index, 1)
                    .await?;
                if next.is_empty() {
                    return Err(
                        "missing enclosing item while extending producer metadata chunk".into(),
                    );
                }
                physical_chunk_end = next_index;
                entries.extend(next.into_iter().filter(|(index, entry)| {
                    let deleted = metadata
                        .stream_fork_lineage
                        .deleted_regions()
                        .is_in_deleted_region(*index);
                    if deleted && matches!(entry, OplogEntry::StreamSession { .. }) {
                        originals.push((*index, entry.clone()));
                    }
                    !deleted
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
            entries.extend(
                originals
                    .into_iter()
                    .filter(|(index, _)| *index <= physical_chunk_end),
            );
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
                let mut pending = HashMap::new();
                let mut removals = HashSet::new();
                let mut controls = HashMap::<StreamSessionKey, SessionControlMetadata>::new();
                let mut journal_pages = HashMap::<String, Vec<ConsumerPosition>>::new();
                let mut resume_offsets = HashMap::<String, OplogIndex>::new();
                let mut consumer_deleting = None;
                let mut payloads = Vec::new();
                for (idx, entry) in &entries {
                    if let OplogEntry::StreamSession { record, .. } = entry {
                        payloads.push((
                            format!("session-record:{idx}"),
                            serialize(&record.reference())?,
                        ));
                        if metadata
                            .stream_fork_lineage
                            .deleted_regions()
                            .is_in_deleted_region(*idx)
                        {
                            continue;
                        }
                    }
                    if let OplogEntry::PendingAgentInvocation {
                        invocation_id: idempotency_key,
                        operation,
                        ..
                    } = entry
                    {
                        // Manual updates have only a storage key and never start a stream session.
                        if operation.manual_update_target().is_some() {
                            continue;
                        }
                        if !updates.contains_key(idempotency_key) {
                            let old: Option<DurableStreamSessionStatus> = read_projection(
                                self.kv.as_ref(),
                                namespace.clone(),
                                "read",
                                "session",
                                &Self::field(idempotency_key),
                            )
                            .await?;
                            if let Some(old) = old {
                                updates.insert(*idempotency_key, old);
                            }
                        }
                        let request =
                            InvocationPayloadRef::from_entry(entry).expect("pending invocation");
                        if let Some(status) = updates
                            .get_mut(idempotency_key)
                            .filter(|s| s.first_prepared.is_some())
                        {
                            status.apply_pending_request(*idx, &request);
                        } else {
                            removals.remove(&format!("pending:{idempotency_key}"));
                            pending.insert(*idempotency_key, (*idx, request));
                        }
                        continue;
                    }
                    if let OplogEntry::AgentInvocationStarted { invocation_id, .. }
                    | OplogEntry::CancelPendingInvocation { invocation_id, .. } = entry
                    {
                        pending.remove(invocation_id);
                        removals.insert(format!("pending:{invocation_id}"));
                        if metadata.session_invocations.contains(invocation_id)
                            && let std::collections::hash_map::Entry::Vacant(slot) =
                                updates.entry(*invocation_id)
                            && let Some(old) = read_projection(
                                self.kv.as_ref(),
                                namespace.clone(),
                                "read",
                                "session",
                                &Self::field(invocation_id),
                            )
                            .await?
                        {
                            slot.insert(old);
                        }
                        if let Some(status) = updates.get_mut(invocation_id) {
                            status.consume_pending_request();
                        }
                    }
                    if let OplogEntry::AgentInvocationFailed { invocation_id, .. } = entry {
                        metadata.session_invocations.remove(invocation_id);
                        continue;
                    }
                    if let OplogEntry::AgentInvocationReturned { invocation_id, .. }
                    | OplogEntry::AgentInvocationFinished { invocation_id, .. } = entry
                    {
                        let has_session =
                            if matches!(entry, OplogEntry::AgentInvocationFinished { .. }) {
                                metadata.session_invocations.remove(invocation_id)
                            } else {
                                metadata.session_invocations.contains(invocation_id)
                            };
                        if !has_session {
                            continue;
                        }
                        let fingerprint = metadata
                            .producer_fingerprint
                            .ok_or("invocation result requires producer fingerprint metadata")?;
                        let key = StreamRegistrationInvocation::Local(*invocation_id).qualify(
                            id.environment_id,
                            &id.agent_id,
                            fingerprint,
                        );
                        if !updates.contains_key(invocation_id) {
                            let old: Option<DurableStreamSessionStatus> = read_projection(
                                self.kv.as_ref(),
                                namespace.clone(),
                                "read",
                                "session",
                                &Self::field(invocation_id),
                            )
                            .await?;
                            if let Some(old) = old {
                                updates.insert(*invocation_id, old);
                            }
                        }
                        if let Some(status) = updates.get_mut(invocation_id) {
                            status.apply_invocation_result(*idx, *invocation_id);
                        }
                        if !controls.contains_key(&key) {
                            let old: Option<SessionControlMetadata> = read_projection(
                                self.kv.as_ref(),
                                namespace.clone(),
                                "read_control",
                                "session",
                                &stream_control_index_field(&key)?,
                            )
                            .await?;
                            controls.insert(key.clone(), old.unwrap_or_default());
                        }
                        let bindings =
                            if let OplogEntry::AgentInvocationReturned { result, .. } = entry {
                                oplog
                                    .download_payload(id, mode, result.clone())
                                    .await
                                    .map_err(|error| payload_error(*idx, error))?
                                    .stream_bindings
                            } else {
                                Vec::new()
                            };
                        controls
                            .get_mut(&key)
                            .unwrap()
                            .apply_invocation_returned(*idx, &bindings);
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
                            decoded = decode(bytes).map_err(|error| {
                                payload_error(
                                    *idx,
                                    OplogPayloadDownloadError::Corrupt(anyhow::Error::new(error)),
                                )
                            })?;
                            &decoded
                        }
                        OplogPayload::External { cached: None, .. } => {
                            decoded = oplog
                                .download_payload(id, mode, record.clone())
                                .await
                                .map_err(|error| payload_error(*idx, error))?;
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
                            if let std::collections::hash_map::Entry::Vacant(entry) =
                                updates.entry(key)
                            {
                                let status: Option<DurableStreamSessionStatus> = read_projection(
                                    self.kv.as_ref(),
                                    namespace.clone(),
                                    "read",
                                    "session",
                                    &Self::field(&key),
                                )
                                .await?;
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
                                        self.kv.as_ref(),
                                        namespace.clone(),
                                        "read_control",
                                        "session",
                                        &stream_control_index_field(key)?,
                                    )
                                    .await?
                                    .unwrap_or_default()
                                };
                                let mut projected = old.for_fork(cut)?;
                                projected.assign_recovery_slot(old.recovery_slot());
                                controls.insert(key.clone(), projected);
                                if let std::collections::hash_map::Entry::Vacant(entry) =
                                    updates.entry(key.idempotency_key)
                                {
                                    let status: Option<DurableStreamSessionStatus> =
                                        read_projection(
                                            self.kv.as_ref(),
                                            namespace.clone(),
                                            "read",
                                            "session",
                                            &Self::field(&key.idempotency_key),
                                        )
                                        .await?;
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
                                self.kv.as_ref(),
                                namespace.clone(),
                                "read_resume",
                                "attempt",
                                entry.key(),
                            )
                            .await?;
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
                                self.kv.as_ref(),
                                namespace.clone(),
                                "read_control",
                                "session",
                                &stream_control_index_field(&key)?,
                            )
                            .await?;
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
                                let old = self
                                    .read_consumer_page_inner(
                                        &namespace,
                                        &key,
                                        reader,
                                        count / CONSUMER_JOURNAL_INDEX_PAGE_SIZE,
                                    )
                                    .await?;
                                journal_pages.insert(field.clone(), old.unwrap_or_default());
                            }
                            let page = journal_pages.get_mut(&field).unwrap();
                            if page.len() as u64 != count % CONSUMER_JOURNAL_INDEX_PAGE_SIZE {
                                return Err(
                                    "consumer journal index page does not match its coverage"
                                        .into(),
                                );
                            }
                            page.push(ConsumerPosition::new(*idx, record));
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
                            self.kv.as_ref(),
                            namespace.clone(),
                            "read",
                            "session",
                            &Self::field(&key),
                        )
                        .await?;
                        entry.insert(old.unwrap_or_default());
                    }
                    let status = updates.get_mut(&key).unwrap();
                    let had_lifecycle = status.first_prepared.is_some()
                        || status.initial_attachment_epoch.is_some()
                        || status.export_fork_initialized;
                    if matches!(record, StreamSessionRecord::Attached(_))
                        && status.validated_initial_pending_invocation.is_none()
                    {
                        let field = format!("pending:{key}");
                        let request = match pending.remove(&key) {
                            Some(request) => Some(request),
                            None if removals.contains(&field) => None,
                            None => {
                                read_projection(
                                    self.kv.as_ref(),
                                    namespace.clone(),
                                    "read",
                                    "pending",
                                    &field,
                                )
                                .await?
                            }
                        };
                        if let Some((index, request)) = request {
                            status.apply_pending_request(index, &request);
                        }
                        removals.insert(field);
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
                        value.first_prepared.is_some()
                            || value.initial_attachment_epoch.is_some()
                            || value.export_fork_initialized
                    })
                    .map(|(key, value)| Ok((Self::field(&key), serialize(&value)?)))
                    .collect::<Result<_, SessionError>>()?;
                fields.extend(producer_fields.rows);
                fields.extend(payloads);
                for (key, request) in pending {
                    fields.push((format!("pending:{key}"), serialize(&request)?));
                }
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
                Ok::<_, ProjectionError>((fields, removals))
            }
            .await;
            let (fields, removals) = match fields {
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
            if let Some(rows) = &mut rows {
                rows.account(&fields, &removals)?;
            }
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
                    &removals.iter().map(String::as_str).collect::<Vec<_>>(),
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
                minimum.max(oplog.get_last_index(id, mode).await?)
            }
        };
        let scratch_service = self.private_fold()?;
        let scratch = &scratch_service.kv;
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
        let scratch = self.private_fold()?;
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
                    .get_last_index(id, mode)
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
                value.initial_request = None;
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

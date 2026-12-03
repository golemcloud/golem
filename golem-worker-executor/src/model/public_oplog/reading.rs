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

use super::*;
use crate::services::golem_config::ScanBudget;
use crate::services::oplog::retention::{OplogReadBatch, OplogRetention};
use golem_common::model::oplog::{
    OplogCursor, OplogRange, OplogScan, OplogScanAllowance, OplogSearchResume,
};
use golem_service_base::error::worker_executor::StaleCursorReason;
use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::time::{Duration, Instant};

/// Collects the entries of an oplog chunk in the form that its reader gets. The attribution of an
/// entry reads the `Start` entries that own it, also outside the chunk, after the builder allows
/// each of them.
trait ChunkBuilder: OwnerStartAccess {
    type Entry;

    /// Returns the form of `entry` that the chunk holds, or `None` if the entry does not fit in
    /// the chunk. `component_revision` is the revision that `entry` was decoded with.
    fn admit(
        &mut self,
        entry: PublicOplogEntryWithIndex,
        component_revision: ComponentRevision,
    ) -> Result<Option<Self::Entry>, String>;

    /// The indexes of the recorded `Start` entries that the expected request of a replay
    /// divergence can read; `None` for any index.
    fn expected_request_window(&self) -> Option<&RangeInclusive<OplogIndex>> {
        None
    }
}

/// The chunk of a reader in the executor process, which gets every entry in full.
struct InProcessChunk;

impl OwnerStartAccess for InProcessChunk {
    async fn check(&mut self, index: OplogIndex) -> Result<(), String> {
        UnrestrictedOwnerStarts.check(index).await
    }
}

impl ChunkBuilder for InProcessChunk {
    type Entry = PublicOplogEntryWithIndex;

    fn admit(
        &mut self,
        entry: PublicOplogEntryWithIndex,
        _component_revision: ComponentRevision,
    ) -> Result<Option<Self::Entry>, String> {
        Ok(Some(entry))
    }
}

/// The chunk of a guest, whose oplog grant check covers only the indexes of its batch. The
/// attribution of an entry reads an owning `Start` outside the batch only after `access` allows
/// it. The chunk does not read the expected request of a replay divergence outside its batch;
/// [`unread_expected_requests`] names these divergences, and the caller reads their requests with
/// [`read_expected_requests`] after the grant check covers them.
struct GuestChunk<'a, A> {
    /// The indexes that the grant check of the batch covers.
    window: RangeInclusive<OplogIndex>,
    access: &'a mut A,
}

/// The indexes of a guest batch of `count` indexes from `start`.
fn guest_window(start: OplogIndex, count: usize) -> RangeInclusive<OplogIndex> {
    let end = start
        .as_u64()
        .saturating_add((count as u64).saturating_sub(1));
    start..=OplogIndex::from_u64(end)
}

impl<'a, A: OwnerStartAccess> GuestChunk<'a, A> {
    /// The chunk of a guest batch of `count` indexes from `start`.
    fn new(start: OplogIndex, count: usize, access: &'a mut A) -> Self {
        Self {
            window: guest_window(start, count),
            access,
        }
    }
}

impl<A: OwnerStartAccess> OwnerStartAccess for GuestChunk<'_, A> {
    async fn check(&mut self, index: OplogIndex) -> Result<(), String> {
        if self.window.contains(&index) {
            Ok(())
        } else {
            self.access.check(index).await
        }
    }
}

impl<A: OwnerStartAccess> ChunkBuilder for GuestChunk<'_, A> {
    type Entry = PublicOplogEntryWithIndex;

    fn admit(
        &mut self,
        entry: PublicOplogEntryWithIndex,
        _component_revision: ComponentRevision,
    ) -> Result<Option<Self::Entry>, String> {
        Ok(Some(entry))
    }

    fn expected_request_window(&self) -> Option<&RangeInclusive<OplogIndex>> {
        Some(&self.window)
    }
}

/// The indexes of the replay divergences in `entries`, a guest batch of `count` indexes from
/// `start`, that lie outside the batch and that `retention` keeps. The batch did not read their
/// expected requests. A divergence below the retained start is not named: its expected request
/// stays unknown, and the caller neither checks the grant for its index nor reads it.
pub fn unread_expected_requests(
    entries: &[PublicOplogEntryWithIndex],
    start: OplogIndex,
    count: usize,
    retention: OplogRetention,
) -> Vec<OplogIndex> {
    let window = guest_window(start, count);
    let mut indexes = entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::FailedUpdate(params) => params.divergence.as_deref(),
            _ => None,
        })
        .map(|divergence| divergence.oplog_index)
        .filter(|index| !window.contains(index) && retention.retains(*index))
        .collect::<Vec<_>>();
    indexes.sort();
    indexes.dedup();
    indexes
}

/// Reads the expected request of each replay divergence in `entries` whose index is in
/// `indexes`.
pub async fn read_expected_requests(
    entries: &mut [PublicOplogEntryWithIndex],
    indexes: &[OplogIndex],
    oplog_service: &Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
) {
    for entry in entries.iter_mut() {
        let PublicOplogEntry::FailedUpdate(params) = &mut entry.entry else {
            continue;
        };
        if let Some(divergence) = params
            .divergence
            .take_if(|divergence| indexes.contains(&divergence.oplog_index))
        {
            params.divergence = Some(
                with_expected_request(divergence, oplog_service, owned_agent_id, agent_mode).await,
            );
        }
    }
}

/// An oplog page for a remote reader, in its protobuf form.
struct RemotePage {
    limits: PublicOplogPageLimits,
    used_bytes: usize,
    admitted: usize,
}

impl RemotePage {
    fn new(limits: PublicOplogPageLimits) -> Self {
        Self {
            limits,
            used_bytes: 0,
            admitted: 0,
        }
    }
}

impl OwnerStartAccess for RemotePage {
    async fn check(&mut self, index: OplogIndex) -> Result<(), String> {
        UnrestrictedOwnerStarts.check(index).await
    }
}

impl ChunkBuilder for RemotePage {
    type Entry = golem_api_grpc::proto::golem::worker::OplogPageEntry;

    /// Replaces an entry that is larger than `max_entry_bytes` with an `OmittedOplogEntry`. The
    /// first entry of a page always fits in the byte budget, so that a reader makes progress past
    /// an entry that is larger than the budget.
    fn admit(
        &mut self,
        entry: PublicOplogEntryWithIndex,
        component_revision: ComponentRevision,
    ) -> Result<Option<Self::Entry>, String> {
        let omitted = OmittedOplogEntry {
            oplog_index: entry.oplog_index,
            attribution: entry.attribution.clone(),
            timestamp: entry.entry.timestamp(),
            entry_type: entry.entry.entry_type().to_string(),
            size: 0,
            component_revision,
        };
        let full: golem_api_grpc::proto::golem::worker::OplogEntryWithIndex = entry.try_into()?;
        let full_size = prost::Message::encoded_len(&full);
        let page_entry = if full_size > self.limits.max_entry_bytes {
            PublicOplogPageEntry::Omitted(OmittedOplogEntry {
                size: full_size as u64,
                ..omitted
            })
            .try_into()?
        } else {
            golem_api_grpc::proto::golem::worker::OplogPageEntry {
                entry: Some(
                    golem_api_grpc::proto::golem::worker::oplog_page_entry::Entry::Included(full),
                ),
            }
        };

        let size = prost::Message::encoded_len(&page_entry);
        if self.admitted > 0 && self.used_bytes.saturating_add(size) > self.limits.max_bytes {
            return Ok(None);
        }
        self.used_bytes = self.used_bytes.saturating_add(size);
        self.admitted += 1;
        Ok(Some(page_entry))
    }
}

/// Reads up to `count` oplog entries from `initial_oplog_index` in full, with the attribution of
/// each entry. `retention` is the retention of the oplog, which the caller reads once for each
/// page.
pub async fn get_public_oplog_chunk(
    components: Arc<dyn ComponentService>,
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    retention: OplogRetention,
    owner_component_id: ComponentId,
    owner_kind: OwnerKind,
    agent_type_name: Option<&AgentTypeName>,
    initial_component_revision: ComponentRevision,
    initial_oplog_index: OplogIndex,
    count: usize,
    claims: ClaimVisibility,
) -> Result<PublicOplogChunk, WorkerExecutorError> {
    let (chunk, _) = read_public_oplog_chunk(
        components,
        oplog_service,
        owned_agent_id,
        agent_mode,
        retention,
        owner_component_id,
        owner_kind,
        agent_type_name,
        initial_component_revision,
        initial_oplog_index,
        count,
        None,
        claims,
        &mut InProcessChunk,
        &mut None,
    )
    .await?;
    Ok(chunk)
}

/// Reads an oplog page for a remote reader. The page omits entries that are larger than
/// `limits.max_entry_bytes`, and ends early when the next entry does not fit in `limits.max_bytes`.
/// The entries hold claims only with `ClaimVisibility::Shown`, so only claims that the reader asked
/// for count against the limits. The page reports the last index of the oplog. Use
/// [`get_public_oplog_range_page`] for a read with an end.
pub async fn get_public_oplog_page(
    components: Arc<dyn ComponentService>,
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    retention: OplogRetention,
    owner_component_id: ComponentId,
    owner_kind: OwnerKind,
    agent_type_name: Option<&AgentTypeName>,
    initial_component_revision: ComponentRevision,
    initial_oplog_index: OplogIndex,
    limits: PublicOplogPageLimits,
    claims: ClaimVisibility,
) -> Result<
    PublicOplogChunk<golem_api_grpc::proto::golem::worker::OplogPageEntry>,
    WorkerExecutorError,
> {
    let (chunk, _) = read_public_oplog_chunk(
        components,
        oplog_service,
        owned_agent_id,
        agent_mode,
        retention,
        owner_component_id,
        owner_kind,
        agent_type_name,
        initial_component_revision,
        initial_oplog_index,
        limits.count,
        None,
        claims,
        &mut RemotePage::new(limits),
        &mut None,
    )
    .await?;
    Ok(chunk)
}

/// Reads one oplog entry in full. `component_revision` is the revision to decode the entry with,
/// as an oplog page reports it for an omitted entry; without it, the reader scans the oplog up to
/// the entry to find the revision. The read serves the `Create` entry at index 1 also when it is
/// below the retained start; any other entry below the start is expired.
pub async fn get_public_oplog_entry(
    components: Arc<dyn ComponentService>,
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    owner_component_id: ComponentId,
    owner_kind: OwnerKind,
    agent_type_name: Option<&AgentTypeName>,
    oplog_index: OplogIndex,
    component_revision: Option<ComponentRevision>,
    claims: ClaimVisibility,
) -> Result<PublicOplogEntryWithIndex, WorkerExecutorError> {
    let last_index = oplog_service
        .get_last_index(owned_agent_id, agent_mode)
        .await?;
    if oplog_index < OplogIndex::INITIAL || oplog_index > last_index {
        return Err(WorkerExecutorError::invalid_request(format!(
            "agent {owned_agent_id} has no oplog entry at index {oplog_index}"
        )));
    }
    let retention = oplog_service.retention(owned_agent_id, agent_mode).await?;
    retention.check_agent_read(&owned_agent_id.agent_id, oplog_index, 1)?;
    let component_revision = match component_revision {
        Some(component_revision) => component_revision,
        None => {
            find_component_revision_at(
                oplog_service.clone(),
                owned_agent_id,
                agent_mode,
                retention,
                oplog_index,
            )
            .await?
        }
    };
    let (chunk, _) = read_public_oplog_range(
        components,
        oplog_service,
        owned_agent_id,
        agent_mode,
        retention,
        owner_component_id,
        owner_kind,
        agent_type_name,
        component_revision,
        oplog_index,
        last_index,
        OplogReadBatch::within(oplog_index, last_index, 1),
        None,
        claims,
        &mut InProcessChunk,
        &mut None,
    )
    .await?;
    chunk.entries.into_iter().next().ok_or_else(|| {
        WorkerExecutorError::unknown(format!(
            "agent {owned_agent_id} has no oplog entry at index {oplog_index}"
        ))
    })
}

/// Reads up to `count` oplog entries from `initial_oplog_index` and adds the entries that match
/// `filter` to the chunk, in the form that `builder` selects. The chunk ends early at the first
/// matching entry that does not fit; the cursor of the chunk then points to that entry, and the
/// returned flag is `true`. A stored value that does not read keeps its entry index. `retention` gives the entries that the read reads: see
/// [`OplogRetention::page`].
#[allow(clippy::too_many_arguments)]
async fn read_public_oplog_chunk<B: ChunkBuilder>(
    components: Arc<dyn ComponentService>,
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    retention: OplogRetention,
    owner_component_id: ComponentId,
    owner_kind: OwnerKind,
    agent_type_name: Option<&AgentTypeName>,
    initial_component_revision: ComponentRevision,
    initial_oplog_index: OplogIndex,
    count: usize,
    filter: Option<&Query>,
    claims: ClaimVisibility,
    builder: &mut B,
    pinned_plugins: &mut Option<Vec<InstalledPlugin>>,
) -> Result<(PublicOplogChunk<B::Entry>, bool), WorkerExecutorError> {
    let initial_oplog_index = initial_oplog_index.max(OplogIndex::INITIAL);
    let last_index = oplog_service
        .get_last_index(owned_agent_id, agent_mode)
        .await?;
    let page = retention.page(
        &owned_agent_id.agent_id,
        initial_oplog_index,
        last_index,
        count as u64,
    )?;
    read_public_oplog_range(
        components,
        oplog_service,
        owned_agent_id,
        agent_mode,
        retention,
        owner_component_id,
        owner_kind,
        agent_type_name,
        initial_component_revision,
        initial_oplog_index,
        last_index,
        page,
        filter,
        claims,
        builder,
        pinned_plugins,
    )
    .await
}

/// Reads the entries of `range`, which the caller checked against the retained start, and adds
/// the entries that match `filter` to the chunk, as [`read_public_oplog_chunk`] does. A `range`
/// of `None` gives an empty chunk at `initial_oplog_index`. `last_index` is the last index of the
/// oplog.
#[allow(clippy::too_many_arguments)]
async fn read_public_oplog_range<B: ChunkBuilder>(
    components: Arc<dyn ComponentService>,
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    retention: OplogRetention,
    owner_component_id: ComponentId,
    owner_kind: OwnerKind,
    agent_type_name: Option<&AgentTypeName>,
    initial_component_revision: ComponentRevision,
    initial_oplog_index: OplogIndex,
    last_index: OplogIndex,
    range: Option<OplogReadBatch>,
    filter: Option<&Query>,
    claims: ClaimVisibility,
    builder: &mut B,
    pinned_plugins: &mut Option<Vec<InstalledPlugin>>,
) -> Result<(PublicOplogChunk<B::Entry>, bool), WorkerExecutorError> {
    let raw_entries = match range {
        Some(range) => {
            oplog_service
                .read_exact(owned_agent_id, agent_mode, range.start, range.count)
                .await?
        }
        None => BTreeMap::new(),
    };
    // A divergence below the retained start keeps an unknown expected request, also inside the
    // window: the oplog no longer keeps its `Start`.
    let expected_request_window = builder
        .expected_request_window()
        .map(|window| (*window.start()).max(retention.start())..=*window.end());

    if owner_kind == OwnerKind::StandaloneTool
        && pinned_plugins.is_none()
        && raw_entries.values().any(|entry| {
            matches!(
                entry,
                OplogEntry::Create { .. } | OplogEntry::OplogProcessorCheckpoint { .. }
            )
        })
    {
        let create;
        let entry = if let Some(entry) = raw_entries.get(&OplogIndex::INITIAL) {
            entry
        } else {
            create = oplog_service
                .read_exact(owned_agent_id, agent_mode, OplogIndex::INITIAL, 1)
                .await?;
            create.get(&OplogIndex::INITIAL).ok_or_else(|| {
                WorkerExecutorError::unknown("standalone owner has no Create entry")
            })?
        };
        let OplogEntry::Create { parameters, .. } = entry else {
            return Err(WorkerExecutorError::unknown(
                "standalone owner has no Create entry",
            ));
        };
        *pinned_plugins = Some(
            parameters
                .standalone_tool
                .as_ref()
                .ok_or_else(|| WorkerExecutorError::unknown("standalone owner has no activation"))?
                .activation
                .processor_plugins()
                .cloned()
                .collect(),
        );
    }

    let mut entries = Vec::new();
    let mut current_component_revision = initial_component_revision;
    let mut next_oplog_index = initial_oplog_index;
    let mut first_index_in_chunk = None;
    let mut page_full = false;

    let mut attribution_resolver = PublicOplogAttributionResolver::new(
        oplog_service.clone(),
        owned_agent_id,
        agent_mode,
        retention,
    );
    for (index, raw_entry) in &raw_entries {
        attribution_resolver.cache_entry(*index, raw_entry);
    }

    for (index, raw_entry) in raw_entries {
        let entry_component_revision = raw_entry
            .specifies_component_revision()
            .unwrap_or(current_component_revision);

        let attribution = attribution_resolver
            .attribution_for_entry(index, &raw_entry, builder)
            .await?;
        let entry = PublicOplogEntry::from_enrichment_entry(
            index,
            raw_entry.into(),
            oplog_service.clone(),
            components.clone(),
            owned_agent_id,
            agent_mode,
            owner_component_id,
            owner_kind,
            agent_type_name,
            entry_component_revision,
            claims,
            pinned_plugins.as_deref(),
            expected_request_window.as_ref(),
        )
        .await?;
        if filter.is_none_or(|query| entry.matches(query)) {
            let entry = PublicOplogEntryWithIndex {
                oplog_index: index,
                attribution,
                entry,
            };
            match builder
                .admit(entry, entry_component_revision)
                .map_err(WorkerExecutorError::unknown)?
            {
                Some(chunk_entry) => entries.push(chunk_entry),
                None => {
                    page_full = true;
                    break;
                }
            }
        }

        if first_index_in_chunk.is_none() {
            first_index_in_chunk = Some(index);
        }
        current_component_revision = entry_component_revision;
        next_oplog_index = index.next();
    }

    Ok((
        PublicOplogChunk {
            entries,
            next_oplog_index,
            current_component_revision,
            first_index_in_chunk: first_index_in_chunk.unwrap_or(initial_oplog_index),
            last_index,
        },
        page_full,
    ))
}

/// Searches the oplog for a guest. The search reads no entry after `last_oplog_index`; the guest
/// passes the `last_index` of its first result, so that its own entries, which every page adds,
/// do not move the end of the search. The grant check of the guest covers `count` indexes from
/// `window_start`, the cursor of the search. The attribution of an entry reads an owning `Start`
/// outside these indexes only after `access` allows it. The search reads the expected request of
/// a replay divergence only for a divergence inside these indexes; [`unread_expected_requests`]
/// names the others.
/// A search from after `last_oplog_index` reads no entry and returns an empty result.
pub(crate) async fn search_public_oplog(
    component_service: Arc<dyn ComponentService>,
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    retention: OplogRetention,
    owner_component_id: ComponentId,
    owner_kind: OwnerKind,
    agent_type_name: Option<&AgentTypeName>,
    initial_component_revision: ComponentRevision,
    window_start: OplogIndex,
    initial_oplog_index: OplogIndex,
    last_oplog_index: Option<OplogIndex>,
    count: usize,
    query: &Query,
    budget: ScanBudget,
    claims: ClaimVisibility,
    access: &mut impl OwnerStartAccess,
) -> Result<PublicOplogSearchResult, WorkerExecutorError> {
    let scan = RangeScan::within(budget);
    let range = match OplogRange::new(Some(initial_oplog_index), last_oplog_index) {
        Ok(range) => range,
        Err(ends_before_start) => {
            let last_index = oplog_service
                .get_last_index(owned_agent_id, agent_mode)
                .await?;
            return Ok(PublicOplogSearchResult {
                entries: Vec::new(),
                next_oplog_index: initial_oplog_index.max(OplogIndex::INITIAL),
                current_component_revision: initial_component_revision,
                last_index: ends_before_start.end().min(last_index),
            });
        }
    };
    search_public_oplog_with(
        component_service,
        oplog_service,
        owned_agent_id,
        agent_mode,
        retention,
        owner_component_id,
        owner_kind,
        agent_type_name,
        initial_component_revision,
        range,
        count,
        query,
        scan,
        claims,
        GuestChunk::new(window_start, count, access),
    )
    .await
}

/// An oplog search page for a remote reader.
#[derive(Debug)]
pub struct PublicOplogSearchPage {
    pub entries: Vec<golem_api_grpc::proto::golem::worker::OplogPageEntry>,
    /// The cursor of the next page; `None` when the search reached the end of its range.
    pub next: Option<OplogCursor>,
    /// The last index of the range in the oplog.
    pub last_index: OplogIndex,
}

/// Searches one page of `range` for a remote reader, from `cursor`. The page has the limits of
/// [`get_public_oplog_page`]; only the matching entries count against the limits.
///
/// `budget` covers the whole call. A search of a range with a start first scans the oplog before
/// the start for the component revision at the start. That scan counts against `budget`. When
/// the budget runs out before the scan reaches the start, the page is empty. Its cursor then
/// continues the scan, and holds the start of the range as its `scan_to`. Each call reads at least
/// one entry before it checks the budget, so each cursor is after the cursor of the request.
///
/// A range that holds no index of the oplog gives an empty page without a cursor, before any
/// scan. A cursor that points past the last entry of the oplog is stale, as for
/// [`oplog_page_start`].
#[allow(clippy::too_many_arguments)]
pub async fn search_public_oplog_remote(
    component_service: Arc<dyn ComponentService>,
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    retention: OplogRetention,
    owner_component_id: ComponentId,
    owner_kind: OwnerKind,
    agent_type_name: Option<&AgentTypeName>,
    cursor: Option<OplogCursor>,
    range: OplogRange,
    limits: PublicOplogPageLimits,
    query: &str,
    budget: ScanBudget,
    claims: ClaimVisibility,
) -> Result<PublicOplogSearchPage, WorkerExecutorError> {
    let mut scan = RangeScan::within(budget);
    let parsed_query = Query::parse(query).map_err(WorkerExecutorError::unknown)?;
    let last = oplog_service
        .get_last_index(owned_agent_id, agent_mode)
        .await?;
    let (resume, revision) = match &cursor {
        None => (
            OplogSearchResume::Scan {
                next: retention.start(),
                range,
            },
            retention.revision_before_start(),
        ),
        Some(cursor) => {
            retention.check_agent_from(
                &owned_agent_id.agent_id,
                OplogIndex::from_u64(cursor.next_oplog_index).max(OplogIndex::INITIAL),
            )?;
            let resume = range
                .resume_search(cursor)
                .map_err(|error| WorkerExecutorError::invalid_request(error.to_string()))?;
            (resume, oplog_cursor_revision(owned_agent_id, cursor, last)?)
        }
    };
    let range = match resume {
        OplogSearchResume::Scan { range, .. } | OplogSearchResume::Read(range) => range,
    };
    let start = range.first_index_in(retention.start());
    retention.check_agent_from(&owned_agent_id.agent_id, start)?;
    if let Some(to) = range.to_indices().1 {
        retention.check_agent_from(&owned_agent_id.agent_id, OplogIndex::from_u64(to))?;
    }
    let empty = |next: Option<OplogCursor>| PublicOplogSearchPage {
        entries: Vec::new(),
        next,
        last_index: range.last_index_in(last),
    };
    if start > last {
        return Ok(empty(None));
    }
    let revision = match resume {
        OplogSearchResume::Read(_) => revision,
        OplogSearchResume::Scan { next, .. } => {
            let scanned = scan_component_revision_from(
                oplog_service.clone(),
                owned_agent_id,
                agent_mode,
                next,
                revision,
                start.min(last.next()),
                1,
                &mut scan,
            )
            .await?;
            match scanned {
                RevisionScan::Found(revision) => {
                    if scan.scanned > 0 && scan.is_spent() {
                        return Ok(empty(oplog_page_cursor(
                            start,
                            revision,
                            range.last_index_in(last),
                            Some(query),
                        )));
                    }
                    revision
                }
                RevisionScan::Spent { next, revision } => {
                    return Ok(empty(Some(OplogCursor {
                        next_oplog_index: next.as_u64(),
                        current_component_revision: revision.into(),
                        query_hash: OplogCursor::query_hash(Some(query)),
                        scan_to: Some(start.as_u64()),
                    })));
                }
            }
        }
    };
    let chunk = search_public_oplog_with(
        component_service,
        oplog_service,
        owned_agent_id,
        agent_mode,
        retention,
        owner_component_id,
        owner_kind,
        agent_type_name,
        revision,
        range,
        limits.count,
        &parsed_query,
        scan,
        claims,
        RemotePage::new(limits),
    )
    .await?;
    Ok(PublicOplogSearchPage {
        next: oplog_page_cursor(
            chunk.next_oplog_index,
            chunk.current_component_revision,
            chunk.last_index,
            Some(query),
        ),
        entries: chunk.entries,
        last_index: chunk.last_index,
    })
}

/// Searches the oplog from the first index of `range`. The search stops when the result holds
/// `count` matches or the page is full. It also stops at the end of the oplog, at the end of
/// `range`, or when `scan` is spent. The scan counts the oplog entries that the search reads,
/// matching or not, and the time since the scan started. The caller can charge other reads of the
/// same call to `scan` first. Each chunk reads at most as many entries as the result still needs
/// matches, so the result never holds more than `count` matches. A search always reads at least
/// one chunk, and the result points to the first entry it did not read.
#[allow(clippy::too_many_arguments)]
async fn search_public_oplog_with<B: ChunkBuilder>(
    component_service: Arc<dyn ComponentService>,
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    retention: OplogRetention,
    owner_component_id: ComponentId,
    owner_kind: OwnerKind,
    agent_type_name: Option<&AgentTypeName>,
    initial_component_revision: ComponentRevision,
    range: OplogRange,
    count: usize,
    query: &Query,
    mut scan: RangeScan,
    claims: ClaimVisibility,
    mut builder: B,
) -> Result<PublicOplogSearchResult<B::Entry>, WorkerExecutorError> {
    let mut results = Vec::new();
    let mut last_index;
    let mut current_index = range.first_index_in(retention.start());
    let mut current_component_revision = initial_component_revision;

    let mut pinned_plugins = None;

    loop {
        let chunk_size = range.page_count(
            current_index,
            u64::try_from(count.saturating_sub(results.len()))
                .unwrap_or(u64::MAX)
                .min(scan.remaining_entries()),
        );
        let (chunk, page_full) = read_public_oplog_chunk(
            component_service.clone(),
            oplog_service.clone(),
            owned_agent_id,
            agent_mode,
            retention,
            owner_component_id,
            owner_kind,
            agent_type_name,
            current_component_revision,
            current_index,
            chunk_size,
            Some(query),
            claims,
            &mut builder,
            &mut pinned_plugins,
        )
        .await?;

        results.extend(chunk.entries);

        scan.charge(chunk.next_oplog_index.as_u64() - current_index.as_u64());
        last_index = range.last_index_in(chunk.last_index);
        current_index = chunk.next_oplog_index;
        current_component_revision = chunk.current_component_revision;

        if page_full || current_index > last_index || results.len() >= count || scan.is_spent() {
            break;
        }
    }

    Ok(PublicOplogSearchResult {
        entries: results,
        next_oplog_index: current_index,
        current_component_revision,
        last_index,
    })
}

/// The raw conversion revision before `start`. The scan starts with the revision recorded at
/// the retained boundary and applies the changes in retained entries before `start`.
pub async fn find_component_revision_at(
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    retention: OplogRetention,
    start: OplogIndex,
) -> Result<ComponentRevision, WorkerExecutorError> {
    let revision = scan_component_revision(
        oplog_service,
        owned_agent_id,
        agent_mode,
        retention,
        start,
        &mut RangeScan::unlimited(),
    )
    .await?;
    Ok(revision.expect("an unlimited scan finds the component revision"))
}

/// Scans the retained entries before `start` and charges them to `scan`. Returns `None` when
/// `scan` is spent before the scan reaches `start`. The scan checks the allowance between batches.
async fn scan_component_revision(
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    retention: OplogRetention,
    start: OplogIndex,
    scan: &mut RangeScan,
) -> Result<Option<ComponentRevision>, WorkerExecutorError> {
    let mut revision = retention.revision_before_start();
    let last_oplog_index = oplog_service
        .get_last_index(owned_agent_id, agent_mode)
        .await?;
    // No entry is before `start`, or the oplog is empty.
    if start <= OplogIndex::INITIAL || !last_oplog_index.is_defined() {
        return Ok(Some(revision));
    }
    let last = start.previous().min(last_oplog_index);
    const BATCH_SIZE: u64 = 256;
    let mut current = retention.start();
    while let Some(chunk) = OplogReadBatch::within(current, last, BATCH_SIZE) {
        if scan.is_spent() {
            return Ok(None);
        }
        let count = chunk.count.min(scan.remaining_entries());
        let entries = oplog_service
            .read_exact(owned_agent_id, agent_mode, chunk.start, count)
            .await?;
        revision = entries
            .values()
            .filter_map(OplogEntry::specifies_component_revision)
            .next_back()
            .unwrap_or(revision);
        scan.charge(count);
        current = OplogIndex::from_u64(chunk.start.as_u64() + count);
    }

    Ok(Some(revision))
}

/// Where a scan for the component revision stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RevisionScan {
    /// The scan reached its end. The revision is in effect at the end.
    Found(ComponentRevision),
    /// The allowance ran out before the end. `revision` is in effect at `next`, the first entry
    /// that the scan did not read.
    Spent {
        next: OplogIndex,
        revision: ComponentRevision,
    },
}

/// A position of a scan for the component revision: `revision` is in effect at `next`, the first
/// entry that the scan did not read.
#[derive(Debug, Clone, Copy)]
struct RevisionScanAt {
    next: OplogIndex,
    revision: ComponentRevision,
}

/// Scans the oplog entries from `next` to before `end` for the component revision in effect at
/// `end`. `revision` is in effect at `next`. The scan charges the entries that it reads to `scan`.
/// It reads at least `at_least` entries before it checks the allowance, or all entries up to
/// `end` when they are fewer. After that, it checks the allowance before each batch.
#[allow(clippy::too_many_arguments)]
async fn scan_component_revision_from(
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    next: OplogIndex,
    revision: ComponentRevision,
    end: OplogIndex,
    at_least: u64,
    scan: &mut RangeScan,
) -> Result<RevisionScan, WorkerExecutorError> {
    use futures::TryStreamExt;
    const BATCH_SIZE: u64 = 256;
    let start = RevisionScanAt { next, revision };
    // Each item is the position after one batch. The batches stop at `end`, or when the allowance
    // is spent after the first `at_least` entries.
    let batches = futures::stream::try_unfold((start, scan), move |(at, scan)| {
        let oplog_service = oplog_service.clone();
        async move {
            let required = at_least.saturating_sub(at.next.as_u64() - start.next.as_u64());
            if at.next >= end || (required == 0 && scan.is_spent()) {
                return Ok(None);
            }
            let count = (end.as_u64() - at.next.as_u64())
                .min(BATCH_SIZE)
                .min(scan.remaining_entries().max(required));
            let revision = oplog_service
                .read_exact(owned_agent_id, agent_mode, at.next, count)
                .await?
                .into_values()
                .filter_map(|entry| entry.specifies_component_revision())
                .next_back()
                .unwrap_or(at.revision);
            scan.charge(count);
            let after = RevisionScanAt {
                next: OplogIndex::from_u64(at.next.as_u64() + count),
                revision,
            };
            Ok::<_, WorkerExecutorError>(Some((after, (after, scan))))
        }
    });
    let last = batches
        .try_fold(start, |_, after| std::future::ready(Ok(after)))
        .await?;
    Ok(if last.next >= end {
        RevisionScan::Found(last.revision)
    } else {
        RevisionScan::Spent {
            next: last.next,
            revision: last.revision,
        }
    })
}

/// The allowance of an oplog range read, and what the read charged to it so far. The time runs
/// from the creation of the scan.
struct RangeScan {
    entries: u64,
    time: Duration,
    started: Instant,
    scanned: u64,
}

impl RangeScan {
    fn new(entries: u64, time: Duration) -> Self {
        Self {
            entries,
            time,
            started: Instant::now(),
            scanned: 0,
        }
    }

    fn unlimited() -> Self {
        Self::new(u64::MAX, Duration::MAX)
    }

    fn within(budget: ScanBudget) -> Self {
        Self::new(budget.entries.get(), budget.time)
    }

    fn remaining_entries(&self) -> u64 {
        self.entries.saturating_sub(self.scanned)
    }

    fn charge(&mut self, entries: u64) {
        self.scanned = self.scanned.saturating_add(entries);
    }

    fn elapsed_millis(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_micros().div_ceil(1000)).unwrap_or(u64::MAX)
    }

    fn is_spent(&self) -> bool {
        self.scanned >= self.entries || self.started.elapsed() >= self.time
    }

    fn report(&self, exhausted: bool) -> OplogScan {
        OplogScan {
            limit: OplogScanAllowance {
                entries: self.entries,
                millis: u64::try_from(self.time.as_millis()).unwrap_or(u64::MAX),
            },
            charged_entries: self.scanned,
            charged_millis: self.elapsed_millis(),
            exhausted,
        }
    }
}

/// An oplog page of a range read, with its scan accounting.
pub struct PublicOplogRangePage {
    pub entries: Vec<golem_api_grpc::proto::golem::worker::OplogPageEntry>,
    /// The cursor of the next page of the range; `None` when the page reached the end of the
    /// range, or when an explicit allowance ran out before the read found the component revision
    /// at the start of the range.
    pub next: Option<OplogCursor>,
    pub first_index_in_chunk: OplogIndex,
    pub last_index: OplogIndex,
    pub scan: OplogScan,
}

/// Reads one oplog page of the closed range for a remote reader. The page has the limits of
/// [`get_public_oplog_page`] and the configured scan budget. An explicit `allowance` can lower
/// the budget for a reader that shares one allowance across pages. An omitted start defaults to
/// the retained start. A page position or end below the retained start is expired.
///
/// The allowance covers the entries that the read reads to find the component revision at
/// `from`, when it has no cursor, and the entries that it reads for the page, also those that the
/// byte limit of the page leaves out. The read checks it between storage batches, so a batch can
/// take it past its limit, as the scan budget of a search can.
/// When the allowance runs out before the end of the range, the page reports `exhausted`; a page
/// that reaches the end of the range is complete, also when it spent the allowance. A page with
/// the default budget makes progress and can return a cursor for an unfinished revision scan.
/// A reader with an explicit allowance gets no cursor if it spends the allowance in that scan.
/// The `last_index` of the page is the last index of the oplog, not of the range.
#[allow(clippy::too_many_arguments)]
pub async fn get_public_oplog_range_page(
    components: Arc<dyn ComponentService>,
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    retention: OplogRetention,
    owner_component_id: ComponentId,
    owner_kind: OwnerKind,
    agent_type_name: Option<&AgentTypeName>,
    cursor: Option<OplogCursor>,
    range: OplogRange,
    limits: PublicOplogPageLimits,
    allowance: Option<OplogScanAllowance>,
    budget: ScanBudget,
    claims: ClaimVisibility,
) -> Result<PublicOplogRangePage, WorkerExecutorError> {
    if let Some(to) = range.to_indices().1 {
        retention.check_agent_from(&owned_agent_id.agent_id, OplogIndex::from_u64(to))?;
    }
    if let Some(cursor) = &cursor {
        retention.check_agent_from(
            &owned_agent_id.agent_id,
            OplogIndex::from_u64(cursor.next_oplog_index).max(OplogIndex::INITIAL),
        )?;
    }
    let mut scan = match allowance {
        Some(allowance) => RangeScan::new(
            budget.entries.get().min(allowance.entries),
            budget.time.min(Duration::from_millis(allowance.millis)),
        ),
        None => RangeScan::within(budget),
    };
    let resume = match &cursor {
        Some(cursor) => match allowance {
            Some(_) => range.resume(cursor).map(OplogSearchResume::Read),
            None => range.resume_search(cursor),
        }
        .map_err(|error| WorkerExecutorError::invalid_request(error.to_string()))?,
        None => OplogSearchResume::Scan {
            next: retention.start(),
            range,
        },
    };
    let last_index = oplog_service
        .get_last_index(owned_agent_id, agent_mode)
        .await?;
    let revision = match &cursor {
        Some(cursor) => oplog_cursor_revision(owned_agent_id, cursor, last_index)?,
        None => retention.revision_before_start(),
    };
    let range = match resume {
        OplogSearchResume::Scan { range, .. } | OplogSearchResume::Read(range) => range,
    };
    let start = range.first_index_in(retention.start());
    retention.check_agent_from(&owned_agent_id.agent_id, start)?;
    let end = range.last_index_in(last_index);
    let empty = |next: Option<OplogCursor>, scan: OplogScan| PublicOplogRangePage {
        entries: Vec::new(),
        next,
        first_index_in_chunk: start,
        last_index,
        scan,
    };
    if start > end && cursor.is_some() {
        return Err(stale_oplog_cursor(owned_agent_id, start, last_index));
    }
    let cursor_at = |next: OplogIndex, revision: ComponentRevision, scan_to| OplogCursor {
        next_oplog_index: next.as_u64(),
        current_component_revision: revision.into(),
        query_hash: OplogCursor::query_hash(None),
        scan_to,
    };
    let scan_end = if start > last_index {
        last_index.next()
    } else {
        start
    };
    let revision = match resume {
        OplogSearchResume::Read(_) => revision,
        OplogSearchResume::Scan { next, .. } => match scan_component_revision_from(
            oplog_service.clone(),
            owned_agent_id,
            agent_mode,
            next,
            revision,
            scan_end,
            u64::from(allowance.is_none()),
            &mut scan,
        )
        .await?
        {
            RevisionScan::Found(revision) => revision,
            RevisionScan::Spent { next, revision } => {
                let next = (allowance.is_none() && start <= end)
                    .then(|| cursor_at(next, revision, Some(start.as_u64())));
                return Ok(empty(next, scan.report(true)));
            }
        },
    };
    if start > end {
        return Ok(empty(None, scan.report(false)));
    }
    if scan.is_spent() && (allowance.is_some() || scan.scanned > 0) {
        return Ok(empty(
            Some(cursor_at(start, revision, None)),
            scan.report(true),
        ));
    }

    let count = retention
        .page(
            &owned_agent_id.agent_id,
            start,
            end,
            (limits.count as u64).min(scan.remaining_entries()),
        )?
        .map_or(0, |range| range.count) as usize;
    let (chunk, _) = read_public_oplog_chunk(
        components,
        oplog_service,
        owned_agent_id,
        agent_mode,
        retention,
        owner_component_id,
        owner_kind,
        agent_type_name,
        revision,
        start,
        count,
        None,
        claims,
        &mut RemotePage::new(limits),
        &mut None,
    )
    .await?;
    // The read fetches `count` entries from storage, also when the byte limit of the page admits
    // fewer of them.
    scan.charge(count as u64);

    let complete = chunk.next_oplog_index > end;
    Ok(PublicOplogRangePage {
        entries: chunk.entries,
        next: (!complete).then(|| {
            cursor_at(
                chunk.next_oplog_index,
                chunk.current_component_revision,
                None,
            )
        }),
        first_index_in_chunk: chunk.first_index_in_chunk,
        last_index,
        scan: scan.report(!complete && scan.is_spent()),
    })
}

/// Where a guest search reads next, and the component revision to decode that entry with. A
/// search that read a page before continues at `next_oplog_index` with `continued`, the revision
/// that the page gave. A new search starts at `next_oplog_index` moved to the retained start, with
/// the revision that `revision_at` gives there.
pub async fn guest_search_start<R: Future<Output = Result<ComponentRevision, String>>>(
    retention: OplogRetention,
    next_oplog_index: OplogIndex,
    continued: Option<ComponentRevision>,
    revision_at: impl FnOnce(OplogIndex) -> R,
) -> Result<(OplogIndex, ComponentRevision), String> {
    match continued {
        Some(revision) => Ok((next_oplog_index, revision)),
        None => {
            let start = retention.clamp(next_oplog_index);
            Ok((start, revision_at(start).await?))
        }
    }
}

/// What a guest search batch does after [`guest_search_start`] gave its `start`.
#[derive(Clone, Copy, Debug)]
pub enum GuestSearchBatch {
    /// The start is after the window that the grant of the batch covers. The batch moves the
    /// cursor to the start and scans no candidates, so the next batch checks the grant for its own
    /// window.
    SkipTo(OplogIndex),
    /// The batch searches from `start` and scans at most `budget.entries` entries.
    Read {
        start: OplogIndex,
        budget: ScanBudget,
    },
}

/// The guest search batch from `start`, the start that [`guest_search_start`] gives. The grant of
/// the batch covers `page_size` indexes from `window_start`, the cursor of the search, not
/// `page_size` matches. A new search starts at the retained start, which can be inside the window
/// or after it. Candidates come only from the window at or after `start`: their budget is
/// `configured` with the entries cut to that part of the window.
pub fn guest_search_batch(
    window_start: OplogIndex,
    page_size: NonZeroU64,
    start: OplogIndex,
    configured: ScanBudget,
) -> GuestSearchBatch {
    let window_last =
        OplogIndex::from_u64(window_start.as_u64().saturating_add(page_size.get() - 1));
    match OplogReadBatch::within(start, window_last, page_size.get()) {
        Some(window) => GuestSearchBatch::Read {
            start: window.start,
            budget: ScanBudget {
                entries: configured
                    .entries
                    .min(NonZeroU64::new(window.count).expect("a range holds an entry")),
                ..configured
            },
        },
        None => GuestSearchBatch::SkipTo(start),
    }
}

/// The next chunk of a guest `get-oplog` resource whose cursor is `next_oplog_index`. The read
/// reads the retention of the oplog. `continued` is the component revision of a resource that
/// already read a chunk; a new resource takes the revision at its cursor from `revision_at`. The
/// chunk reads from the cursor, so a chunk below the retained start is expired. The grant check of
/// the guest covers `count` indexes from the cursor. The attribution of an entry reads an owning
/// `Start` outside the chunk only after `access` allows it. The chunk reads the expected request
/// of a replay divergence only for a divergence inside the chunk; [`unread_expected_requests`]
/// names the others. The error is the text that the guest gets in `internal-error`, also the text
/// of a failed check of `access`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn get_guest_oplog_chunk<R: Future<Output = Result<ComponentRevision, String>>>(
    components: Arc<dyn ComponentService>,
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    owner_component_id: ComponentId,
    owner_kind: OwnerKind,
    agent_type_name: Option<&AgentTypeName>,
    next_oplog_index: OplogIndex,
    continued: Option<ComponentRevision>,
    revision_at: impl FnOnce(OplogIndex) -> R,
    count: usize,
    claims: ClaimVisibility,
    access: &mut impl OwnerStartAccess,
) -> Result<PublicOplogChunk, String> {
    let retention = oplog_service
        .retention(owned_agent_id, agent_mode)
        .await
        .map_err(|error| error.to_string())?;
    let revision = match continued {
        Some(revision) => revision,
        None => revision_at(next_oplog_index).await?,
    };
    read_public_oplog_chunk(
        components,
        oplog_service,
        owned_agent_id,
        agent_mode,
        retention,
        owner_component_id,
        owner_kind,
        agent_type_name,
        revision,
        next_oplog_index,
        count,
        None,
        claims,
        &mut GuestChunk::new(next_oplog_index, count, access),
        &mut None,
    )
    .await
    .map(|(chunk, _)| chunk)
    .map_err(guest_oplog_read_error)
}

/// The next batch of a guest `search-oplog` resource whose cursor is `next_oplog_index`. The
/// batch reads the retention of the oplog. [`guest_search_start`] gives the start of the batch
/// and the component revision to decode its first entry with, and [`guest_search_batch`] cuts
/// the batch to the window of the grant from the cursor. `continued` is the revision of a search
/// that already ran a batch; a new search takes the revision at its start from `revision_at`. A
/// batch whose start is after its window scans no candidates and moves the cursor to the start.
/// The attribution of an entry reads an owning `Start` outside the window only after `access`
/// allows it. Apart from the candidates and these owners, the batch reads only metadata: the last
/// index of the oplog, the `Create` entry of a standalone owner, and what `revision_at` reads. The
/// error is the text that the guest gets in `internal-error`, also the text of a failed check of
/// `access`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn search_guest_oplog<R: Future<Output = Result<ComponentRevision, String>>>(
    components: Arc<dyn ComponentService>,
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    owner_component_id: ComponentId,
    owner_kind: OwnerKind,
    agent_type_name: Option<&AgentTypeName>,
    next_oplog_index: OplogIndex,
    last_oplog_index: Option<OplogIndex>,
    page_size: usize,
    continued: Option<ComponentRevision>,
    revision_at: impl FnOnce(OplogIndex) -> R,
    query: &str,
    configured: ScanBudget,
    claims: ClaimVisibility,
    access: &mut impl OwnerStartAccess,
) -> Result<PublicOplogSearchResult, String> {
    let query = Query::parse(query)?;
    let retention = oplog_service
        .retention(owned_agent_id, agent_mode)
        .await
        .map_err(|error| error.to_string())?;
    let (start, revision) =
        guest_search_start(retention, next_oplog_index, continued, revision_at).await?;
    // The scanner caps each storage read at the remaining entry budget, even when a chunk has no
    // matches, so the budget of the batch keeps the scan inside the window of its grant.
    let window = NonZeroU64::new(page_size as u64).expect("search page size is nonzero");
    match guest_search_batch(next_oplog_index, window, start, configured) {
        GuestSearchBatch::SkipTo(start) => {
            let last_index = match last_oplog_index {
                Some(last_index) => last_index,
                None => oplog_service
                    .get_last_index(owned_agent_id, agent_mode)
                    .await
                    .map_err(|error| error.to_string())?,
            };
            Ok(PublicOplogSearchResult {
                entries: Vec::new(),
                next_oplog_index: start,
                current_component_revision: revision,
                last_index,
            })
        }
        GuestSearchBatch::Read { start, budget } => search_public_oplog(
            components,
            oplog_service,
            owned_agent_id,
            agent_mode,
            retention,
            owner_component_id,
            owner_kind,
            agent_type_name,
            revision,
            next_oplog_index,
            start,
            last_oplog_index,
            page_size,
            &query,
            budget,
            claims,
            access,
        )
        .await
        .map_err(guest_oplog_read_error),
    }
}

/// The text of a failed guest oplog read. The guest gets it in `internal-error`, because the
/// guest oplog API has no case for an expired read. An entry or a query without a public form
/// gives its own text, and every other error gives its display text, so an expired read names
/// the expired cause and the retained start.
pub fn guest_oplog_read_error(error: WorkerExecutorError) -> String {
    match error {
        WorkerExecutorError::Unknown { details } => details,
        other => other.to_string(),
    }
}

/// The cursor of an oplog page of `query` whose next unread entry is `next_oplog_index`. A page has
/// a cursor if and only if the oplog has entries after the page within its range. This is also true
/// when the page itself is empty, because a search spent its scan budget before any match.
pub fn oplog_page_cursor(
    next_oplog_index: OplogIndex,
    current_component_revision: ComponentRevision,
    last_index: OplogIndex,
    query: Option<&str>,
) -> Option<OplogCursor> {
    (next_oplog_index <= last_index).then(|| OplogCursor {
        next_oplog_index: next_oplog_index.as_u64(),
        current_component_revision: current_component_revision.into(),
        query_hash: OplogCursor::query_hash(query),
        scan_to: None,
    })
}

/// Refuses a cursor of the pages of another query as stale, because continuing it would mix the
/// results of two reads. The check reads no storage, so a read makes it before it resolves the
/// agent: a mismatched cursor then fails the same way whether or not the agent and its storage
/// can be read.
pub fn check_oplog_cursor_query(
    owned_agent_id: &OwnedAgentId,
    cursor: Option<&OplogCursor>,
    query: Option<&str>,
) -> Result<(), WorkerExecutorError> {
    match cursor {
        Some(cursor) if cursor.query_hash != OplogCursor::query_hash(query) => {
            Err(WorkerExecutorError::StaleCursor {
                agent_id: owned_agent_id.agent_id,
                next_oplog_index: OplogIndex::from_u64(cursor.next_oplog_index),
                reason: StaleCursorReason::QueryMismatch,
            })
        }
        _ => Ok(()),
    }
}

/// Where a paged oplog read starts, and the component revision to decode its first entry with:
/// the cursor of the previous page, or else the range start with the revision that
/// [`find_component_revision_at`] gives there. Without either, the read starts at the retained
/// start. A position below the retained start is expired. A cursor outside the range is invalid.
/// The caller checks the query first, with [`check_oplog_cursor_query`].
///
/// A page hands out a cursor only while the oplog has entries after it, and the oplog only grows,
/// so a cursor that points past the last entry did not come from a page of this oplog: the agent
/// was deleted and created again since, or the cursor was made up. It is refused as stale, instead
/// of read as an empty page, which a caller would take for the end of the oplog. The revision of
/// the cursor is not checked, because that would scan the oplog up to the cursor on every page.
pub async fn oplog_page_start(
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    retention: OplogRetention,
    cursor: Option<OplogCursor>,
    range: OplogRange,
) -> Result<(OplogIndex, ComponentRevision), WorkerExecutorError> {
    let start = cursor.as_ref().map_or_else(
        || range.first_index_in(retention.start()),
        |cursor| OplogIndex::from_u64(cursor.next_oplog_index).max(OplogIndex::INITIAL),
    );
    retention.check_agent_from(&owned_agent_id.agent_id, start)?;
    match cursor {
        Some(cursor) => {
            if cursor.next_oplog_index != 0 || cursor.scan_to.is_some() || range != OplogRange::ALL
            {
                range
                    .resume(&cursor)
                    .map_err(|error| WorkerExecutorError::invalid_request(error.to_string()))?;
            }
            let last_index = oplog_service
                .get_last_index(owned_agent_id, agent_mode)
                .await?;
            Ok((
                start,
                oplog_cursor_revision(owned_agent_id, &cursor, last_index)?,
            ))
        }
        None => {
            let revision = find_component_revision_at(
                oplog_service,
                owned_agent_id,
                agent_mode,
                retention,
                start,
            )
            .await?;
            Ok((start, revision))
        }
    }
}

#[cfg(test)]
mod read_error_tests {
    use super::*;
    use crate::services::oplog::tests::{
        default_execution_status, default_last_known_status, make_agent_metadata,
    };
    use crate::services::oplog::{CommitLevel, PrimaryOplogService};
    use crate::services::worker::session_index_tests::UnusedComponentService;
    use crate::storage::indexed::memory::InMemoryIndexedStorage;
    use futures::StreamExt;
    use golem_common::model::account::AccountId;
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::{RetryConfig, Timestamp};
    use golem_service_base::storage::blob::memory::InMemoryBlobStorage;
    use test_r::test;
    use uuid::Uuid;

    /// A durable oplog whose entry 6 is an `End` with a response that does not decode.
    async fn oplog_with_undecodable_end() -> (Arc<dyn OplogService>, OwnedAgentId) {
        let service = Arc::new(
            PrimaryOplogService::new(
                Arc::new(InMemoryIndexedStorage::new()),
                Arc::new(InMemoryBlobStorage::new()),
                1,
                1,
                100,
                32,
                RetryConfig::default(),
            )
            .await,
        );
        let agent_id = crate::test_agent_id("public-oplog-unreadable");
        let environment_id = EnvironmentId::new();
        let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
        let oplog = service
            .open(
                &mut service.lock_lifecycle(&agent_id).await,
                &owned_agent_id,
                AgentMode::Durable,
                None,
                make_agent_metadata(agent_id, AccountId::new(), environment_id),
                default_last_known_status(),
                default_execution_status(AgentMode::Durable),
                None,
            )
            .await
            .unwrap();
        futures::stream::iter(1..=5)
            .for_each(|size| {
                let oplog = &oplog;
                async move {
                    oplog.add(OplogEntry::grow_memory(size)).await.unwrap();
                }
            })
            .await;
        oplog
            .add(OplogEntry::End {
                timestamp: Timestamp::now_utc(),
                start_index: OplogIndex::from_u64(5),
                response: Some(OplogPayload::SerializedInline {
                    bytes: vec![255, 7, 7],
                    cached: None,
                }),
                forced_commit: false,
                span_finished: None,
                span_attributes: None,
            })
            .await
            .unwrap();
        oplog.add(OplogEntry::grow_memory(6)).await.unwrap();
        oplog.commit(CommitLevel::Always).await.unwrap();
        (service, owned_agent_id)
    }

    #[test]
    async fn an_undecodable_payload_fails_the_entry_read_as_unreadable_at_its_index() {
        let (service, owned_agent_id) = oplog_with_undecodable_end().await;

        let error = get_public_oplog_entry(
            Arc::new(UnusedComponentService),
            service,
            &owned_agent_id,
            AgentMode::Durable,
            ComponentId(Uuid::from_u128(0xc0)),
            OwnerKind::ComponentAgent,
            None,
            OplogIndex::from_u64(6),
            Some(ComponentRevision::INITIAL),
            ClaimVisibility::Hidden,
        )
        .await
        .expect_err("an undecodable payload must fail the read");

        assert_unreadable_at_entry_6(&owned_agent_id, error);
    }

    #[test]
    async fn an_undecodable_payload_names_its_entry_and_version_in_a_page_read() {
        let (service, owned_agent_id) = oplog_with_undecodable_end().await;

        let error = get_public_oplog_page(
            Arc::new(UnusedComponentService),
            service,
            &owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            ComponentId(Uuid::from_u128(0xc0)),
            OwnerKind::ComponentAgent,
            None,
            ComponentRevision::INITIAL,
            OplogIndex::from_u64(2),
            PublicOplogPageLimits {
                count: 10,
                max_bytes: 1 << 20,
                max_entry_bytes: 1 << 20,
            },
            ClaimVisibility::Hidden,
        )
        .await
        .err()
        .expect("an undecodable payload must fail the page");

        assert_unreadable_at_entry_6(&owned_agent_id, error);
    }

    #[test]
    async fn an_undecodable_payload_names_its_entry_and_version_in_a_search_page() {
        let (service, owned_agent_id) = oplog_with_undecodable_end().await;

        let error = search_public_oplog_remote(
            Arc::new(UnusedComponentService),
            service,
            &owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            ComponentId(Uuid::from_u128(0xc0)),
            OwnerKind::ComponentAgent,
            None,
            None,
            OplogRange::new(Some(OplogIndex::from_u64(2)), None).unwrap(),
            PublicOplogPageLimits {
                count: 10,
                max_bytes: 1 << 20,
                max_entry_bytes: 1 << 20,
            },
            "end",
            ScanBudget::default(),
            ClaimVisibility::Hidden,
        )
        .await
        .expect_err("an undecodable payload must fail the search");

        assert_unreadable_at_entry_6(&owned_agent_id, error);
    }

    /// The error is `OplogFailed` for the agent that owns the oplog, and names entry 6 and the
    /// version byte that does not decode.
    fn assert_unreadable_at_entry_6(owned_agent_id: &OwnedAgentId, error: WorkerExecutorError) {
        let WorkerExecutorError::OplogFailed {
            agent_id,
            failure: golem_service_base::error::worker_executor::OplogFailure::Failed { details },
        } = &error
        else {
            panic!("expected an unreadable oplog, got {error:?}");
        };
        assert_eq!(*agent_id, owned_agent_id.agent_id);
        assert!(details.contains("at oplog index 6:"), "{details}");
        assert!(
            details.contains("unknown serialization version: 255"),
            "{details}"
        );
    }
}

fn oplog_cursor_revision(
    owned_agent_id: &OwnedAgentId,
    cursor: &OplogCursor,
    last_index: OplogIndex,
) -> Result<ComponentRevision, WorkerExecutorError> {
    let next = OplogIndex::from_u64(cursor.next_oplog_index);
    if next > last_index {
        return Err(stale_oplog_cursor(owned_agent_id, next, last_index));
    }
    cursor.current_component_revision.try_into().map_err(|e| {
        WorkerExecutorError::invalid_request(format!(
            "the oplog cursor {cursor} has an invalid component revision: {e}"
        ))
    })
}

fn stale_oplog_cursor(
    owned_agent_id: &OwnedAgentId,
    next_oplog_index: OplogIndex,
    last_oplog_index: OplogIndex,
) -> WorkerExecutorError {
    WorkerExecutorError::StaleCursor {
        agent_id: owned_agent_id.agent_id,
        next_oplog_index,
        reason: StaleCursorReason::PastEnd { last_oplog_index },
    }
}

#[cfg(test)]
mod tests;

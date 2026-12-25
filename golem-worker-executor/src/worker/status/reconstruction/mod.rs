use super::*;
use golem_common::model::AgentMetadata;
use golem_common::model::component::InstalledPlugin;

/// The problem of a processor checkpoint at `index`, if it has one. A checkpoint whose batch is
/// in flight must hold the delivery snapshot that its retry sends again. A delivery snapshot must
/// decode.
fn checkpoint_delivery_problem(
    index: OplogIndex,
    confirmed_up_to: OplogIndex,
    sending_up_to: OplogIndex,
    delivery: Option<&[u8]>,
) -> Option<String> {
    match delivery {
        None => (sending_up_to > confirmed_up_to).then(|| {
            format!("in-flight checkpoint at oplog index {index} has no delivery snapshot")
        }),
        Some(delivery) => decode::<(InstalledPlugin, AgentMetadata)>(delivery)
            .err()
            .map(|error| format!("failed to decode delivery at oplog index {index}: {error}")),
    }
}

fn delivery_snapshots_are_readable(status: &AgentStatusRecord) -> bool {
    status
        .oplog_processor_checkpoints
        .values()
        .all(|checkpoint| {
            checkpoint_delivery_problem(
                status.oplog_idx,
                checkpoint.confirmed_up_to,
                checkpoint.sending_up_to,
                checkpoint.delivery.as_deref(),
            )
            .is_none()
        })
}

fn validate_delivery_snapshots(
    owned_agent_id: &OwnedAgentId,
    deleted: &DeletedRegions,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> Result<(), UnreadableOplog> {
    entries.iter().try_for_each(|(index, entry)| {
        let problem = match entry {
            OplogEntry::OplogProcessorCheckpoint {
                confirmed_up_to,
                sending_up_to,
                delivery,
                ..
            } if !deleted.is_in_deleted_region(*index) => checkpoint_delivery_problem(
                *index,
                *confirmed_up_to,
                *sending_up_to,
                delivery.as_deref(),
            ),
            _ => None,
        };
        problem.map_or(Ok(()), |problem| {
            Err(UnreadableOplog::new(
                &owned_agent_id.agent_id,
                OplogReadError::corruption(
                    OplogReadSource::Other("oplog processor delivery"),
                    problem,
                ),
            ))
        })
    })
}

impl<'a> StatusOplogReader<'a> {
    pub fn new(
        this: &impl HasOplogService,
        owned_agent_id: &'a OwnedAgentId,
        agent_mode: AgentMode,
        opened: Option<&'a dyn Oplog>,
        horizon: OplogIndex,
    ) -> Self {
        Self {
            service: this.oplog_service(),
            opened,
            owned_agent_id,
            agent_mode,
            horizon,
        }
    }

    pub(super) async fn read_exact(
        &self,
        first: OplogIndex,
        count: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
        if first > self.horizon || count == 0 {
            return Ok(BTreeMap::new());
        }
        let count = count.min(self.horizon.as_u64() - first.as_u64() + 1);
        match self.opened {
            Some(oplog) => oplog.read_exact(first, count).await,
            None => {
                self.service
                    .read_exact(self.owned_agent_id, self.agent_mode, first, count)
                    .await
            }
        }
    }
}

/// Like calculate_last_known_status, but assumes that the oplog exists and has at least a Create entry in it.
pub async fn calculate_last_known_status_for_existing_worker<T>(
    this: &T,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    last_known: Option<AgentStatusRecord>,
) -> Result<AgentStatusRecord, StatusError>
where
    T: HasOplogService + HasConfig + HasComponentService + Sync,
{
    calculate_last_known_status(this, owned_agent_id, agent_mode, last_known)
        .await?
        .ok_or_else(|| "failed to calculate status for existing worker".into())
}

/// Gets the last cached worker status record and the new oplog entries and calculates the new worker
/// status, falling back to a full recompute from the start of the oplog when the cached baseline can
/// no longer be folded forward (e.g. a jump deleted its index).
///
/// This is the no-checkpoint variant; callers that have a [`WorkerService`] should prefer
/// [`calculate_last_known_status_with_checkpoint`] so a jump-induced full recompute can instead fold
/// forward from the clean status checkpoint.
///
/// [`WorkerService`]: crate::services::worker::WorkerService
pub async fn calculate_last_known_status<T>(
    this: &T,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    last_known: Option<AgentStatusRecord>,
) -> Result<Option<AgentStatusRecord>, StatusError>
where
    T: HasOplogService + HasConfig + HasComponentService + Sync,
{
    calculate_last_known_status_with_checkpoint_reader(
        this,
        owned_agent_id,
        agent_mode,
        last_known,
        || async { None },
    )
    .await
}

/// Calculates the latest worker status, folding forward from the freshest usable baseline and, on a
/// fold failure, from the *clean* status checkpoint read from `this`'s [`WorkerService`].
///
/// This is the variant production callers should use: the checkpoint is read from
/// `this.worker_service()`, so callers no longer pass a checkpoint-read closure. The read still
/// happens lazily (only when the live cache baseline cannot be folded), so the common path pays no
/// extra read. See [`calculate_last_known_status_with_checkpoint_reader`] for the baseline order.
///
/// [`WorkerService`]: crate::services::worker::WorkerService
pub async fn calculate_last_known_status_with_checkpoint<T>(
    this: &T,
    owned_agent_id: &OwnedAgentId,
    fingerprint: AgentFingerprint,
    agent_mode: AgentMode,
    last_known: Option<AgentStatusRecord>,
) -> Result<Option<AgentStatusRecord>, StatusError>
where
    T: HasOplogService + HasConfig + HasComponentService + HasWorkerService + Sync,
{
    let worker_service = this.worker_service();
    calculate_last_known_status_with_checkpoint_reader(
        this,
        owned_agent_id,
        agent_mode,
        last_known,
        || async move {
            // The checkpoint is only a fold baseline, and this function has no way to report a
            // read failure: falling back to a full recompute costs time, not correctness.
            worker_service
                .read_status_checkpoint(owned_agent_id, fingerprint, agent_mode)
                .await
                .unwrap_or_else(|err| {
                    tracing::error!(
                        "Failed to read the status checkpoint for {owned_agent_id}: {err}"
                    );
                    None
                })
        },
    )
    .await
}

/// The latest status of the agent: its cached status, folded forward over the entries after it.
/// `None` when the agent does not exist.
pub async fn latest_agent_status<T>(
    this: &T,
    owned_agent_id: &OwnedAgentId,
    fingerprint: AgentFingerprint,
    agent_mode: AgentMode,
) -> Result<Option<AgentStatusRecord>, WorkerExecutorError>
where
    T: HasOplogService + HasConfig + HasComponentService + HasWorkerService + Sync,
{
    let Some(cached) = this.worker_service().get(owned_agent_id).await? else {
        return Ok(None);
    };
    Ok(calculate_last_known_status_with_checkpoint(
        this,
        owned_agent_id,
        fingerprint,
        agent_mode,
        cached.last_known_status,
    )
    .await?)
}

/// Calculates the latest worker status, trying baselines in order of decreasing freshness:
///
/// 1. the live cached status (`last_known`), folded forward — the common cold-load path;
/// 2. on a fold failure (e.g. a jump deleted the cached index, or the cached status is two or more
///    entries below the retained start, so that its fold reads below it and is expired), the
///    *clean* status checkpoint
///    (read lazily via `read_checkpoint`), folded forward — this predates any later jump region and
///    avoids re-reading the whole oplog;
/// 3. a full recompute from the start of the oplog.
///
/// The checkpoint read happens only when the live cache baseline is absent or its fold is
/// impossible, so the common path pays no extra read.
///
/// Most callers should use [`calculate_last_known_status_with_checkpoint`], which sources the
/// checkpoint from `this.worker_service()`. This lower-level variant takes an explicit
/// `read_checkpoint` closure for the few callers that cannot satisfy [`HasWorkerService`] for `this`
/// — notably the `DefaultWorkerService` cold path, which reaches its own `read_status_checkpoint`
/// through `&self` without an owning `Arc`.
pub async fn calculate_last_known_status_with_checkpoint_reader<T, Fut>(
    this: &T,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    last_known: Option<AgentStatusRecord>,
    read_checkpoint: impl FnOnce() -> Fut,
) -> Result<Option<AgentStatusRecord>, StatusError>
where
    T: HasOplogService + HasConfig + HasComponentService + Sync,
    Fut: std::future::Future<Output = Option<AgentStatusRecord>>,
{
    let horizon = this
        .oplog_service()
        .get_last_index(owned_agent_id, agent_mode)
        .await?;
    let reader = StatusOplogReader::new(this, owned_agent_id, agent_mode, None, horizon);
    calculate_status_with_reader(this, &reader, last_known, read_checkpoint).await
}

pub(in crate::worker) async fn calculate_status_with_reader<T, Fut>(
    this: &T,
    reader: &StatusOplogReader<'_>,
    last_known: Option<AgentStatusRecord>,
    read_checkpoint: impl FnOnce() -> Fut,
) -> Result<Option<AgentStatusRecord>, StatusError>
where
    T: HasOplogService + HasConfig + HasComponentService + Sync,
    Fut: std::future::Future<Output = Option<AgentStatusRecord>>,
{
    // 1. Try folding forward from the live cached status.
    if let Some(last_known) = last_known {
        match try_fold_status_from_reader(this, reader, last_known).await {
            Ok(Some(status)) => {
                crate::metrics::workers::record_agent_status_recompute("cache");
                return Ok(Some(status));
            }
            Ok(None) => {}
            Err(error) if is_expired_fold(&error) => {}
            Err(error) => return Err(error),
        }
    }

    // 2. Live cache baseline missing or its fold was impossible (e.g. a jump deleted the cached
    //    index, a revert moved the oplog behind it, or the cached status is two or more entries
    //    below the retained start, so that its fold reads below it and is expired): try folding
    //    from the clean checkpoint.
    if let Some(checkpoint) = read_checkpoint().await
        && let Some(status) = try_fold_status_from_reader(this, reader, checkpoint).await?
    {
        crate::metrics::workers::record_agent_status_recompute("checkpoint");
        return Ok(Some(status));
    }

    // 3. Fall back to a full recompute from the start of the oplog.
    let status = try_fold_status_from_reader(this, reader, AgentStatusRecord::default()).await?;
    if status.is_some() {
        crate::metrics::workers::record_agent_status_recompute("full");
    }
    Ok(status)
}

/// Whether the fold failed because it read below the retained start. The fold reads from the entry
/// after its baseline. So a baseline two or more entries below the retained start cannot fold, but
/// a baseline at the entry before the start, or later, can.
fn is_expired_fold(error: &StatusError) -> bool {
    matches!(
        error,
        StatusError::Unreadable(UnreadableOplog {
            error: crate::services::oplog::OplogReadError::Expired { .. },
            ..
        })
    )
}

/// Folds an acknowledged commit, returning receipt-gap detection and the fixed repair horizon.
#[allow(clippy::too_many_arguments)]
pub(in crate::worker) async fn fold_committed_status<T>(
    this: &T,
    owned_agent_id: &OwnedAgentId,
    oplog: &dyn Oplog,
    agent_mode: AgentMode,
    commit_level: CommitLevel,
    appended_through: OplogIndex,
    mut baseline: AgentStatusRecord,
    mut entries: BTreeMap<OplogIndex, OplogEntry>,
) -> (
    Result<Option<AgentStatusRecord>, StatusError>,
    bool,
    OplogIndex,
)
where
    T: HasOplogService + HasConfig + HasComponentService + Sync,
{
    // Direct commits may return receipts already covered by an earlier catch-up.
    entries.retain(|index, _| *index > baseline.oplog_idx);
    let flushes_buffer = match commit_level {
        CommitLevel::ReportOnly => false,
        CommitLevel::DurableOnly => agent_mode != AgentMode::Ephemeral,
        CommitLevel::Always | CommitLevel::Deferred => true,
    };
    let horizon = baseline
        .oplog_idx
        .max(if flushes_buffer {
            appended_through
        } else {
            OplogIndex::NONE
        })
        .max(
            entries
                .last_key_value()
                .map(|(index, _)| *index)
                .unwrap_or(OplogIndex::NONE),
        );
    let contiguous = match (entries.first_key_value(), entries.last_key_value()) {
        (Some((first, _)), Some((last, _))) => {
            *first == baseline.oplog_idx.next()
                && last.as_u64() - first.as_u64() + 1 == entries.len() as u64
                && *last == horizon
        }
        _ => horizon == baseline.oplog_idx,
    };
    let baseline_is_readable = delivery_snapshots_are_readable(&baseline);
    let deleted = deleted_regions(baseline.deleted_regions.clone(), &entries);
    // Re-read receipts can lack the decoded records that live appends retain. Reconstruct them
    // through the storage path rather than loading payloads in the live fold.
    let has_uncached_session = entries.iter().any(|(index, entry)| {
        !deleted.is_in_deleted_region(*index)
            && matches!(entry, OplogEntry::StreamSession { .. })
            && cached_stream_session_record(entry).is_none()
    });
    if contiguous && baseline_is_readable && !has_uncached_session {
        // Live appends keep the decoded lookup payloads; only a payload without one downloads.
        let status = async {
            validate_delivery_snapshots(owned_agent_id, &deleted, &entries)?;
            hydrate_awaited_rpc_payloads(this, owned_agent_id, agent_mode, &deleted, &mut entries)
                .await?;
            hydrate_lookup_payloads(
                this,
                owned_agent_id,
                agent_mode,
                &baseline,
                &deleted,
                &mut entries,
            )
            .await?;
            let reader =
                StatusOplogReader::new(this, owned_agent_id, agent_mode, Some(oplog), horizon);
            hydrate_initial_pending_evidence(&reader, &mut baseline, &entries).await?;
            update_status_with_new_entries(agent_mode, baseline, entries, &this.config().retry)
                .map_err(StatusError::from)
        }
        .await;
        (status, false, horizon)
    } else {
        // Opened-oplog reads include ephemeral handoffs. Never flush the newer buffered tail.
        let reader = StatusOplogReader::new(this, owned_agent_id, agent_mode, Some(oplog), horizon);
        let baseline = if baseline_is_readable {
            baseline
        } else {
            AgentStatusRecord::default()
        };
        (
            try_fold_status_from_reader(this, &reader, baseline).await,
            true,
            horizon,
        )
    }
}

/// Folds the oplog entries after `baseline.oplog_idx` onto `baseline`.
///
/// Returns `None` when the fold cannot produce a correct result from `baseline` alone:
/// - the oplog does not exist (no `Create` entry);
/// - `baseline` is ahead of the current last oplog index (e.g. a revert truncated the oplog below a
///   stale checkpoint), so there is nothing to fold forward;
/// - a newly added skipped/deleted region covers `baseline.oplog_idx` (see
///   [`update_status_with_new_entries`]), making the baseline unusable.
///
/// On `None` the caller should retry from an earlier baseline (a checkpoint, or the start of the
/// oplog). A `baseline` of [`AgentStatusRecord::default`] (oplog index 0) folds the whole oplog and
/// never hits the region case, so it always succeeds when the oplog exists.
pub async fn try_fold_status_from<T>(
    this: &T,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    baseline: AgentStatusRecord,
) -> Result<Option<AgentStatusRecord>, StatusError>
where
    T: HasOplogService + HasConfig + HasComponentService + Sync,
{
    let horizon = this
        .oplog_service()
        .get_last_index(owned_agent_id, agent_mode)
        .await?;
    let reader = StatusOplogReader::new(this, owned_agent_id, agent_mode, None, horizon);
    try_fold_status_from_reader(this, &reader, baseline).await
}

pub(in crate::worker) async fn try_fold_status_from_reader<T>(
    this: &T,
    reader: &StatusOplogReader<'_>,
    mut baseline: AgentStatusRecord,
) -> Result<Option<AgentStatusRecord>, StatusError>
where
    T: HasOplogService + HasConfig + HasComponentService + Sync,
{
    let owned_agent_id = reader.owned_agent_id;
    let agent_mode = reader.agent_mode;
    if !delivery_snapshots_are_readable(&baseline) {
        return Ok(None);
    }
    let full_rebuild = baseline.oplog_idx == OplogIndex::NONE;
    if full_rebuild && baseline.invocation_results.is_empty() {
        baseline.invocation_results = this.config().invocation_results.membership();
    }
    if full_rebuild && baseline.finished_targets.is_empty() {
        baseline.finished_targets = this.config().invocation_results.finished_targets();
    }

    let last_oplog_index = reader.horizon;

    if last_oplog_index == OplogIndex::NONE {
        // Worker status can only be recovered if we have at least the Create oplog entry, otherwise
        // we cannot recover information like the component version.
        return Ok(None);
    }

    if last_oplog_index < baseline.oplog_idx {
        // The baseline is ahead of the oplog (e.g. a revert truncated it below a stale checkpoint);
        // we cannot fold forward, so the caller must retry from an earlier baseline.
        return Ok(None);
    }

    if baseline.oplog_idx == last_oplog_index {
        return Ok(Some(baseline));
    }

    let chunk_size = this
        .config()
        .invocation_results
        .physical_index_catch_up_chunk_size
        .max(1);

    if full_rebuild {
        return fold_status_with_precomputed_regions(this, reader, baseline, chunk_size).await;
    }

    // The fold continues from its baseline, so it reads every entry after the baseline and moves
    // no start.
    let original_baseline = baseline.clone();
    let mut first = baseline.oplog_idx.next();
    while first <= last_oplog_index {
        let count = (last_oplog_index.as_u64() - first.as_u64() + 1).min(chunk_size);
        let mut entries = reader.read_exact(first, count).await?;
        if entries.is_empty() {
            return Ok(None);
        }
        let next = async {
            let deleted = deleted_regions(baseline.deleted_regions.clone(), &entries);
            hydrate_stream_session_payloads(
                this,
                owned_agent_id,
                agent_mode,
                &deleted,
                &mut entries,
            )
            .await?;
            hydrate_lookup_payloads(
                this,
                owned_agent_id,
                agent_mode,
                &baseline,
                &deleted,
                &mut entries,
            )
            .await?;
            hydrate_initial_pending_evidence(reader, &mut baseline, &entries).await?;
            update_status_with_new_entries_internal(
                agent_mode,
                baseline,
                entries,
                &this.config().retry,
                true,
            )
            .map_err(StatusError::from)
        }
        .await;
        baseline = match next {
            Ok(Some(status)) => status,
            Ok(None) | Err(_) => {
                // A later chunk may revert the entry that failed hydration or folding. Resolve
                // the complete deletion set before treating a retained-history error as fatal.
                return fold_status_with_precomputed_regions(
                    this,
                    reader,
                    original_baseline,
                    chunk_size,
                )
                .await;
            }
        };
        first = baseline.oplog_idx.next();
    }
    Ok(Some(baseline))
}

pub(super) async fn fold_status_with_precomputed_regions<T>(
    this: &T,
    reader: &StatusOplogReader<'_>,
    mut baseline: AgentStatusRecord,
    chunk_size: u64,
) -> Result<Option<AgentStatusRecord>, StatusError>
where
    T: HasOplogService + HasConfig + HasComponentService + Sync,
{
    let owned_agent_id = reader.owned_agent_id;
    let agent_mode = reader.agent_mode;
    let last_oplog_index = reader.horizon;
    // The fold continues from its baseline and moves no start: a full rebuild reads from index 1,
    // so it fails as expired when the retained start is above 1.
    let start = baseline.oplog_idx.next();
    let Some(region_entries) = read_region_entries(reader, start, chunk_size, true).await? else {
        return Ok(None);
    };
    let pending_updates = std::mem::take(&mut baseline.pending_updates);
    let mut regions = fold_regions_from(&baseline, pending_updates, &region_entries);

    if baseline_is_invalidated(&baseline, &regions.deleted, &regions.skipped) {
        if baseline.oplog_idx == OplogIndex::NONE {
            return Err(UnreadableOplog::new(
                &owned_agent_id.agent_id,
                OplogReadError::corruption(
                    OplogReadSource::Other("status regions"),
                    "oplog regions invalidate the empty status baseline",
                ),
            )
            .into());
        }
        return Ok(None);
    }
    baseline.deleted_regions = regions.deleted.clone();
    baseline.skipped_regions = regions.skipped.clone();
    // The queue after the whole range belongs to the status after the last chunk. A status
    // between two chunks has no pending updates; nothing reads them.
    let mut final_pending_updates = Some(std::mem::take(&mut regions.queue).into_open().0);

    let mut first = start;
    while first <= last_oplog_index {
        let count = (last_oplog_index.as_u64() - first.as_u64() + 1).min(chunk_size);
        let mut entries = reader.read_exact(first, count).await?;
        if entries.is_empty() {
            return Ok(None);
        }
        hydrate_stream_session_payloads(
            this,
            owned_agent_id,
            agent_mode,
            &baseline.deleted_regions,
            &mut entries,
        )
        .await?;
        hydrate_lookup_payloads(
            this,
            owned_agent_id,
            agent_mode,
            &baseline,
            &baseline.deleted_regions,
            &mut entries,
        )
        .await?;
        hydrate_initial_pending_evidence(reader, &mut baseline, &entries).await?;
        let last_chunk = entries.keys().next_back() == Some(&last_oplog_index);
        let pending_updates = if last_chunk {
            final_pending_updates.take().unwrap_or_default()
        } else {
            std::mem::take(&mut baseline.pending_updates)
        };
        baseline = update_status_with_precomputed_regions(
            agent_mode,
            baseline,
            entries,
            &this.config().retry,
            FoldedRegions {
                deleted: regions.deleted.clone(),
                skipped: regions.skipped.clone(),
                unreplayed: regions.unreplayed.clone(),
                steps: &regions.steps,
            },
            pending_updates,
        )?;
        first = baseline.oplog_idx.next();
    }
    Ok(Some(baseline))
}

pub(crate) async fn hydrate_stream_session_payloads<T>(
    this: &T,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    deleted_regions: &DeletedRegions,
    entries: &mut BTreeMap<OplogIndex, OplogEntry>,
) -> Result<(), StatusError>
where
    T: HasOplogService + Sync,
{
    validate_delivery_snapshots(owned_agent_id, deleted_regions, entries)?;
    for (index, entry) in entries.iter_mut() {
        if deleted_regions.is_in_deleted_region(*index) {
            continue;
        }
        if let OplogEntry::StreamSession { record, .. } = entry {
            let decoded = this
                .oplog_service()
                .download_payload(owned_agent_id, agent_mode, record.clone())
                .await
                .map_err(|error| {
                    UnreadableOplog::of_payload(
                        &owned_agent_id.agent_id,
                        "stream session payload",
                        *index,
                        error,
                    )
                })?;
            *record = OplogPayload::Inline(Box::new(decoded));
        }
    }
    hydrate_awaited_rpc_payloads(this, owned_agent_id, agent_mode, deleted_regions, entries).await
}

async fn hydrate_awaited_rpc_payloads<T>(
    this: &T,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    deleted_regions: &DeletedRegions,
    entries: &mut BTreeMap<OplogIndex, OplogEntry>,
) -> Result<(), StatusError>
where
    T: HasOplogService + Sync,
{
    for (index, entry) in entries.iter_mut() {
        if deleted_regions.is_in_deleted_region(*index) {
            continue;
        }
        if let OplogEntry::AwaitedRpc { record, .. } = entry {
            let decoded = this
                .oplog_service()
                .download_payload(owned_agent_id, agent_mode, record.clone())
                .await
                .map_err(|error| {
                    UnreadableOplog::of_payload(
                        &owned_agent_id.agent_id,
                        "awaited RPC payload",
                        *index,
                        error,
                    )
                })?;
            *record = OplogPayload::Inline(Box::new(decoded));
        }
    }
    Ok(())
}

/// Loads the request payloads of the address lookups in `entries` and the response payloads of
/// their `End` entries, which the fold of `resolved_names` reads. An `End` is loaded only for a
/// lookup that `baseline` keeps open, or whose `Start` is in `entries` and can link: a DNS query
/// of a record type other than A or AAAA downloads no response.
pub(crate) async fn hydrate_lookup_payloads<T>(
    this: &T,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    baseline: &AgentStatusRecord,
    deleted_regions: &DeletedRegions,
    entries: &mut BTreeMap<OplogIndex, OplogEntry>,
) -> Result<(), StatusError>
where
    T: HasOplogService + Sync,
{
    let mut lookups: HashSet<OplogIndex> = baseline
        .resolved_names
        .following
        .open
        .keys()
        .copied()
        .collect();
    for (index, entry) in entries.iter_mut() {
        if super::resolved_names::reads_start(*index, entry, deleted_regions) {
            if let OplogEntry::Start {
                request: Some(request),
                observational_owner: None,
                ..
            } = entry
            {
                load_payload(this, owned_agent_id, agent_mode, *index, request).await?;
                if super::resolved_names::opens_lookup(*index, request)? {
                    lookups.insert(*index);
                }
            }
        } else if let OplogEntry::End {
            start_index,
            response: Some(response),
            ..
        } = entry
            && lookups.contains(start_index)
            && !deleted_regions.is_in_deleted_region(*index)
        {
            load_payload(this, owned_agent_id, agent_mode, *index, response).await?;
        }
    }
    Ok(())
}

/// Replaces a serialized or external `payload` that holds no decoded value with its decoded
/// value. A payload that does not decode is an unreadable entry at `index`.
async fn load_payload<T, P>(
    this: &T,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    index: OplogIndex,
    payload: &mut OplogPayload<P>,
) -> Result<(), StatusError>
where
    T: HasOplogService + Sync,
    P: desert_rust::BinaryCodec + std::fmt::Debug + Clone + PartialEq + Send + Sync + 'static,
{
    if !matches!(
        payload,
        OplogPayload::External { cached: None, .. }
            | OplogPayload::SerializedInline { cached: None, .. }
    ) {
        return Ok(());
    }
    let decoded = this
        .oplog_service()
        .download_payload(owned_agent_id, agent_mode, payload.clone())
        .await
        .map_err(|error| {
            let source = OplogReadSource::Other("address lookup payload");
            let error = match error {
                OplogPayloadDownloadError::Backend(error) => OplogReadError::source_unavailable(
                    source,
                    format!("failed to load payload at oplog index {index}: {error:#}"),
                ),
                OplogPayloadDownloadError::Corrupt(error) => OplogReadError::corruption(
                    source,
                    format!("failed to load payload at oplog index {index}: {error:#}"),
                ),
            };
            UnreadableOplog::new(&owned_agent_id.agent_id, error)
        })?;
    *payload = OplogPayload::Inline(Box::new(decoded));
    Ok(())
}

pub(super) async fn hydrate_initial_pending_evidence(
    reader: &StatusOplogReader<'_>,
    baseline: &mut AgentStatusRecord,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> Result<(), StatusError> {
    let deleted = deleted_regions(baseline.deleted_regions.clone(), entries);
    for (attached_idx, entry) in entries {
        if deleted.is_in_deleted_region(*attached_idx) {
            continue;
        }
        let Some(StreamSessionRecord::Attached(attached)) = cached_stream_session_record(entry)
        else {
            continue;
        };
        let status = baseline
            .durable_stream_sessions
            .get(&attached.session_key)
            .cloned()
            .unwrap_or_default();
        if status.lifecycle_error.is_some() || status.validated_initial_pending_invocation.is_some()
        {
            continue;
        }
        let mut status = status;
        if !status.validate_initial_attachment_reference(*attached_idx, attached) {
            baseline
                .durable_stream_sessions
                .insert(attached.session_key, status);
            continue;
        }
        let persisted_referent;
        let referent = if let Some(entry) = entries.get(&attached.pending_invocation_oplog_index) {
            Some(entry)
        } else {
            persisted_referent = reader
                .read_exact(attached.pending_invocation_oplog_index, 1)
                .await?;
            persisted_referent.get(&attached.pending_invocation_oplog_index)
        };
        match referent {
            Some(OplogEntry::PendingAgentInvocation {
                invocation_id: idempotency_key,
                ..
            }) => {
                status.apply_pending_invocation(
                    attached.pending_invocation_oplog_index,
                    idempotency_key,
                );
                baseline
                    .durable_stream_sessions
                    .insert(attached.session_key, status);
            }
            _ => {
                status.lifecycle_error = Some(
                    "durable Attached record references a missing or invalid pending invocation"
                        .into(),
                );
                baseline
                    .durable_stream_sessions
                    .insert(attached.session_key, status);
            }
        }
    }
    Ok(())
}
/// Resolve replay exclusions from a fixed committed horizon, independent of later reverts.
pub(crate) async fn skipped_regions_at(
    this: &(impl HasOplogService + Sync),
    owned_agent_id: &OwnedAgentId,
    horizon: OplogIndex,
) -> Result<DeletedRegions, StatusError> {
    let reader = StatusOplogReader::new(this, owned_agent_id, AgentMode::Durable, None, horizon);
    // A manual update invocation changes only the manual admissions, which no skipped region
    // depends on, so the read leaves them out.
    let entries = read_region_entries(&reader, OplogIndex::INITIAL, 1024, false)
        .await?
        .ok_or("Missing fork source history")?;
    Ok(skipped_regions(&entries))
}

/// Fresh protocol facts from committed history, without a Store or a derived status cache.
pub async fn read_awaited_rpc_history(
    this: &(impl HasOplogService + Sync),
    owner: &OwnedAgentId,
    fingerprint: AgentFingerprint,
) -> Result<Option<golem_common::model::oplog::AwaitedRpcHistory>, StatusError> {
    let service = this.oplog_service();
    let mode = AgentMode::Durable;
    let initial = service
        .read_exact(owner, mode, OplogIndex::INITIAL, 1)
        .await?;
    let exact = |entries: &BTreeMap<OplogIndex, OplogEntry>| {
        matches!(
            entries.get(&OplogIndex::INITIAL), Some(OplogEntry::Create { parameters, .. })
                if parameters.agent_id == owner.agent_id
                    && parameters.environment_id == owner.environment_id
                    && parameters.instance_id == fingerprint.0
                    && parameters.agent_mode == mode
        )
    };
    if !exact(&initial) {
        return Ok(None);
    }
    let retention = service.retention(owner, mode).await?;
    let horizon = service.try_get_last_index(owner, mode).await?;
    let reader = StatusOplogReader::new(this, owner, mode, None, horizon);
    let regions = read_region_entries(&reader, retention.start(), 1024, false)
        .await?
        .ok_or("Missing retained awaited RPC history")?;
    let deleted = deleted_regions(DeletedRegions::new(), &regions);
    let mut history = golem_common::model::oplog::AwaitedRpcHistory::default();
    let mut first = retention.start();
    while first <= horizon {
        let count = (horizon.as_u64() - first.as_u64() + 1).min(1024);
        let mut entries = reader.read_exact(first, count).await?;
        for (index, entry) in &mut entries {
            if !deleted.is_in_deleted_region(*index)
                && let OplogEntry::AwaitedRpc { record, .. } = entry
            {
                let decoded = service
                    .download_payload(owner, mode, record.clone())
                    .await
                    .map_err(|error| {
                        UnreadableOplog::of_payload(
                            &owner.agent_id,
                            "awaited RPC payload",
                            *index,
                            error,
                        )
                    })?;
                *record = OplogPayload::Inline(Box::new(decoded));
            }
        }
        for (index, entry) in entries {
            if !deleted.is_in_deleted_region(index) {
                history.apply_entry(index, &entry)?;
            }
        }
        first = OplogIndex::from_u64(first.as_u64() + count);
    }
    if !exact(
        &service
            .read_exact(owner, mode, OplogIndex::INITIAL, 1)
            .await?,
    ) {
        return Ok(None);
    }
    if service.retention(owner, mode).await?.start() != retention.start() {
        return Err("Awaited RPC retention changed during recovery".into());
    }
    Ok(Some(history))
}

/// Reads selected entries from one committed prefix of an exact durable incarnation.
/// `None` means the prefix does not prove retention; unreadable storage is an error.
pub async fn read_retained_oplog_evidence(
    this: &(impl HasOplogService + Sync),
    owner: &OwnedAgentId,
    fingerprint: AgentFingerprint,
    indexes: &[OplogIndex],
) -> Result<Option<BTreeMap<OplogIndex, OplogEntry>>, StatusError> {
    let service = this.oplog_service();
    let mode = AgentMode::Durable;
    let initial = OplogIndex::INITIAL;
    let matches_create = |entries: &BTreeMap<OplogIndex, OplogEntry>| {
        matches!(entries.get(&initial), Some(OplogEntry::Create { parameters, .. })
            if parameters.agent_id == owner.agent_id
                && parameters.environment_id == owner.environment_id
                && parameters.instance_id == fingerprint.0
                && parameters.agent_mode == mode)
    };

    if !matches_create(&service.read_exact(owner, mode, initial, 1).await?) {
        return Ok(None);
    }
    let retention = service.retention(owner, mode).await?;
    let horizon = service.try_get_last_index(owner, mode).await?;
    if indexes
        .iter()
        .any(|index| !retention.retains(*index) || *index > horizon)
    {
        return Ok(None);
    }

    let reader = StatusOplogReader::new(this, owner, mode, None, horizon);
    // A revert only drops entries before itself, so only a revert after the first requested
    // index can drop evidence: the scan starts there, not at the retained start. Create remains
    // separately readable for identity, even below this boundary.
    let first = indexes.iter().min().copied().unwrap_or(horizon.next());
    let regions = read_region_entries(&reader, first, 1024, false)
        .await?
        .ok_or("Missing retained oplog history")?;
    let deleted = deleted_regions(DeletedRegions::new(), &regions);
    if indexes
        .iter()
        .any(|index| deleted.is_in_deleted_region(*index))
    {
        return Ok(None);
    }

    let mut evidence = BTreeMap::new();
    for &index in indexes {
        let mut entries = reader.read_exact(index, 1).await?;
        let entry = entries
            .remove(&index)
            .ok_or("Missing retained oplog evidence")?;
        evidence.insert(index, entry);
    }
    // A delete and recreate can reuse indexes without changing the shard assignment.
    if !matches_create(&service.read_exact(owner, mode, initial, 1).await?) {
        return Ok(None);
    }
    // In particular, a read of Create alone bypasses the retention layer's expiry check.
    let retention = service.retention(owner, mode).await?;
    if indexes.iter().any(|index| !retention.retains(*index)) {
        return Ok(None);
    }
    Ok(Some(evidence))
}

/// The retained entries from `first` to the horizon of `reader` that the region fold reads: the
/// reverts, the update entries, and the manual update invocations when
/// `manual_admissions` is true. The read does not move `first`, so a `first` below the retained
/// start fails as expired.
pub(super) async fn read_region_entries(
    reader: &StatusOplogReader<'_>,
    mut first: OplogIndex,
    chunk_size: u64,
    manual_admissions: bool,
) -> Result<Option<BTreeMap<OplogIndex, OplogEntry>>, UnreadableOplog> {
    let mut regions = BTreeMap::new();
    let horizon = reader.horizon;
    while first <= horizon {
        let count = (horizon.as_u64() - first.as_u64() + 1).min(chunk_size);
        let entries = reader.read_exact(first, count).await?;
        let Some(last) = entries.keys().next_back() else {
            return Ok(None);
        };
        first = last.next();
        regions.extend(entries.into_iter().filter(|(_, entry)| {
            matches!(
                entry,
                OplogEntry::Revert { .. }
                    | OplogEntry::PendingUpdate { .. }
                    | OplogEntry::SuccessfulUpdate { .. }
                    | OplogEntry::FailedUpdate { .. }
            ) || manual_admissions
                && matches!(
                    entry,
                    OplogEntry::PendingAgentInvocation { operation, .. }
                        if operation.manual_update_target().is_some()
                )
        }));
    }
    Ok(Some(regions))
}

#[cfg(test)]
mod tests;

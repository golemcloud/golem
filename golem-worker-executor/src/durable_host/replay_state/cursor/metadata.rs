use super::super::owners::OpenCalls;
use super::*;
use crate::services::agent_filesystem::ReplayScratch;
use crate::services::oplog::{CallTracker, CallTracking};
pub use source::ReplayRead;
mod source {
    use super::*;
    use crate::services::oplog::{OplogReadError, OplogReadSource};
    use std::collections::BTreeMap;

    pub struct ReplayRead(());

    pub struct ForwardSource<'a> {
        oplog: &'a dyn Oplog,
        agent: &'a golem_common::model::AgentId,
        next: Option<OplogIndex>,
        target: OplogIndex,
    }

    impl<'a> ForwardSource<'a> {
        pub fn new(
            oplog: &'a dyn Oplog,
            agent: &'a golem_common::model::AgentId,
            first: OplogIndex,
            target: OplogIndex,
        ) -> Self {
            Self {
                oplog,
                agent,
                next: Some(first),
                target,
            }
        }

        pub async fn next_batch(
            &mut self,
        ) -> Result<Option<BTreeMap<OplogIndex, OplogEntry>>, UnreadableOplog> {
            let Some(next) = self.next.filter(|index| *index <= self.target) else {
                return Ok(None);
            };
            let count = (self.target.as_u64() - next.as_u64() + 1).min(CHUNK_SIZE);
            let entries = self
                .oplog
                .read_exact(&ReplayRead(()).into(), next, count)
                .await?;
            let last = OplogIndex::from_u64(next.as_u64() + count - 1);
            if entries.len() as u64 != count
                || entries.first_key_value().map(|(&idx, _)| idx) != Some(next)
                || entries.last_key_value().map(|(&idx, _)| idx) != Some(last)
            {
                return Err(UnreadableOplog::new(
                    self.agent,
                    OplogReadError::corruption(
                        OplogReadSource::Other("replay"),
                        format!("expected contiguous records {next}..={last}"),
                    ),
                ));
            }
            self.next = (last < self.target).then(|| last.next());
            Ok(Some(entries))
        }
    }
}

/// The first oplog index whose recovery metadata a new replay generation can need.
///
/// A start from an execution snapshot replaces the history `INITIAL.next()..=snapshot_end` with
/// the loaded state and skips it. A snapshot is taken only at a clean boundary: no durable call
/// or scope is open, and no tool attachment endpoint or unread accepted output
/// remains (`PrivateDurableWorkerState::snapshot_boundary_blocker`). Therefore no `Start`,
/// terminal, delivery marker, attachment write, attachment control or attachment re-observation
/// after the snapshot refers to metadata before it, and the scan starts after the snapshot. A
/// consumer stream re-observation can still refer to the retained prefix. The reader captures
/// that evidence without deriving visible recovery metadata from it.
///
/// Revert regions after the snapshot stay in the scanned range, because a later
/// re-observation can refer to an observation that such a region removed. When the skipped
/// regions do not cover the whole replaced prefix, the history before the snapshot is still
/// replayed, and the scan starts at `INITIAL`.
pub fn recovery_metadata_floor(
    skipped_regions: &DeletedRegions,
    snapshot_end: Option<OplogIndex>,
) -> OplogIndex {
    snapshot_end
        .filter(|end| {
            skipped_regions
                .regions()
                .any(|region| region.start <= OplogIndex::INITIAL.next() && region.end >= *end)
        })
        .map_or(OplogIndex::INITIAL, |end| end.next())
}

/// The error of a stored payload of the entry at `index` in the oplog of `agent_id` that did not
/// read. It keeps the entry index, the decoder reason and the read class: a storage that did not
/// answer can read later, and corrupt data fails the agent.
pub(super) fn unreadable_history_payload(
    agent_id: &golem_common::model::AgentId,
    source: &'static str,
    index: OplogIndex,
    error: crate::services::oplog::OplogPayloadDownloadError,
) -> WorkerExecutorError {
    UnreadableOplog::of_payload(agent_id, source, index, error).into()
}

impl ReplayState {
    /// Installs an actor-FIFO status snapshot obtained without holding a cursor lock.
    pub(crate) async fn install_entity_replay_progress(
        &self,
        status: &golem_common::model::AgentStatusRecord,
        horizon: OplogIndex,
    ) -> Result<(), WorkerExecutorError> {
        if status.oplog_idx < horizon {
            return Err(WorkerExecutorError::unexpected_oplog_entry(
                horizon,
                "entity replay metadata covering the committed replay horizon",
                format!("status {} precedes horizon {horizon}", status.oplog_idx),
            ));
        }
        let mut state = self.cursor.state.lock().await;
        state.entity_replay_progress = status.entity_replay_progress.clone();
        state.entity_replay_horizon = status.oplog_idx;
        Ok(())
    }

    pub(crate) async fn new_for_owner(
        scratch: Option<ReplayScratch>,
        owned_agent_id: OwnedAgentId,
        oplog: Arc<dyn Oplog>,
        skipped_regions: DeletedRegions,
        initial_snapshot_skip_end: Option<OplogIndex>,
        owner_tool_operations: Arc<crate::durable_host::tool::operation::OwnerToolOperations>,
        last_oplog_index: OplogIndex,
        wallet: Option<Arc<crate::worker::owner_wallet::OwnerWallet>>,
        never_live: bool,
        overlap: ReplayOverlap,
    ) -> Result<Self, WorkerExecutorError> {
        Self::build(
            scratch,
            owned_agent_id,
            oplog,
            skipped_regions,
            initial_snapshot_skip_end,
            owner_tool_operations,
            last_oplog_index,
            wallet,
            None,
            never_live,
            overlap,
        )
        .await
    }

    /// A cursor over the bootstrap block of a core initializer: it skips the history
    /// `INITIAL.next()..=skip_through` and the operator-reverted `deleted_regions`, and replays up
    /// to `target`. It has no wallet, records no replay events, and does not publish live when it
    /// starts exhausted; `tail` decides what a durable call after the block does.
    /// `never_live` is the mark of the owner.
    pub(crate) async fn new_for_bootstrap(
        scratch: Option<ReplayScratch>,
        owned_agent_id: OwnedAgentId,
        oplog: Arc<dyn Oplog>,
        owner_tool_operations: Arc<crate::durable_host::tool::operation::OwnerToolOperations>,
        deleted_regions: &DeletedRegions,
        skip_through: OplogIndex,
        target: OplogIndex,
        tail: BootstrapTail,
        never_live: bool,
    ) -> Result<Self, WorkerExecutorError> {
        let mut skipped_regions = DeletedRegions::from_regions(deleted_regions.regions().cloned());
        if skip_through > OplogIndex::INITIAL {
            skipped_regions.add(OplogRegion::from_index_range(
                OplogIndex::INITIAL.next()..=skip_through,
            ));
        }
        Self::build(
            scratch,
            owned_agent_id,
            oplog,
            skipped_regions,
            Some(skip_through),
            owner_tool_operations,
            target,
            None,
            Some(tail),
            never_live,
            ReplayOverlap::SERIAL,
        )
        .await
    }

    async fn build(
        scratch: Option<ReplayScratch>,
        owned_agent_id: OwnedAgentId,
        oplog: Arc<dyn Oplog>,
        skipped_regions: DeletedRegions,
        initial_snapshot_skip_end: Option<OplogIndex>,
        owner_tool_operations: Arc<crate::durable_host::tool::operation::OwnerToolOperations>,
        last_oplog_index: OplogIndex,
        wallet: Option<Arc<crate::worker::owner_wallet::OwnerWallet>>,
        bootstrap: Option<BootstrapTail>,
        never_live: bool,
        overlap: ReplayOverlap,
    ) -> Result<Self, WorkerExecutorError> {
        let next_skipped_region = skipped_regions.find_next_deleted_region(OplogIndex::NONE);
        let mut tool_attachment_reconstruction = ToolAttachmentReconstruction::default();
        // The initializer owns a self-contained block. Only the primary cursor needs
        // retained evidence from before its snapshot for consumer re-observations.
        let metadata_floor = match (bootstrap, initial_snapshot_skip_end) {
            (Some(_), Some(anchor)) => anchor.next(),
            _ => recovery_metadata_floor(&skipped_regions, initial_snapshot_skip_end),
        };
        let first = if bootstrap.is_some() {
            metadata_floor
        } else {
            metadata_floor.min(oplog.retention().start())
        };
        let open_calls = Arc::new(OpenCalls::new(&skipped_regions, metadata_floor));
        let installation_horizon = if bootstrap.is_none() && !never_live {
            oplog
                .track_calls(CallTracking::Install(open_calls.tracker()))
                .await
                .0
        } else {
            OplogIndex::NONE
        };
        let metadata = Self::scan_completion_markers(
            FrameStore::new(scratch),
            None,
            &oplog,
            &owned_agent_id.agent_id,
            first,
            metadata_floor,
            last_oplog_index,
            &skipped_regions,
            &mut tool_attachment_reconstruction,
            (bootstrap.is_none() && !never_live).then_some((&open_calls, installation_horizon)),
        )
        .await?;
        let ScannedRecoveryMetadata {
            history,
            completion_markers,
            ordering_points,
            cancel_deliveries,
            stream_activations,
            stream_observations,
            transaction_markers,
            claim_delta,
            invocation_boundaries,
        } = metadata;
        crate::metrics::workers::record_replay_metadata_scan(
            if metadata_floor == OplogIndex::INITIAL {
                "initial"
            } else {
                "snapshot"
            },
            (last_oplog_index.as_u64() + 1).saturating_sub(first.as_u64()),
        );
        let starts = ReplayStarts::default();
        let mut facts = facts::ClaimFacts::default();
        facts.extend(
            claim_delta,
            &invocation_boundaries,
            &stream_observations,
            &skipped_regions,
            &HashMap::new(),
            &starts,
        );
        let reconstruction_claims = starts.reconstruction_claims();
        let invocation_overlap = overlap.initial();
        let cursor = ReplayCursor {
            history,
            target_update: Mutex::new(()),
            owned_agent_id,
            oplog,
            open_calls,
            wallet,
            quota_credit: Default::default(),
            resident_work: Default::default(),
            bootstrap,
            never_live,
            initializer_running: AtomicBool::new(false),
            owner_tool_operations,
            advance_gate: Arc::new(tokio::sync::Mutex::new(())),
            buffered_reads: AtomicUsize::new(0),
            delivery_in_progress: AtomicBool::new(false),
            terminal_reads: AtomicUsize::new(0),
            delivery_failure: std::sync::Mutex::new(None),
            stream_observations: std::sync::Mutex::new(stream_observations),
            overlap,
            invocation_boundaries: std::sync::Mutex::new(invocation_boundaries),
            position: PublishedPosition {
                last_replayed_index: AtomicOplogIndex::from_oplog_index(OplogIndex::NONE),
                last_replayed_non_hint_index: AtomicOplogIndex::from_oplog_index(OplogIndex::NONE),
                has_seen_logs: AtomicBool::new(false),
            },
            replay_target: AtomicOplogIndex::from_oplog_index(last_oplog_index),
            transition_phase: AtomicReplayTransitionPhase::replaying(),
            state: Mutex::new(CursorState {
                suspended_retention: None,
                quota_starts: HashMap::new(),
                last_quota_credit_end: None,
                invocation_overlap,
                skipped_regions,
                next_skipped_region,
                initial_snapshot_skip_end,
                entity_replay_progress: Default::default(),
                entity_replay_horizon: OplogIndex::NONE,
                entity_start_routes: HashMap::new(),
                entity_route_members: HashMap::new(),
                skip_hints_after_delivery: false,
                replay_buffer: Default::default(),
                starts,
                custom_subtrees: HashMap::new(),
                owners: Default::default(),
                facts,
            }),
            unclaimed_retained_starts: RetainedStartCounts::default(),
            reconstruction_claims,
            completion_markers: std::sync::Mutex::new(completion_markers),
            ordering_points: std::sync::Mutex::new(ordering_points),
            cancel_deliveries: std::sync::Mutex::new(cancel_deliveries),
            stream_activations: std::sync::Mutex::new(stream_activations),
            transaction_markers: std::sync::Mutex::new(transaction_markers),
            tool_attachment_reconstruction: std::sync::Mutex::new(tool_attachment_reconstruction),
            attachment_validation_slot: tokio::sync::Semaphore::new(1),
            log_hashes: std::sync::Mutex::new(HashMap::new()),
            pending_replay_events: std::sync::Mutex::new(Vec::new()),
            progress: Notify::new(),
            #[cfg(test)]
            active_body_waits: tokio::sync::watch::Sender::new(0),
            #[cfg(test)]
            primary_publication_gate: std::sync::Mutex::new(None),
            #[cfg(test)]
            retained_claim_miss: std::sync::Mutex::new(None),
        };
        {
            // No concurrency during construction: the replay state is not shared yet, so driving the
            // cursor without anyone to notify is sound.
            let mut tx = cursor.tx().await?;
            tx.move_replay_idx(OplogIndex::INITIAL).await?; // By this we handle initial skipped regions applied by manual updates correctly
            tx.skip_forward().await?;
            cursor.finish_tx(tx);
        }
        // A never-live cursor at the tail does not publish live: it ends through primary
        // settling, which releases its replay events.
        if cursor.bootstrap.is_none() && !cursor.never_live && cursor.at_replay_tail() {
            cursor.publish_live();
        }
        Ok(Self {
            cursor: Arc::new(cursor),
        })
    }

    /// Scans retained history for delivery, transaction, stream, invocation-boundary and
    /// attachment recovery metadata.
    /// Exactly one visible `CompletionDelivered` or `CompletionDiscarded` may reference a
    /// `Start`; duplicates or a conflicting pair are oplog corruption. A stored payload of
    /// `agent_id` that does not read gives an unreadable oplog error at the index of its entry.
    pub(in crate::durable_host::replay_state) async fn scan_completion_markers(
        store: FrameStore,
        base: Option<&ReplayHistory>,
        oplog: &Arc<dyn Oplog>,
        agent_id: &golem_common::model::AgentId,
        first: OplogIndex,
        from: OplogIndex,
        to: OplogIndex,
        skipped_regions: &DeletedRegions,
        attachments: &mut ToolAttachmentReconstruction,
        open_calls: Option<(&OpenCalls, OplogIndex)>,
    ) -> Result<ScannedRecoveryMetadata, WorkerExecutorError> {
        let mut history = ReplayHistory::new(store);
        let mut markers = CompletionMarkers::default();
        let mut ordering_points = OrderingPoints::new();
        let mut cancel_deliveries = CancelDeliveries::new();
        let mut stream_activations = StreamActivations::default();
        let mut stream_observations = StreamObservationPositions::new();
        let mut transaction_markers = TransactionMarkers::new();
        let mut claim_delta = facts::ClaimDelta::default();
        let mut invocation_boundaries = InvocationBoundaries::new();
        let through = open_calls.map_or(to, |(_, horizon)| to.max(horizon));
        let mut source = source::ForwardSource::new(oplog.as_ref(), agent_id, first, through);
        while let Some(mut entries) = source.next_batch().await? {
            // Only the append fold can see buffered entries above the sampled replay target.
            if let Some((calls, _)) = open_calls {
                for (&index, entry) in entries.range(from..) {
                    calls.append(index, entry);
                }
                if through > to {
                    entries.retain(|index, _| *index <= to);
                }
            }
            history.ingest(&entries, from, skipped_regions).await?;
            for (marker_idx, entry) in entries {
                let deleted = skipped_regions.is_in_deleted_region(marker_idx);
                if marker_idx < from {
                    // The snapshot replaced whole calls. Only a claim without a link to
                    // the closed execution can match again. Charge its identity once.
                    if deleted
                        && matches!(
                            entry,
                            OplogEntry::Start {
                                parent_start_index: None,
                                observational_owner: None,
                                invocation_id: None,
                                ..
                            }
                        )
                        && let Some(start) = RecordedStart::of(&entry)
                        && claim_delta.replaced.insert(start, marker_idx).is_none()
                    {
                        history.charge_evidence(marker_idx, &entry)?;
                    }
                    continue;
                }
                if (deleted && matches!(entry, OplogEntry::Start { .. }))
                    || matches!(
                        entry,
                        OplogEntry::Start {
                            function_name: HostFunctionName::Custom(_),
                            ..
                        }
                    )
                {
                    history.charge_evidence(marker_idx, &entry)?;
                }
                if deleted && matches!(entry, OplogEntry::ToolAttachmentControl { .. }) {
                    history.charge_evidence(marker_idx, &entry)?;
                }
                claim_delta.record(marker_idx, &entry, deleted, &mut history)?;
                // Request-body repair merges physical attempts, including frames from
                // deleted regions. They are not positional replay events.
                if let OplogEntry::HostStreamFrame {
                    parent_start_index,
                    kind: golem_common::model::oplog::HostStreamKind::P3HttpRequestBody,
                    ..
                } = &entry
                    && *parent_start_index < marker_idx
                {
                    history.index_http_frame(*parent_start_index, marker_idx)?;
                }
                if let OplogEntry::ToolAttachmentRead {
                    observation,
                    payload,
                    ..
                } = &entry
                {
                    observation
                        .validate_payload_presence(payload.is_some())
                        .map_err(|error| {
                            WorkerExecutorError::runtime(format!(
                                "invalid attachment payload at {marker_idx}: {error:?}"
                            ))
                        })?;
                    attachments
                        .history
                        .observations
                        .insert(marker_idx, *observation.clone());
                }
                if skipped_regions.is_in_deleted_region(marker_idx)
                    && !matches!(
                        entry,
                        OplogEntry::Start { .. }
                            | OplogEntry::End { .. }
                            | OplogEntry::ToolAttachmentControl { .. }
                    )
                {
                    continue;
                }
                let marker = match entry {
                    entry @ (OplogEntry::BeginRemoteTransaction { .. }
                    | OplogEntry::PreCommitRemoteTransaction { .. }
                    | OplogEntry::PreRollbackRemoteTransaction { .. }
                    | OplogEntry::CommittedRemoteTransaction { .. }
                    | OplogEntry::RolledBackRemoteTransaction { .. }) => {
                        let owner = scope_entry_owner(marker_idx, &entry).unwrap();
                        if !skipped_regions.is_in_deleted_region(owner) {
                            transaction_markers
                                .entry(owner)
                                .or_default()
                                .insert(marker_idx, entry);
                        }
                        None
                    }
                    entry @ OplogEntry::Start { .. } => {
                        let OplogEntry::Start {
                            function_name,
                            parent_start_index,
                            observational_owner,
                            invocation_id,
                            request,
                            ..
                        } = entry
                        else {
                            unreachable!("matched a Start entry");
                        };
                        let attachment_write = matches!(
                            function_name,
                            HostFunctionName::GolemToolOutputWrite
                                | HostFunctionName::GolemToolStdinWrite
                        );
                        if attachment_write {
                            let request = request.ok_or_else(|| {
                                WorkerExecutorError::runtime("output write Start has no request")
                            })?;
                            let request = oplog
                                .download_payload_classified(request)
                                .await
                                .map_err(|error| {
                                    unreadable_history_payload(
                                        agent_id,
                                        "replay recovery metadata payload",
                                        marker_idx,
                                        error,
                                    )
                                })?;
                            let request = golem_common::model::oplog::HostRequestToolAttachmentWrite::try_from(request)
                                .map_err(WorkerExecutorError::runtime)?;
                            attachments.requests.insert(marker_idx, request.request);
                        } else if matches!(
                            function_name,
                            HostFunctionName::GolemToolOutputFinish
                                | HostFunctionName::GolemToolStdinFinish
                                | HostFunctionName::GolemToolOutputFail
                                | HostFunctionName::GolemToolStdinFail
                        ) {
                            let request = request.ok_or_else(|| {
                                WorkerExecutorError::runtime(
                                    "attachment terminal Start has no request",
                                )
                            })?;
                            let request = oplog
                                .download_payload_classified(request)
                                .await
                                .map_err(|error| {
                                    unreadable_history_payload(
                                        agent_id,
                                        "replay recovery metadata payload",
                                        marker_idx,
                                        error,
                                    )
                                })?;
                            let attachment = if matches!(
                                function_name,
                                HostFunctionName::GolemToolOutputFail
                                    | HostFunctionName::GolemToolStdinFail
                            ) {
                                golem_common::model::oplog::HostRequestToolAttachmentFail::try_from(
                                    request,
                                )
                                .map_err(WorkerExecutorError::runtime)?
                                .attachment
                            } else {
                                golem_common::model::oplog::HostRequestToolAttachmentFinish::try_from(request)
                                    .map_err(WorkerExecutorError::runtime)?.attachment
                            };
                            attachments.terminal_requests.insert(marker_idx, attachment);
                        }
                        attachments.starts.insert(
                            marker_idx,
                            super::super::AttachmentStartOwnership {
                                parent: parent_start_index,
                                observational_owner,
                                custom_root: matches!(function_name, HostFunctionName::Custom(_))
                                    && invocation_id.is_some(),
                                retained: None,
                            },
                        );
                        None
                    }
                    OplogEntry::End {
                        start_index,
                        response,
                        ..
                    } if attachments.requests.contains_key(&start_index) => {
                        let response = response.ok_or_else(|| {
                            WorkerExecutorError::runtime(format!(
                                "output write End at {marker_idx} has no response"
                            ))
                        })?;
                        let response =
                            oplog
                                .download_payload_classified(response)
                                .await
                                .map_err(|error| {
                                    unreadable_history_payload(
                                        agent_id,
                                        "replay recovery metadata payload",
                                        marker_idx,
                                        error,
                                    )
                                })?;
                        let response =
                            golem_common::model::oplog::HostResponseToolAttachmentWrite::try_from(
                                response,
                            )
                            .map_err(WorkerExecutorError::runtime)?;
                        let request = attachments.requests.get(&start_index).ok_or_else(|| {
                            WorkerExecutorError::runtime("output write End has no indexed request")
                        })?;
                        let metadata = response
                            .outcome
                            .metadata(request, start_index, true)
                            .ok_or_else(|| {
                                WorkerExecutorError::runtime("invalid output write outcome")
                            })?;
                        if request.attachment.creation_start >= start_index
                            || start_index >= marker_idx
                            || !request.attachment.creation_start.is_defined()
                        {
                            return Err(WorkerExecutorError::runtime(
                                "invalid output write chronology",
                            ));
                        }
                        history.charge_metadata(marker_idx, 0)?;
                        attachments.history.writes.insert(marker_idx, metadata);
                        if response.outcome == golem_common::model::oplog::payload::tool_attachment::ToolAttachmentWriteOutcome::HostResourceExhausted {
                            use golem_common::model::oplog::attachment::{ToolAttachmentControlMetadata, ToolAttachmentControl, ToolAttachmentTerminal};
                            attachments.history.controls.insert(marker_idx, ToolAttachmentControlMetadata {
                                attachment: request.attachment,
                                producer_start: Some(start_index),
                                entity_parent_start: None,
                                transition: ToolAttachmentControl::TerminalSelected(ToolAttachmentTerminal::HostResourceExhausted),
                                retained: true,
                            });
                        }
                        if matches!(response.outcome, golem_common::model::oplog::payload::tool_attachment::ToolAttachmentWriteOutcome::Accepted) {
                            let mut ancestor = start_index;
                            while let Some(parent) = attachments.starts.get(&ancestor).and_then(|ownership| ownership.parent) {
                                if parent >= ancestor {
                                    return Err(WorkerExecutorError::runtime(
                                        "invalid accepted tool output ancestor",
                                    ));
                                }
                                ancestor = parent;
                            }
                            attachments.accepted.insert(start_index, marker_idx);
                        }
                        None
                    }
                    OplogEntry::End {
                        start_index,
                        response,
                        ..
                    } if attachments.terminal_requests.contains_key(&start_index) => {
                        use golem_common::model::oplog::attachment::{
                            ToolAttachmentControl, ToolAttachmentControlMetadata,
                        };
                        use golem_common::model::oplog::payload::tool_attachment::ToolAttachmentTerminalOutcome;
                        let response = response.ok_or_else(|| {
                            WorkerExecutorError::runtime("attachment terminal End has no response")
                        })?;
                        let response =
                            oplog
                                .download_payload_classified(response)
                                .await
                                .map_err(|error| {
                                    unreadable_history_payload(
                                        agent_id,
                                        "replay recovery metadata payload",
                                        marker_idx,
                                        error,
                                    )
                                })?;
                        let response = golem_common::model::oplog::HostResponseToolAttachmentTerminalResult::try_from(response)
                            .map_err(WorkerExecutorError::runtime)?;
                        if let ToolAttachmentTerminalOutcome::Selected(terminal) = response.outcome
                        {
                            let bytes = desert_rust::serialized_size(&terminal)
                                .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
                            history.charge_metadata(marker_idx, bytes)?;
                            attachments.history.controls.insert(
                                marker_idx,
                                ToolAttachmentControlMetadata {
                                    attachment: attachments.terminal_requests[&start_index],
                                    producer_start: Some(start_index),
                                    entity_parent_start: None,
                                    transition: ToolAttachmentControl::TerminalSelected(terminal),
                                    retained: true,
                                },
                            );
                        }
                        None
                    }
                    OplogEntry::AgentInvocationStarted { invocation_id, .. } => {
                        invocation_boundaries.insert(
                            marker_idx,
                            RecordedBoundary {
                                kind: BoundaryKind::Started,
                                settles: false,
                                invocation_id,
                            },
                        );
                        None
                    }
                    OplogEntry::AgentInvocationFinished {
                        invocation_id,
                        awaits_settlement,
                        ..
                    } => {
                        invocation_boundaries.insert(
                            marker_idx,
                            RecordedBoundary {
                                kind: BoundaryKind::Finished,
                                settles: !awaits_settlement,
                                invocation_id,
                            },
                        );
                        None
                    }
                    OplogEntry::AgentInvocationFailed {
                        entity_parent_start_index: None,
                        invocation_id,
                        awaits_settlement,
                        ..
                    } => {
                        invocation_boundaries.insert(
                            marker_idx,
                            RecordedBoundary {
                                kind: BoundaryKind::LocalFailure,
                                settles: !awaits_settlement,
                                invocation_id,
                            },
                        );
                        None
                    }
                    OplogEntry::AgentInvocationSettled { invocation_id, .. } => {
                        invocation_boundaries.insert(
                            marker_idx,
                            RecordedBoundary {
                                kind: BoundaryKind::Settled,
                                settles: true,
                                invocation_id,
                            },
                        );
                        None
                    }
                    OplogEntry::CompletionDelivered { start_index, .. } => {
                        Some((start_index, CompletionMarker::Delivered(marker_idx)))
                    }
                    OplogEntry::CompletionDiscarded { start_index, .. } => {
                        Some((start_index, CompletionMarker::Discarded(marker_idx)))
                    }
                    OplogEntry::FilesystemOrderingPoint { anchor, point, .. } => {
                        if !skipped_regions.is_in_deleted_region(marker_idx)
                            && let Some(previous) =
                                ordering_points.insert((anchor, point), marker_idx)
                        {
                            return Err(WorkerExecutorError::runtime(format!(
                                "corrupt oplog: ordering point {point} of the filesystem operation at {anchor} is recorded at {previous} and at {marker_idx}"
                            )));
                        }
                        None
                    }
                    OplogEntry::InvocationCancelDelivered {
                        invocation_id,
                        entity_parent_start_index,
                        ..
                    } => {
                        if !skipped_regions.is_in_deleted_region(marker_idx)
                            && let Some(previous) = cancel_deliveries
                                .insert((invocation_id, entity_parent_start_index), marker_idx)
                        {
                            return Err(WorkerExecutorError::runtime(format!(
                                "corrupt oplog: the cancel request of invocation {invocation_id} is delivered at {previous} and at {marker_idx}"
                            )));
                        }
                        None
                    }
                    OplogEntry::ToolAttachmentControl {
                        attachment,
                        transition,
                        entity_parent_start_index,
                        ..
                    } => {
                        attachments.history.controls.insert(
                            marker_idx,
                            golem_common::model::oplog::attachment::ToolAttachmentControlMetadata {
                                attachment,
                                producer_start: None,
                                entity_parent_start: entity_parent_start_index,
                                transition,
                                retained: true,
                            },
                        );
                        None
                    }
                    OplogEntry::ToolAttachmentRead {
                        observation,
                        entity_parent_start_index,
                        ..
                    } => {
                        attachments.boundaries.insert(marker_idx);
                        let owner = match observation.observation {
                            golem_common::model::durable_stream::StreamConsumerObservation::Guest {
                                parent_start_index,
                                invocation,
                            } => StreamObservationOwner {
                                parent: parent_start_index,
                                invocation,
                            },
                            golem_common::model::durable_stream::StreamConsumerObservation::Host => {
                                StreamObservationOwner {
                                    parent: entity_parent_start_index,
                                    invocation: None,
                                }
                            }
                        };
                        stream_observations.insert(marker_idx, owner);
                        None
                    }
                    OplogEntry::StreamSession { record, .. } => {
                        use golem_common::model::durable_stream::{
                            StreamConsumerObservation, StreamSessionRecord,
                        };
                        let record: StreamSessionRecord = oplog
                            .download_payload_classified(record)
                            .await
                            .map_err(|error| {
                                unreadable_history_payload(
                                    agent_id,
                                    "replay recovery metadata payload",
                                    marker_idx,
                                    error,
                                )
                            })?;
                        if matches!(
                            &record,
                            StreamSessionRecord::ConsumerItemValue(_)
                                | StreamSessionRecord::ConsumerTerminal(_)
                                | StreamSessionRecord::ConsumerOutcome(_)
                        ) && !record.has_supported_format()
                        {
                            return Err(WorkerExecutorError::runtime(format!(
                                "corrupt consumer observation at {marker_idx}"
                            )));
                        }
                        if let Some(original_index) = record.reobserves() {
                            let invalid = |reason: String| {
                                WorkerExecutorError::unexpected_oplog_entry(
                                    marker_idx,
                                    "unchanged logical consumer input",
                                    crate::durable_host::durable_stream::StreamStoreError::CorruptHistory(reason).to_string(),
                                )
                            };
                            if original_index >= marker_idx {
                                return Err(invalid(
                                    "consumer re-observation does not reference an earlier record"
                                        .into(),
                                ));
                            }
                            // An extension can refer to either the published prefix or the
                            // private suffix. Deleted observations remain evidence in both.
                            oplog
                                .retention()
                                .check_agent_read(agent_id, original_index, 1)?;
                            let source = base.filter(|_| original_index < from).unwrap_or(&history);
                            let Some(OplogEntry::StreamSession {
                                record: original, ..
                            }) = source.session(original_index).await?
                            else {
                                return Err(invalid(
                                    "consumer re-observation does not reference a consumer record"
                                        .into(),
                                ));
                            };
                            let original = oplog
                                .download_payload_classified(original)
                                .await
                                .map_err(|error| {
                                    unreadable_history_payload(
                                        agent_id,
                                        "consumer re-observation original",
                                        original_index,
                                        error,
                                    )
                                })?;
                            if !record.matches_reobserved(&original) {
                                return Err(invalid(format!(
                                    "consumer re-observation at {marker_idx} differs from original at {original_index}"
                                )));
                            }
                        }
                        if let StreamSessionRecord::AttachmentActivated(record) = &record
                            && !skipped_regions.is_in_deleted_region(marker_idx)
                        {
                            stream_activations.record(&record.key, marker_idx);
                        }
                        let observation = match record {
                            StreamSessionRecord::ConsumerItemValue(record) => {
                                Some(record.observation)
                            }
                            StreamSessionRecord::ConsumerTerminal(record)
                            | StreamSessionRecord::ConsumerOutcome(record) => {
                                Some(record.observation)
                            }
                            _ => None,
                        };
                        if let Some(StreamConsumerObservation::Guest {
                            parent_start_index,
                            invocation,
                        }) = observation
                        {
                            stream_observations.insert(
                                marker_idx,
                                StreamObservationOwner {
                                    parent: parent_start_index,
                                    invocation,
                                },
                            );
                        }
                        None
                    }
                    _ => None,
                };
                if let Some((start_index, marker)) = marker
                    && let Some(previous) = markers.insert(start_index, marker)
                {
                    return Err(WorkerExecutorError::runtime(format!(
                        "corrupt oplog: multiple completion-delivery markers reference the durable call Start at {start_index} ({} at {}, {} at {})",
                        previous.entry_name(),
                        previous.index(),
                        marker.entry_name(),
                        marker.index(),
                    )));
                }
            }
        }
        attachments.history.retain_history(skipped_regions);
        attachments.retain(|index| !skipped_regions.is_in_deleted_region(index));
        attachments
            .history
            .validate_observations(skipped_regions)
            .map_err(|error| {
                WorkerExecutorError::runtime(format!("invalid attachment history: {error:?}"))
            })?;
        attachments.index_logical_observations();
        attachments.retain_attachment_owners(&history)?;
        Ok(ScannedRecoveryMetadata {
            history,
            completion_markers: markers,
            ordering_points,
            cancel_deliveries,
            stream_activations,
            stream_observations,
            transaction_markers,
            claim_delta,
            invocation_boundaries,
        })
    }

    /// The first visible invocation boundary (an `AgentInvocationStarted`, an invocation
    /// terminal or an `AgentInvocationSettled`) after the cursor and before `index`. Reads only
    /// the scanned invocation boundaries, never the oplog.
    ///
    /// The `AgentInvocationStarted` of the next invocation keeps a boundary in place while the
    /// cursor drains an invocation's background work past its terminal and its settlement hint:
    /// the cursor reaches that `AgentInvocationStarted` only after the drain ended.
    pub(in crate::durable_host::replay_state) fn invocation_finish_before(
        &self,
        index: OplogIndex,
    ) -> Option<OplogIndex> {
        let after_cursor = self.cursor.last_replayed_index().next();
        if after_cursor >= index {
            return None;
        }
        self.cursor
            .invocation_boundaries
            .lock()
            .unwrap()
            .range(after_cursor..index)
            .next()
            .map(|(index, _)| *index)
    }

    /// The index of the invocation-local failure that terminates the invocation started at
    /// `start`, when its recorded terminal is one: the terminal of that invocation before the
    /// next `AgentInvocationStarted`.
    pub(crate) fn recorded_local_failure_of_invocation(
        &self,
        start: OplogIndex,
    ) -> Option<OplogIndex> {
        let boundaries = self.cursor.invocation_boundaries.lock().unwrap();
        let invocation_id = started_invocation(&boundaries, start)?;
        boundaries
            .range(start.next()..)
            .take_while(|(_, boundary)| boundary.kind != BoundaryKind::Started)
            .find(|(_, boundary)| {
                boundary.invocation_id == invocation_id
                    && matches!(
                        boundary.kind,
                        BoundaryKind::Finished | BoundaryKind::LocalFailure
                    )
            })
            .and_then(|(index, boundary)| {
                (boundary.kind == BoundaryKind::LocalFailure).then_some(*index)
            })
    }

    /// Whether the recorded history closes the invocation anchored at `start`: its
    /// `AgentInvocationSettled` or the next `AgentInvocationStarted` follows it. Its background
    /// work then ended in the recorded run, with every remaining store task parked, so live work
    /// of such a task belongs to a later invocation.
    pub(crate) fn invocation_closed_in_history(&self, start: OplogIndex) -> bool {
        let boundaries = self.cursor.invocation_boundaries.lock().unwrap();
        let invocation_id = started_invocation(&boundaries, start);
        boundaries
            .range(start.next()..)
            .any(|(_, boundary)| match boundary.kind {
                BoundaryKind::Started => true,
                BoundaryKind::Settled => Some(boundary.invocation_id) == invocation_id,
                BoundaryKind::Finished | BoundaryKind::LocalFailure => false,
            })
    }

    /// Whether the recorded history settles `invocation_id`: it holds its `AgentInvocationSettled`,
    /// or its terminal that awaits no settlement.
    pub(crate) fn settles_in_history(
        &self,
        invocation_id: golem_common::model::InvocationId,
    ) -> bool {
        self.cursor
            .invocation_boundaries
            .lock()
            .unwrap()
            .values()
            .any(|boundary| boundary.settles && boundary.invocation_id == invocation_id)
    }

    pub(crate) fn transaction_marker(
        &self,
        owner: OplogIndex,
        predicate: impl Fn(&OplogEntry) -> bool,
    ) -> Option<OplogEntry> {
        self.cursor
            .transaction_markers
            .lock()
            .unwrap()
            .get(&owner)?
            .values()
            .find(|entry| predicate(entry))
            .cloned()
    }

    /// Records a live-appended successful-completion delivery marker in the same map populated by
    /// the replay scan.
    pub(in crate::durable_host::replay_state) fn record_completion_marker(
        &self,
        start_index: OplogIndex,
        marker: CompletionMarker,
    ) {
        let previous = self
            .cursor
            .completion_markers
            .lock()
            .unwrap()
            .insert(start_index, marker);
        if let Some(previous) = previous {
            tracing::warn!(
                "duplicate completion-delivery marker recorded for durable call Start {start_index}: {} at {}, {} at {}",
                previous.entry_name(),
                previous.index(),
                marker.entry_name(),
                marker.index(),
            );
        }
    }

    /// Whether the oplog records that the guest consumed or discarded the successful completion of
    /// the durable call at `start_index`. Such a call has an `End`.
    pub(in crate::durable_host) fn has_completion_marker(&self, start_index: OplogIndex) -> bool {
        self.cursor
            .completion_markers
            .lock()
            .unwrap()
            .get(&start_index)
            .is_some()
    }

    pub fn record_discarded_completion(&self, start_index: OplogIndex, marker_index: OplogIndex) {
        self.record_completion_marker(start_index, CompletionMarker::Discarded(marker_index));
    }

    pub fn record_delivered_completion(&self, start_index: OplogIndex, marker_index: OplogIndex) {
        self.record_completion_marker(start_index, CompletionMarker::Delivered(marker_index));
    }

    /// Sets the replay target. This is a phase-boundary operation (e.g. refreshing the target
    /// before replay resumes); it must not race with concurrent cursor advances.
    ///
    /// The completion-marker map and the other scanned recovery metadata, including the
    /// invocation finishes, are kept in sync with the visible prefix `[.., target]`:
    ///
    /// - Growing the target makes a previously invisible oplog range visible, so the newly
    ///   visible range `(old_target, new_target]` is scanned for completion-delivery markers
    ///   *before* the new target is published. A cursor whose target grows past a marker must park
    ///   the marked `End` instead of delivering it.
    ///   The merged additions are validated (duplicate markers for the same `Start` are oplog
    ///   corruption) before anything is mutated.
    /// - Shrinking the target hides part of the oplog, so markers beyond the new target are
    ///   removed *before* the smaller target is published — a later regrowth rescans the exposed
    ///   range and rediscovers them (without false duplicate-marker errors), and delivery-time
    ///   validation ([`Self::await_resolution_outcome`]) never sees a marker outside the visible
    ///   prefix.
    ///
    /// Both directions run under the cursor transaction lock, so replay cannot advance while the
    /// map and the target are being updated.
    pub async fn set_replay_target(
        &self,
        new_target: OplogIndex,
    ) -> Result<(), WorkerExecutorError> {
        let cursor = &*self.cursor;
        // Serialize builders, not readers. The previous target remains usable for the
        // entire source walk, including any payload downloads and scratch writes.
        let _update = cursor.target_update.lock().await;
        let base = cursor.replay_target();
        let staged = if new_target > base {
            if let Some(wallet) = &cursor.wallet {
                wallet.check_replay_extension()?;
            }
            let skipped = cursor.state.lock().await.skipped_regions.clone();
            let mut attachments = cursor
                .tool_attachment_reconstruction
                .lock()
                .unwrap()
                .clone();
            let delta = Self::scan_completion_markers(
                cursor.history.frame_store(),
                Some(&cursor.history),
                &cursor.oplog,
                &cursor.owned_agent_id.agent_id,
                base.next(),
                base.next(),
                new_target,
                &skipped,
                &mut attachments,
                None,
            )
            .await?;
            Some((delta, attachments))
        } else {
            None
        };
        self.with_tx(async |tx| {
            let old_target = cursor.replay_target();
            if old_target != base {
                return Err(WorkerExecutorError::recovery_required("replay target changed during staging"));
            }
            if let Some(index) = tx.st.last_quota_credit_end
                && index > new_target
            {
                return Err(WorkerExecutorError::runtime(format!(
                    "cannot shrink replay target to {new_target} after applying quota credit at {index}"
                )));
            }
            match new_target.cmp(&old_target) {
                std::cmp::Ordering::Equal => {}
                std::cmp::Ordering::Less => {
                    if let Some(wallet) = &cursor.wallet { wallet.reopen_replay_prefix()?; }
                    cursor.history.truncate(new_target, &tx.st);
                    tx.st.replay_buffer.clear();
                    tx.st.quota_starts.retain(|index, _| *index <= new_target);
                    tx.prune_retained_starts(|idx| idx > new_target);
                    tx.st.owners.truncate_after(new_target);
                    tx.st.facts.truncate(new_target);
                    tx.st.custom_subtrees.retain(|member, root| *member <= new_target && *root <= new_target);
                    cursor
                        .completion_markers
                        .lock()
                        .unwrap()
                        .truncate_after(new_target);
                    cursor.ordering_points.lock().unwrap().retain(|_, index| *index <= new_target);
                    cursor.cancel_deliveries.lock().unwrap().retain(|_, index| *index <= new_target);
                    cursor.stream_activations.lock().unwrap().truncate_after(new_target);
                    cursor.stream_observations.lock().unwrap().retain(|index, _| *index <= new_target);
                    cursor.transaction_markers.lock().unwrap().retain(|_, entries| {
                        entries.retain(|index, _| *index <= new_target);
                        !entries.is_empty()
                    });
                    cursor.invocation_boundaries.lock().unwrap().retain(|index, _| *index <= new_target);
                    cursor.tool_attachment_reconstruction.lock().unwrap()
                        .truncate(new_target);
                }
                std::cmp::Ordering::Greater => {
                    let (delta, attachments) = staged.expect("growth was staged");
                    let ScannedRecoveryMetadata {
                        history,
                        completion_markers: additions,
                        ordering_points,
                        cancel_deliveries,
                        stream_activations,
                        stream_observations,
                        transaction_markers,
                        claim_delta,
                        invocation_boundaries,
                    } = delta;
                    let mut markers = cursor.completion_markers.lock().unwrap();
                    let mut points = cursor.ordering_points.lock().unwrap();
                    let mut cancellations = cursor.cancel_deliveries.lock().unwrap();
                    if !additions.is_empty() {
                        for (start_index, marker) in additions.iter() {
                            // Rediscovering the exact marker already in the map (recorded live by
                            // this instance before the target
                            // grew over it) is idempotent; only a *different* marker for the same
                            // `Start` is oplog corruption.
                            if let Some(previous) = markers.get(start_index)
                                && previous != marker
                            {
                                return Err(WorkerExecutorError::runtime(format!(
                                    "corrupt oplog: multiple completion-delivery markers reference the durable call Start at {start_index} ({} at {}, {} at {})",
                                    previous.entry_name(),
                                    previous.index(),
                                    marker.entry_name(),
                                    marker.index(),
                                )));
                            }
                        }
                    }
                    {
                        for (key, index) in &ordering_points {
                            // A marker this instance appended live is rediscovered at the same
                            // index; another index for the same point is oplog corruption.
                            if let Some(previous) = points.get(key)
                                && previous != index
                            {
                                let (anchor, point) = key;
                                return Err(WorkerExecutorError::runtime(format!(
                                    "corrupt oplog: ordering point {point} of the filesystem operation at {anchor} is recorded at {previous} and at {index}"
                                )));
                            }
                        }
                    }
                    {
                        for (key, index) in &cancel_deliveries {
                            // A marker this instance appended live is rediscovered at the same
                            // index; another index for the same delivery is oplog corruption.
                            if let Some(previous) = cancellations.get(key)
                                && previous != index
                            {
                                let (invocation_id, _) = key;
                                return Err(WorkerExecutorError::runtime(format!(
                                    "corrupt oplog: the cancel request of invocation {invocation_id} is delivered at {previous} and at {index}"
                                )));
                            }
                        }
                    }
                    let charges = history.reserve_growth(&cursor.history, &tx.st)?;
                    if let Some(wallet) = &cursor.wallet { wallet.reopen_replay_prefix()?; }
                    for (bytes, extra) in charges {
                        bytes.lock().unwrap().merge(extra);
                    }
                    for (start_index, marker) in additions.by_start {
                        markers.insert(start_index, marker);
                    }
                    points.extend(ordering_points);
                    cancellations.extend(cancel_deliveries);
                    cursor.stream_activations.lock().unwrap().extend(stream_activations);
                    cursor.history.extend(history);
                    let st = &mut *tx.st;
                    st.facts.extend(claim_delta, &invocation_boundaries, &stream_observations, &st.skipped_regions, &st.custom_subtrees, &st.starts);
                    cursor.stream_observations.lock().unwrap().extend(stream_observations);
                    {
                        let mut current = cursor.transaction_markers.lock().unwrap();
                        for (owner, entries) in transaction_markers {
                            current.entry(owner).or_default().extend(entries);
                        }
                    }
                    cursor.invocation_boundaries.lock().unwrap().extend(invocation_boundaries);
                    let mut current = cursor.tool_attachment_reconstruction.lock().unwrap();
                    current.starts.extend(attachments.starts);
                    current.accepted.extend(attachments.accepted);
                    current.requests = attachments.requests;
                    current.terminal_requests = attachments.terminal_requests;
                    current.history = attachments.history;
                    current.boundaries = attachments.boundaries;
                    current.index_logical_observations();
                }
            }
            if new_target > cursor.last_replayed_index() {
                cursor.transition_phase.resume_replay();
                if let Some(resident_work) = cursor.resident_work.get() {
                    resident_work.begin_replay();
                }
                cursor
                    .pending_replay_events
                    .lock()
                    .unwrap()
                    .retain(|event| !matches!(event, ReplayEvent::ReplayFinished));
            }
            cursor.replay_target.set(new_target);
            if new_target > old_target && cursor.last_replayed_index() == old_target {
                tx.move_replay_idx(old_target).await?;
            } else if cursor.at_replay_tail()
                && let Some(wallet) = &cursor.wallet
            {
                wallet.finish_replay_prefix();
            }
            if new_target != old_target {
                tx.notify_progress = true;
            }
            Ok(())
        })
        .await
    }
}

/// The invocation id of the visible `AgentInvocationStarted` at `start`.
fn started_invocation(
    boundaries: &InvocationBoundaries,
    start: OplogIndex,
) -> Option<golem_common::model::InvocationId> {
    boundaries
        .get(&start)
        .filter(|boundary| boundary.kind == BoundaryKind::Started)
        .map(|boundary| boundary.invocation_id)
}

impl ReplayCursor {
    /// Whether `head` is an ordering point anchored at an entity `Start` whose reconstruction is
    /// still held. Such an effect follows the entity's terminal, so the holder consumes the
    /// ordering point, not the body, which settled already.
    pub(in crate::durable_host::replay_state) fn held_entity_consumes(
        &self,
        head: &OplogEntry,
    ) -> bool {
        matches!(
            head,
            OplogEntry::FilesystemOrderingPoint { anchor, .. }
                if self.reconstruction_claims.is_reconstruction_held(*anchor)
        )
    }

    /// The index of the first `AgentInvocationSettled` after `anchor` that the cursor passed,
    /// of the invocation `invocation_id`, or of any invocation without it.
    pub(in crate::durable_host::replay_state) fn settled_after(
        &self,
        anchor: OplogIndex,
        invocation_id: Option<&golem_common::model::InvocationId>,
    ) -> Option<OplogIndex> {
        let passed = self.last_replayed_index();
        if passed <= anchor {
            return None;
        }
        self.invocation_boundaries
            .lock()
            .unwrap()
            .range(anchor.next()..=passed)
            .find(|(_, boundary)| {
                boundary.kind == BoundaryKind::Settled
                    && invocation_id.is_none_or(|id| boundary.invocation_id == *id)
            })
            .map(|(index, _)| *index)
    }
}

#[cfg(test)]
pub(super) mod read_error_tests {
    use super::*;
    use crate::durable_host::replay_state::tests::start_named;
    use crate::services::oplog::tests::{
        default_execution_status, default_last_known_status, make_agent_metadata,
    };
    use crate::services::oplog::{CommitLevel, OplogService, PrimaryOplogService};
    use crate::storage::indexed::memory::InMemoryIndexedStorage;
    use golem_common::model::account::AccountId;
    use golem_common::model::agent::AgentMode;
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::oplog::{
        HostResponse, HostResponseMonotonicClockTimestamp, OplogPayload,
    };
    use golem_common::model::{RetryConfig, Timestamp};
    use golem_service_base::error::worker_executor::OplogFailure;
    use golem_service_base::storage::blob::memory::InMemoryBlobStorage;
    use test_r::test;

    /// An empty durable primary oplog in memory. Its first added entry has the index 1.
    pub async fn open_primary_oplog(name: &str) -> (OwnedAgentId, Arc<dyn Oplog>) {
        let service = PrimaryOplogService::new(
            Arc::new(InMemoryIndexedStorage::new()),
            Arc::new(InMemoryBlobStorage::new()),
            100,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await;
        let agent_id = crate::test_agent_id(name);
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
        (owned_agent_id, oplog)
    }

    /// Appends `entries` from the index 1 and commits them.
    pub async fn append(oplog: &Arc<dyn Oplog>, entries: Vec<OplogEntry>) {
        futures::StreamExt::for_each(futures::stream::iter(entries), |entry| async move {
            oplog.add(entry).await.unwrap();
        })
        .await;
        oplog.commit(CommitLevel::Always).await.unwrap();
    }

    /// Asserts that `error` fails the agent for good at the entry `index` with an undecodable
    /// version byte 255.
    pub(in crate::durable_host::replay_state) fn assert_unreadable_at(
        error: &WorkerExecutorError,
        owned_agent_id: &OwnedAgentId,
        index: u64,
    ) {
        let WorkerExecutorError::OplogFailed {
            agent_id,
            failure: OplogFailure::Failed { details },
        } = error
        else {
            panic!("expected an unreadable oplog, got {error:?}");
        };
        assert_eq!(*agent_id, owned_agent_id.agent_id);
        assert!(
            details.contains(&format!("at oplog index {index}:")),
            "the error does not name entry {index}: {details}"
        );
        assert!(
            details.contains("unknown serialization version: 255"),
            "the error does not name the version byte: {details}"
        );
    }

    #[test]
    async fn a_snapshot_prefix_charges_only_the_latest_unanchored_start_per_identity() {
        let (owner, oplog) = open_primary_oplog("snapshot-start-pressure").await;
        let mut entries = vec![OplogEntry::grow_memory(1)];
        let mut latest = OplogIndex::NONE;
        for ordinal in 0..128 {
            let mut start = start_named(HostFunctionName::Custom("clock".into()));
            let start_index = OplogIndex::from_u64(entries.len() as u64 + 1);
            if ordinal % 2 == 0 {
                latest = start_index;
            } else if let OplogEntry::Start { invocation_id, .. } = &mut start {
                *invocation_id = Some(DurableInvocationId::new(OplogIndex::INITIAL, ordinal));
            }
            entries.push(start);
            entries.push(OplogEntry::End {
                timestamp: Timestamp::now_utc(),
                start_index,
                response: Some(OplogPayload::Inline(Box::new(
                    HostResponse::MonotonicClockTimestamp(HostResponseMonotonicClockTimestamp {
                        nanos: ordinal,
                    }),
                ))),
                forced_commit: false,
                span_finished: None,
                span_attributes: None,
                tool_contract: None,
            });
        }
        let snapshot = OplogIndex::from_u64(entries.len() as u64);
        let skipped = DeletedRegions::from_regions([OplogRegion::from_index_range(
            OplogIndex::INITIAL.next()..=snapshot,
        )]);
        entries.push(start_named(HostFunctionName::MonotonicClockNow));
        append(&oplog, entries).await;

        // Leave enough evidence bytes for one custom name but not a second copy.
        let store = FrameStore::memory_only();
        let mut pressure = ReplayHistory::new(store.clone());
        pressure
            .charge_metadata(OplogIndex::INITIAL, 64 * 1024 * 1024 - 10)
            .unwrap();
        let metadata = ReplayState::scan_completion_markers(
            store,
            None,
            &oplog,
            &owner.agent_id,
            OplogIndex::INITIAL,
            recovery_metadata_floor(&skipped, Some(snapshot)),
            snapshot.next(),
            &skipped,
            &mut ToolAttachmentReconstruction::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(metadata.claim_delta.replaced.len(), 1);
        assert_eq!(metadata.claim_delta.replaced.values().next(), Some(&latest));
        assert!(matches!(
            metadata.history.start(snapshot.next()).await.unwrap(),
            OplogEntry::Start {
                function_name: HostFunctionName::MonotonicClockNow,
                ..
            }
        ));
    }

    #[test]
    async fn an_undecodable_stream_session_payload_fails_the_metadata_scan_at_its_entry() {
        let (owned_agent_id, oplog) = open_primary_oplog("metadata-scan-unreadable").await;
        append(
            &oplog,
            vec![
                OplogEntry::grow_memory(1),
                OplogEntry::grow_memory(2),
                OplogEntry::grow_memory(3),
                OplogEntry::grow_memory(4),
                OplogEntry::grow_memory(5),
                OplogEntry::StreamSession {
                    timestamp: Timestamp::now_utc(),
                    entity_parent_start_index: None,
                    record: OplogPayload::SerializedInline {
                        bytes: vec![255, 7, 7],
                        cached: None,
                    },
                    summary: None,
                    tool_contract: None,
                },
                OplogEntry::grow_memory(6),
            ],
        )
        .await;

        let error = ReplayState::scan_completion_markers(
            FrameStore::memory_only(),
            None,
            &oplog,
            &owned_agent_id.agent_id,
            OplogIndex::INITIAL,
            OplogIndex::INITIAL,
            OplogIndex::from_u64(7),
            &DeletedRegions::new(),
            &mut ToolAttachmentReconstruction::default(),
            None,
        )
        .await
        .err()
        .expect("an undecodable payload must fail the scan");

        assert_unreadable_at(&error, &owned_agent_id, 6);
    }
}

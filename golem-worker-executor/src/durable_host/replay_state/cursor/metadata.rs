use super::*;

/// The ranges of the oplog up to `to` whose recovery metadata a new replay generation can need,
/// in ascending order.
///
/// A start from an execution snapshot replaces the history `INITIAL.next()..=snapshot_end` with
/// the loaded state and skips it, except the open entries of a runtime image: the entries of the
/// invocations and durable calls that were in flight. No other durable call, scope or tool
/// attachment crosses the snapshot. Therefore no `Start`, terminal, delivery marker, attachment
/// write, attachment control or attachment re-observation after the snapshot refers to metadata
/// of a skipped entry before it, and the scan reads only the entries before the snapshot that
/// replay does not skip. A consumer stream re-observation reads its original record directly,
/// wherever it is.
///
/// Revert regions after the snapshot stay in the scanned range, because a later
/// re-observation can refer to an observation that such a region removed.
pub fn recovery_metadata_ranges(
    skipped_regions: &DeletedRegions,
    snapshot_end: Option<OplogIndex>,
    to: OplogIndex,
) -> Vec<OplogRegion> {
    let mut ranges = Vec::new();
    let mut push = |start: OplogIndex, end: OplogIndex| {
        if start <= end {
            ranges.push(OplogRegion { start, end });
        }
    };
    let Some(snapshot_end) = snapshot_end else {
        push(OplogIndex::INITIAL, to);
        return ranges;
    };
    let mut next = OplogIndex::INITIAL.next();
    for region in skipped_regions.regions() {
        if region.start > snapshot_end {
            break;
        }
        if region.start > next {
            push(next, region.start.previous().min(to));
        }
        next = next.max(region.end.next());
    }
    push(next, snapshot_end.min(to));
    push(snapshot_end.next(), to);
    ranges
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
        let metadata_ranges = recovery_metadata_ranges(
            &skipped_regions,
            initial_snapshot_skip_end,
            last_oplog_index,
        );
        let ScannedRecoveryMetadata {
            completion_markers,
            ordering_points,
            cancel_deliveries,
            stream_observations,
            transaction_markers,
            start_invocation_ids,
            invocation_boundaries,
        } = Self::scan_completion_markers(
            &oplog,
            &owned_agent_id.agent_id,
            &metadata_ranges,
            &skipped_regions,
            &mut tool_attachment_reconstruction,
        )
        .await?;
        crate::metrics::workers::record_replay_metadata_scan(
            if initial_snapshot_skip_end.is_some() {
                "snapshot"
            } else {
                "initial"
            },
            metadata_ranges
                .iter()
                .map(|range| range.end.as_u64() - range.start.as_u64() + 1)
                .sum(),
        );
        let starts = ReplayStarts::default();
        let reconstruction_claims = starts.reconstruction_claims();
        let invocation_overlap = overlap.initial();
        let cursor = ReplayCursor {
            owned_agent_id,
            oplog,
            wallet,
            quota_credit: Default::default(),
            bootstrap,
            never_live,
            initializer_running: AtomicBool::new(false),
            owner_tool_operations,
            advance_gate: Arc::new(tokio::sync::Mutex::new(())),
            delivery_in_progress: AtomicBool::new(false),
            terminal_reads: AtomicUsize::new(0),
            delivery_failure: std::sync::Mutex::new(None),
            stream_observations: std::sync::Mutex::new(stream_observations),
            overlap,
            start_invocation_ids: std::sync::Mutex::new(start_invocation_ids),
            invocation_boundaries: std::sync::Mutex::new(invocation_boundaries),
            position: PublishedPosition {
                last_replayed_index: AtomicOplogIndex::from_oplog_index(OplogIndex::NONE),
                last_replayed_non_hint_index: AtomicOplogIndex::from_oplog_index(OplogIndex::NONE),
                has_seen_logs: AtomicBool::new(false),
            },
            replay_target: AtomicOplogIndex::from_oplog_index(last_oplog_index),
            transition_phase: AtomicReplayTransitionPhase::replaying(),
            state: Mutex::new(CursorState {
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
                replay_buffer: VecDeque::new(),
                starts,
                custom_subtrees: HashMap::new(),
                owners: Default::default(),
                pruned_start: None,
            }),
            unclaimed_retained_starts: RetainedStartCounts::default(),
            reconstruction_claims,
            completion_markers: std::sync::Mutex::new(completion_markers),
            ordering_points: std::sync::Mutex::new(ordering_points),
            cancel_deliveries: std::sync::Mutex::new(cancel_deliveries),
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

    /// Scans the `ranges` of the retained history for delivery, transaction, stream,
    /// invocation-boundary and attachment recovery metadata.
    /// Exactly one visible `CompletionDelivered` or `CompletionDiscarded` may reference a
    /// `Start`; duplicates or a conflicting pair are oplog corruption. A stored payload of
    /// `agent_id` that does not read gives an unreadable oplog error at the index of its entry.
    pub(in crate::durable_host::replay_state) async fn scan_completion_markers(
        oplog: &Arc<dyn Oplog>,
        agent_id: &golem_common::model::AgentId,
        ranges: &[OplogRegion],
        skipped_regions: &DeletedRegions,
        attachments: &mut ToolAttachmentReconstruction,
    ) -> Result<ScannedRecoveryMetadata, WorkerExecutorError> {
        const CHUNK_SIZE: u64 = 1024;
        let mut markers = CompletionMarkers::default();
        let mut ordering_points = OrderingPoints::new();
        let mut cancel_deliveries = CancelDeliveries::new();
        let mut stream_observations = StreamObservationPositions::new();
        let mut transaction_markers = TransactionMarkers::new();
        let mut start_invocation_ids = StartsByInvocationId::new();
        let mut invocation_boundaries = InvocationBoundaries::new();
        for range in ranges {
            let to = range.end;
            let mut next = range.start;
            while next <= to {
                let available = u64::from(to) - u64::from(next) + 1;
                let entries = oplog.read_exact(next, CHUNK_SIZE.min(available)).await?;
                let last_read = *entries.last_key_value().unwrap().0;
                for (marker_idx, entry) in entries {
                    if marker_idx > to {
                        break;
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
                            let recorded = RecordedStart::of(&entry)
                                .expect("a Start entry has a recorded identity");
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
                            if let Some(invocation_id) = invocation_id {
                                start_invocation_ids
                                    .entry(invocation_id)
                                    .or_default()
                                    .insert(marker_idx, recorded);
                            }
                            let attachment_write = matches!(
                                function_name,
                                HostFunctionName::GolemToolOutputWrite
                                    | HostFunctionName::GolemToolStdinWrite
                            );
                            if attachment_write {
                                let request = request.ok_or_else(|| {
                                    WorkerExecutorError::runtime(
                                        "output write Start has no request",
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
                                    custom_root: matches!(
                                        function_name,
                                        HostFunctionName::Custom(_)
                                    ) && invocation_id.is_some(),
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
                            let response = oplog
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
                            let request =
                                attachments.requests.get(&start_index).ok_or_else(|| {
                                    WorkerExecutorError::runtime(
                                        "output write End has no indexed request",
                                    )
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
                                WorkerExecutorError::runtime(
                                    "attachment terminal End has no response",
                                )
                            })?;
                            let response = oplog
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
                            if let ToolAttachmentTerminalOutcome::Selected(terminal) =
                                response.outcome
                            {
                                attachments.history.controls.insert(
                                    marker_idx,
                                    ToolAttachmentControlMetadata {
                                        attachment: attachments.terminal_requests[&start_index],
                                        producer_start: Some(start_index),
                                        entity_parent_start: None,
                                        transition: ToolAttachmentControl::TerminalSelected(
                                            terminal,
                                        ),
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
                                    invocation_id,
                                },
                            );
                            None
                        }
                        OplogEntry::AgentInvocationFinished { invocation_id, .. } => {
                            invocation_boundaries.insert(
                                marker_idx,
                                RecordedBoundary {
                                    kind: BoundaryKind::Finished,
                                    invocation_id,
                                },
                            );
                            None
                        }
                        OplogEntry::AgentInvocationFailed {
                            entity_parent_start_index: None,
                            invocation_id,
                            ..
                        } => {
                            invocation_boundaries.insert(
                                marker_idx,
                                RecordedBoundary {
                                    kind: BoundaryKind::LocalFailure,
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
                            crate::durable_host::durable_stream::DurableStreamStore::validate_consumer_reobservation(
                            agent_id, oplog.as_ref(), marker_idx, &record,
                        ).await.map_err(|error| match error {
                            crate::durable_host::durable_stream::StreamStoreError::Unreadable(
                                unreadable,
                            ) => unreadable.into(),
                            error => WorkerExecutorError::unexpected_oplog_entry(
                                marker_idx,
                                "unchanged logical consumer input",
                                error.to_string(),
                            ),
                        })?;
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
                next = last_read.next();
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
        Ok(ScannedRecoveryMetadata {
            completion_markers: markers,
            ordering_points,
            cancel_deliveries,
            stream_observations,
            transaction_markers,
            start_invocation_ids,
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
        self.with_tx(async |tx| {
            let old_target = cursor.replay_target();
            if let Some(index) = tx.st.last_quota_credit_end
                && index > new_target
            {
                return Err(WorkerExecutorError::runtime(format!(
                    "cannot shrink replay target to {new_target} after applying quota credit at {index}"
                )));
            }
            if new_target != old_target
                && let Some(wallet) = &cursor.wallet
            {
                wallet.reopen_replay_prefix()?;
            }
            match new_target.cmp(&old_target) {
                std::cmp::Ordering::Equal => {}
                std::cmp::Ordering::Less => {
                    tx.st.replay_buffer.clear();
                    tx.st.quota_starts.retain(|index, _| *index <= new_target);
                    tx.prune_retained_starts(|idx| idx > new_target);
                    tx.st.owners.truncate_after(new_target);
                    tx.st.pruned_start = None;
                    cursor
                        .completion_markers
                        .lock()
                        .unwrap()
                        .truncate_after(new_target);
                    cursor.ordering_points.lock().unwrap().retain(|_, index| *index <= new_target);
                    cursor.cancel_deliveries.lock().unwrap().retain(|_, index| *index <= new_target);
                    cursor.stream_observations.lock().unwrap().retain(|index, _| *index <= new_target);
                    cursor.start_invocation_ids.lock().unwrap().retain(|_, starts| {
                        starts.retain(|index, _| *index <= new_target);
                        !starts.is_empty()
                    });
                    cursor.transaction_markers.lock().unwrap().retain(|_, entries| {
                        entries.retain(|index, _| *index <= new_target);
                        !entries.is_empty()
                    });
                    cursor.invocation_boundaries.lock().unwrap().retain(|index, _| *index <= new_target);
                    cursor.tool_attachment_reconstruction.lock().unwrap()
                        .truncate(new_target);
                }
                std::cmp::Ordering::Greater => {
                    let mut attachments = cursor.tool_attachment_reconstruction.lock().unwrap().clone();
                    let ScannedRecoveryMetadata {
                        completion_markers: additions,
                        ordering_points,
                        cancel_deliveries,
                        stream_observations,
                        transaction_markers,
                        start_invocation_ids,
                        invocation_boundaries,
                    } = Self::scan_completion_markers(
                        &cursor.oplog,
                        &cursor.owned_agent_id.agent_id,
                        &[OplogRegion::from_index_range(old_target.next()..=new_target)],
                        &tx.st.skipped_regions,
                        &mut attachments,
                    )
                    .await?;
                    if !additions.is_empty() {
                        let mut markers = cursor.completion_markers.lock().unwrap();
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
                        for (start_index, marker) in additions.by_start {
                            markers.insert(start_index, marker);
                        }
                    }
                    {
                        let mut current = cursor.ordering_points.lock().unwrap();
                        for (key, index) in ordering_points {
                            // A marker this instance appended live is rediscovered at the same
                            // index; another index for the same point is oplog corruption.
                            if let Some(previous) = current.insert(key, index)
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
                        let mut current = cursor.cancel_deliveries.lock().unwrap();
                        for (key, index) in cancel_deliveries {
                            // A marker this instance appended live is rediscovered at the same
                            // index; another index for the same delivery is oplog corruption.
                            if let Some(previous) = current.insert(key, index)
                                && previous != index
                            {
                                let (invocation_id, _) = key;
                                return Err(WorkerExecutorError::runtime(format!(
                                    "corrupt oplog: the cancel request of invocation {invocation_id} is delivered at {previous} and at {index}"
                                )));
                            }
                        }
                    }
                    cursor.stream_observations.lock().unwrap().extend(stream_observations);
                    {
                        let mut current = cursor.start_invocation_ids.lock().unwrap();
                        for (invocation_id, starts) in start_invocation_ids {
                            current.entry(invocation_id).or_default().extend(starts);
                        }
                    }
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
                cursor
                    .pending_replay_events
                    .lock()
                    .unwrap()
                    .retain(|event| !matches!(event, ReplayEvent::ReplayFinished));
            }
            cursor.replay_target.set(new_target);
            if cursor.at_replay_tail()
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
    /// The first visible terminal (an `AgentInvocationFinished` or an invocation-local
    /// `AgentInvocationFailed`) of the invocation started at `anchor`, after the cursor and before
    /// `end`. Reads only the scanned invocation boundaries.
    pub(in crate::durable_host::replay_state) fn invocation_terminal_ahead(
        &self,
        anchor: OplogIndex,
        end: OplogIndex,
        skipped_regions: &DeletedRegions,
    ) -> Option<OplogIndex> {
        let next = self.last_replayed_index().next().max(anchor.next());
        if next >= end {
            return None;
        }
        let boundaries = self.invocation_boundaries.lock().unwrap();
        let invocation_id = started_invocation(&boundaries, anchor)?;
        boundaries
            .range(next..end)
            .find(|(index, boundary)| {
                boundary.invocation_id == invocation_id
                    && matches!(
                        boundary.kind,
                        BoundaryKind::Finished | BoundaryKind::LocalFailure
                    )
                    && !skipped_regions.is_in_deleted_region(**index)
            })
            .map(|(index, _)| *index)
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
    use crate::services::oplog::tests::{
        default_execution_status, default_last_known_status, make_agent_metadata,
    };
    use crate::services::oplog::{CommitLevel, OplogService, PrimaryOplogService};
    use crate::storage::indexed::memory::InMemoryIndexedStorage;
    use golem_common::model::account::AccountId;
    use golem_common::model::agent::AgentMode;
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::oplog::OplogPayload;
    use golem_common::model::{RetryConfig, Timestamp};
    use golem_service_base::error::worker_executor::OplogFailure;
    use golem_service_base::storage::blob::memory::InMemoryBlobStorage;
    use test_r::test;

    /// An empty durable primary oplog in memory. Its first added entry has the index 1.
    pub(in crate::durable_host::replay_state) async fn open_primary_oplog(
        name: &str,
    ) -> (OwnedAgentId, Arc<dyn Oplog>) {
        let service = PrimaryOplogService::new(
            Arc::new(InMemoryIndexedStorage::new()),
            Arc::new(InMemoryBlobStorage::new()),
            1,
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
    pub(in crate::durable_host::replay_state) async fn append(
        oplog: &Arc<dyn Oplog>,
        entries: Vec<OplogEntry>,
    ) {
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
                },
                OplogEntry::grow_memory(6),
            ],
        )
        .await;

        let error = ReplayState::scan_completion_markers(
            &oplog,
            &owned_agent_id.agent_id,
            &[OplogRegion::from_range(1..=7)],
            &DeletedRegions::new(),
            &mut ToolAttachmentReconstruction::default(),
        )
        .await
        .err()
        .expect("an undecodable payload must fail the scan");

        assert_unreadable_at(&error, &owned_agent_id, 6);
    }
}

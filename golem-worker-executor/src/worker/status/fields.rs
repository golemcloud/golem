use super::*;
use golem_common::base_model::oplog::QueuedCardEventTransfer;
use golem_common::model::InvocationRequestOperation;
use golem_common::model::agent::PendingBatch;
use golem_common::model::agent::{
    FinishedTarget, FinishedTargetRecord, FinishedTargets, PromiseRecord, PromiseState,
    QueuedWebhookDelivery, WebhookRecord, WebhookState,
};
use golem_common::model::agent::{InvocationPayloadRef, RpcWaiter, WorkerHistory};
use golem_common::model::card::{
    SourceCardTransferConfirmed, SourceCardTransferIndex, SourceCardTransferRecords,
    SourceCardTransferStarted, SourceCardTransferState, StoredCard,
};
use golem_common::model::entity::EntityCreationRecord;
use golem_common::model::webhook::{PendingInvocationRemovalReason, WebhookKind};
use golem_common::model::{AgentId, InvocationCancelScope, InvocationId};
use im::OrdMap;

pub(super) fn calculate_revoked_cards(
    mut revoked_cards: HashSet<golem_common::model::card::CardId>,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> HashSet<golem_common::model::card::CardId> {
    for entry in entries.values() {
        match entry {
            OplogEntry::CardRevoked { card_id, .. } => {
                revoked_cards.insert(*card_id);
            }
            OplogEntry::CardRevokedCascade {
                revoked_card_ids, ..
            } => revoked_cards.extend(revoked_card_ids.iter().copied()),
            OplogEntry::CardInstalled { card, .. } => {
                revoked_cards.remove(&card.card_id());
            }
            _ => {}
        }
    }

    revoked_cards
}

/// The pending invocations after `entries`. The update entries act through their `steps`, which
/// must hold the step of every manual update invocation of `entries`: a manual update invocation
/// leaves the list when a `PendingUpdate` pairs it, when a `FailedUpdate` ends it, or when an
/// entry in a deleted region consumes it, so a revert does not make it run again.
///
/// Skipped history can still contain pending invocations, for example one queued during an
/// update. In a deleted region, an incoming invocation that has not been processed yet stays
/// pending, and an invocation that was attempted there leaves the list.
///
/// The list keeps a lightweight reference to the originating oplog entry; the full invocation
/// payload stays in the oplog and is hydrated on demand by the paths that execute the invocation.
pub(super) fn calculate_pending_invocations(
    initial: PendingInvocations,
    agent_id: Option<&AgentId>,
    steps: &BTreeMap<OplogIndex, UpdateStep>,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
    order: DeadlineOrder,
) -> PendingInvocations {
    // A fold of a long region, such as a status computed from the whole oplog, can push a
    // backlog of schedules in descending order of their deadlines. A batch appends them, and the
    // caller orders the deadlines once after its last region, which costs less than an ordered
    // insertion for each.
    let mut schedules = entries.values().filter(|entry| {
        matches!(
            entry,
            OplogEntry::PendingAgentInvocation {
                not_before: Some(_),
                ..
            }
        )
    });
    let mut result = initial;
    if order == DeadlineOrder::Deferred || schedules.nth(1).is_some() {
        result.batch(|batch| fold_pending_invocations(batch, agent_id, steps, entries));
    } else {
        fold_pending_invocations(&mut result, agent_id, steps, entries);
    }
    result
}

/// How a fold adds the deadlines of the schedules that it pushes to the pending invocations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DeadlineOrder {
    /// A fold of one region, such as a commit: it inserts a single schedule in order, and appends
    /// two or more unordered for its caller to order after the fold.
    PerRegion,
    /// A fold of one chunk of many, such as a reconstruction that reads the oplog in chunks: it
    /// appends every schedule unordered, also a chunk's only one, and the caller orders the
    /// deadlines once after its last chunk.
    Deferred,
}

/// The pending list that [`fold_pending_invocations`] changes.
trait PendingList {
    fn push(&mut self, pending: PendingInvocationRef);
    fn retain(&mut self, keep: impl FnMut(&PendingInvocationRef) -> bool);
    fn start_update_drain(&mut self, admission_index: OplogIndex, deadline: Timestamp);
}

impl PendingList for PendingBatch<'_> {
    fn push(&mut self, pending: PendingInvocationRef) {
        PendingBatch::push(self, pending)
    }

    fn retain(&mut self, keep: impl FnMut(&PendingInvocationRef) -> bool) {
        PendingBatch::retain(self, keep)
    }

    fn start_update_drain(&mut self, admission_index: OplogIndex, deadline: Timestamp) {
        PendingBatch::start_update_drain(self, admission_index, deadline)
    }
}

impl PendingList for PendingInvocations {
    fn push(&mut self, pending: PendingInvocationRef) {
        PendingInvocations::push(self, pending)
    }

    fn retain(&mut self, keep: impl FnMut(&PendingInvocationRef) -> bool) {
        PendingInvocations::retain(self, keep)
    }

    fn start_update_drain(&mut self, admission_index: OplogIndex, deadline: Timestamp) {
        PendingInvocations::start_update_drain(self, admission_index, deadline)
    }
}

fn fold_pending_invocations(
    result: &mut impl PendingList,
    agent_id: Option<&AgentId>,
    steps: &BTreeMap<OplogIndex, UpdateStep>,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) {
    for (oplog_idx, entry) in entries {
        let step = steps.get(oplog_idx);
        if let Some(index) = step.and_then(UpdateStep::consumed_admission) {
            result.retain(|invocation| invocation.oplog_index != index);
        }
        match entry {
            OplogEntry::PendingAgentInvocation {
                timestamp,
                not_before,
                invocation_id: idempotency_key,
                ancestors,
                caller_waits,
                creation_record,
                ..
            } => {
                // A manual update is the only invocation variant without a semantic
                // idempotency key, so we capture its target revision and drop the (freshly
                // generated, unused) idempotency key for it. The region fold decoded the
                // invocation and gave a manual update its step.
                let manual_update_target_revision =
                    step.and_then(UpdateStep::manual_admission_target);
                let idempotency_key = if manual_update_target_revision.is_some() {
                    None
                } else {
                    Some(*idempotency_key)
                };
                result.push(PendingInvocationRef {
                    timestamp: *timestamp,
                    not_before: *not_before,
                    oplog_index: *oplog_idx,
                    idempotency_key,
                    manual_update_target_revision,
                    operation: request_operation(entry),
                    ancestors_here: agent_id
                        .map(|agent_id| ancestors.on(agent_id))
                        .unwrap_or_default(),
                    caller_waits: *caller_waits,
                    creation_record: creation_record.as_deref().cloned(),
                    drain_deadline: None,
                });
            }
            OplogEntry::UpdateDrainStarted {
                update_attempt_index,
                deadline,
                ..
            } => result.start_update_drain(*update_attempt_index, *deadline),
            OplogEntry::AgentInvocationStarted {
                invocation_id: idempotency_key,
                ..
            }
            | OplogEntry::CancelPendingInvocation {
                invocation_id: idempotency_key,
                ..
            } => {
                result.retain(|invocation| !invocation.has_idempotency_key(idempotency_key));
            }
            _ => {}
        }
    }
}

pub(crate) fn calculate_pending_card_events(
    initial: Vec<PendingCardEventRef>,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> Vec<PendingCardEventRef> {
    let mut result = initial;

    for (oplog_idx, entry) in entries {
        match entry {
            OplogEntry::CardEventQueued {
                timestamp,
                entity_parent_start_index,
                event,
            } => {
                result.push(PendingCardEventRef {
                    timestamp: *timestamp,
                    oplog_index: *oplog_idx,
                    entity_parent_start_index: *entity_parent_start_index,
                    event: event.as_ref().clone(),
                });
            }
            OplogEntry::CardInstalled {
                queued_event_index: Some(queued_event_index),
                ..
            } => {
                result.retain(|event| {
                    event.oplog_index != *queued_event_index
                        || !matches!(event.event, QueuedCardEvent::Install(_))
                });
            }
            OplogEntry::CardInstallFailed {
                queued_event_index, ..
            } => {
                result.retain(|event| {
                    event.oplog_index != *queued_event_index
                        || !matches!(
                            event.event,
                            QueuedCardEvent::Install(_) | QueuedCardEvent::TransferReceived(_)
                        )
                });
            }
            OplogEntry::CardRevoked {
                queued_event_index, ..
            } => {
                result.retain(|event| {
                    event.oplog_index != *queued_event_index
                        || !matches!(event.event, QueuedCardEvent::Revoke(_))
                });
            }
            OplogEntry::CardRevokedCascade {
                revoked_card_ids, ..
            } => {
                result.retain(|event| {
                    !matches!(
                        &event.event,
                        QueuedCardEvent::Revoke(revoke)
                            if revoked_card_ids.contains(&revoke.card_id)
                    )
                });
            }
            OplogEntry::CardTransferConfirmed {
                transfer_id,
                source_card_id,
                installed_card_id,
                target_holder,
                ..
            } => {
                result.retain(|event| {
                    !matches!(
                        &event.event,
                        QueuedCardEvent::TransferStarted(transfer)
                            if transfer.transfer_id == *transfer_id
                                && transfer.card_id == *source_card_id
                                && transfer.card.as_ref().is_some_and(|card| card.card_id() == *installed_card_id)
                                && transfer.target_holder == *target_holder
                    )
                });
            }
            OplogEntry::CardTransferred {
                transfer_id,
                source_card_id,
                installed_card_id,
                card,
                ..
            } => {
                result.retain(|event| {
                    !matches!(
                        &event.event,
                        QueuedCardEvent::TransferReceived(receipt)
                            if receipt.transfer_id == *transfer_id
                                && receipt.source_card_id == *source_card_id
                                && receipt.card_id == *installed_card_id
                                && receipt.card.as_ref() == Some(card)
                    )
                });
            }
            _ => {}
        }
    }

    result
}

pub(super) fn calculate_received_card_transfers(
    mut transfers: ReceivedCardTransferIndex,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> ReceivedCardTransferIndex {
    for entry in entries.values() {
        let OplogEntry::CardEventQueued { event, .. } = entry else {
            continue;
        };
        let QueuedCardEvent::TransferReceived(receipt) = event.as_ref() else {
            continue;
        };

        let Some(card) = &receipt.card else {
            transfers.insert(receipt.transfer_id, ReceivedCardTransferState::Conflict);
            continue;
        };

        match transfers.get(&receipt.transfer_id) {
            None => {
                transfers.insert(
                    receipt.transfer_id,
                    ReceivedCardTransferState::Received {
                        source_card_id: receipt.source_card_id,
                        card: card.clone(),
                    },
                );
            }
            Some(ReceivedCardTransferState::Conflict) => {}
            Some(ReceivedCardTransferState::Received {
                source_card_id,
                card: recorded_card,
            }) => {
                if recorded_card != card || *source_card_id != receipt.source_card_id {
                    transfers.insert(receipt.transfer_id, ReceivedCardTransferState::Conflict);
                }
            }
        }
    }

    transfers
}

/// Folds the source-side records of each transfer that the agent started. The first record of
/// each kind is kept; a later record of the same kind that differs from it puts the transfer in
/// conflict.
pub(super) fn calculate_source_card_transfers(
    mut transfers: SourceCardTransferIndex,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> SourceCardTransferIndex {
    enum SourceRecord<'a> {
        Derived(&'a StoredCard),
        Queued(&'a QueuedCardEventTransfer),
        Started(SourceCardTransferStarted),
        Confirmed(SourceCardTransferConfirmed),
    }

    fn keep_first<T: PartialEq>(slot: &mut Option<T>, value: T) -> bool {
        match slot {
            None => {
                *slot = Some(value);
                true
            }
            Some(existing) => *existing == value,
        }
    }

    for entry in entries.values() {
        let (transfer_id, record) = match entry {
            OplogEntry::CardDerived {
                transfer_id: Some(transfer_id),
                card,
                ..
            } => (*transfer_id, SourceRecord::Derived(card.as_ref())),
            OplogEntry::CardEventQueued { event, .. } => {
                let QueuedCardEvent::TransferStarted(transfer) = event.as_ref() else {
                    continue;
                };
                (transfer.transfer_id, SourceRecord::Queued(transfer))
            }
            OplogEntry::CardTransferStarted {
                transfer_id,
                card_id,
                source_holder,
                target_holder,
                ..
            } => (
                *transfer_id,
                SourceRecord::Started(SourceCardTransferStarted {
                    card_id: *card_id,
                    source_holder: source_holder.clone(),
                    target_holder: target_holder.clone(),
                }),
            ),
            OplogEntry::CardTransferConfirmed {
                transfer_id,
                source_card_id,
                installed_card_id,
                target_holder,
                ..
            } => (
                *transfer_id,
                SourceRecord::Confirmed(SourceCardTransferConfirmed {
                    source_card_id: *source_card_id,
                    installed_card_id: *installed_card_id,
                    target_holder: target_holder.clone(),
                }),
            ),
            _ => continue,
        };

        let mut records = match transfers.get(&transfer_id) {
            None => SourceCardTransferRecords::default(),
            Some(SourceCardTransferState::Recorded(records)) => records.clone(),
            Some(SourceCardTransferState::Conflict) => continue,
        };
        let consistent = match record {
            SourceRecord::Derived(card) => keep_first(&mut records.derived_card, card.clone()),
            SourceRecord::Queued(transfer) => keep_first(&mut records.queued, transfer.clone()),
            SourceRecord::Started(started) => keep_first(&mut records.started, started),
            SourceRecord::Confirmed(confirmed) => keep_first(&mut records.confirmed, confirmed),
        };
        transfers.insert(
            transfer_id,
            if consistent {
                SourceCardTransferState::Recorded(records)
            } else {
                SourceCardTransferState::Conflict
            },
        );
    }

    transfers
}

// Reverts discard stream effects in the removed history.
pub(super) fn calculate_durable_stream_sessions(
    mut sessions: DurableStreamSessionIndex,
    history: &WorkerHistory,
    deleted_regions: &DeletedRegions,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> Result<DurableStreamSessionIndex, String> {
    // Missing means unchanged since the checkpoint. None shadows a consumed checkpoint request.
    let mut pending = HashMap::new();
    for (oplog_idx, entry) in entries {
        match entry {
            OplogEntry::PendingAgentInvocation { invocation_id, .. } => {
                pending.insert(*invocation_id, Some(*oplog_idx));
            }
            OplogEntry::AgentInvocationStarted { invocation_id, .. }
            | OplogEntry::CancelPendingInvocation { invocation_id, .. } => {
                pending.insert(*invocation_id, None);
            }
            _ => {}
        }
        if !deleted_regions.is_in_deleted_region(*oplog_idx) {
            // Queued methods attach before preparation. The pending entry can belong to the
            // previous checkpoint, or to this batch even when a later Start consumes it.
            if let Some(StreamSessionRecord::Attached(attached)) =
                cached_stream_session_record(entry)
                && sessions
                    .get(&attached.session_key)
                    .is_none_or(|s| s.validated_initial_pending_invocation.is_none())
            {
                let key = attached.session_key;
                let index = attached.pending_invocation_oplog_index;
                let mut status = sessions.get(&key).cloned().unwrap_or_default();
                if index < *oplog_idx && !deleted_regions.is_in_deleted_region(index) {
                    if pending.get(&key) == Some(&Some(index))
                        && let Some(entry) = entries.get(&index)
                        && let Some(request) = InvocationPayloadRef::from_entry(entry)
                    {
                        status.apply_pending_request(index, &request);
                    } else if !pending.contains_key(&key)
                        && history.pending_contexts.contains_key(&index)
                        && let Some(request) = history.requests.get(&index)
                        && request.invocation_id == key
                    {
                        status.apply_pending_request(index, request);
                    }
                }
                sessions.insert(key, status);
            }
            sessions.apply_oplog_entry(*oplog_idx, entry)?;
        }
    }
    Ok(sessions)
}

// Reconstruct the index from retained admissions only.
pub(super) fn calculate_export_fork_admissions(
    mut admissions: ExportForkAdmissions,
    deleted_regions: &DeletedRegions,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> Result<ExportForkAdmissions, String> {
    for (oplog_idx, entry) in entries {
        if deleted_regions.is_in_deleted_region(*oplog_idx) {
            continue;
        }
        if let OplogEntry::Create { parameters, .. } = entry {
            admissions = ExportForkAdmissions {
                owner_fingerprint: Some(AgentFingerprint(parameters.instance_id)),
                ..Default::default()
            };
            continue;
        }
        let OplogEntry::StreamSession { record, .. } = entry else {
            continue;
        };
        let decoded;
        let record = match record {
            OplogPayload::Inline(record) => record.as_ref(),
            OplogPayload::SerializedInline {
                cached: Some(record),
                ..
            }
            | OplogPayload::External {
                cached: Some(record),
                ..
            } => record.as_ref(),
            OplogPayload::SerializedInline {
                bytes,
                cached: None,
            } => {
                decoded = decode(bytes).map_err(|error| {
                    format!("failed to decode inline durable stream session record: {error}")
                })?;
                &decoded
            }
            OplogPayload::External { cached: None, .. } => {
                return Err("durable stream session record payload has not been loaded".into());
            }
        };
        if let StreamSessionRecord::ExportForkAdmitted(record) = record {
            if admissions.owner_fingerprint != Some(record.candidate.export.source_fingerprint) {
                continue;
            }
            if !admissions.reservations.contains_key(&record.target) {
                let count = admissions
                    .session_counts
                    .entry(record.candidate.export.session.clone())
                    .or_default();
                *count = count.saturating_add(1);
            }
            admissions.reservations.insert(
                record.target,
                golem_common::model::ExportForkReservation {
                    oplog_index: *oplog_idx,
                    request_hash: record.request_hash.clone(),
                    session: record.candidate.export.session.clone(),
                },
            );
            admissions.updated_millis = record.updated_millis;
            admissions.credit_millis = Some(record.credit_millis);
        }
    }
    Ok(admissions)
}

impl UpdateFields {
    /// The fields after the entry `entry` at `oplog_idx`, which is outside the deleted regions,
    /// with the update `step` that the update queue gave for it. The outcome of an update reads
    /// the update that the queue paired with it, never the details of the entry, so the baseline
    /// that a success promotes is the one that the paired update selected. An outcome whose step
    /// is not an outcome step is an error: the region fold did not run over this entry.
    pub(super) fn after(
        mut self,
        oplog_idx: OplogIndex,
        entry: &OplogEntry,
        step: &UpdateStep,
    ) -> Result<Self, String> {
        let missing_step = || {
            format!("the region fold gave no outcome step for the update outcome at {oplog_idx}")
        };
        match (entry, step) {
            (OplogEntry::Create { parameters, .. }, _) => {
                self.component_revision = parameters.component_revision;
                self.component_revision_for_replay = parameters.component_revision;
                self.component_revision_start_index = oplog_idx;
                self.component_size = parameters.component_size;
            }
            (
                OplogEntry::FailedUpdate {
                    timestamp,
                    target_revision,
                    details,
                    snapshot_assisted_details,
                    snapshot_fault,
                    failure_class,
                    divergence,
                    ..
                },
                step,
            ) => {
                let pending_update = match step {
                    UpdateStep::FailedQueued(applied) => applied.clone(),
                    UpdateStep::FailedAdmission(admission) => Some(PendingUpdateRef {
                        timestamp: admission.timestamp,
                        oplog_index: admission.index,
                        admission_index: admission.index,
                        target_revision: *target_revision,
                        kind: PendingUpdateKind::SnapshotBased {
                            filesystem_snapshot: None,
                        },
                    }),
                    _ => return Err(missing_step()),
                };
                self.failed_updates.push(FailedUpdateRecord {
                    timestamp: *timestamp,
                    target_revision: *target_revision,
                    details: details.clone(),
                    pending_update,
                    snapshot_assisted_details: snapshot_assisted_details.clone(),
                    snapshot_fault: *snapshot_fault,
                    failure_class: *failure_class,
                    divergence: divergence.clone(),
                });
            }
            (
                OplogEntry::SuccessfulUpdate {
                    timestamp,
                    target_revision,
                    new_component_size,
                    snapshot_assisted_details,
                    bootstrap,
                    ..
                },
                step,
            ) => {
                let applied_update = match step {
                    UpdateStep::Succeeded(applied) => applied.as_ref(),
                    _ => return Err(missing_step()),
                };
                self.successful_updates.push(SuccessfulUpdateRecord {
                    timestamp: *timestamp,
                    target_revision: *target_revision,
                    oplog_index: oplog_idx,
                    filesystem_snapshot: applied_update
                        .and_then(|update| update.kind.filesystem_snapshot().cloned()),
                    pending_update: applied_update.cloned(),
                    snapshot_assisted_details: snapshot_assisted_details.clone(),
                });
                self.component_revision = *target_revision;
                self.component_revision_start_index = oplog_idx;
                self.component_size = *new_component_size;

                self.last_automatic_snapshot = None;
                self.previous_usable_automatic_snapshot = None;

                match applied_update {
                    Some(PendingUpdateRef {
                        kind: PendingUpdateKind::SnapshotBased { .. },
                        oplog_index,
                        ..
                    }) => {
                        self.component_revision_for_replay = *target_revision;
                        self.authoritative_snapshot = Some(AuthoritativeSnapshot {
                            index: *oplog_index,
                            kind: AuthoritativeSnapshotKind::ManualUpdate,
                            bootstrap: bootstrap.clone(),
                        });
                    }
                    Some(PendingUpdateRef {
                        kind: PendingUpdateKind::SnapshotAssistedAutomatic(selection),
                        ..
                    }) => {
                        let AssistedSelection { snapshot, .. } = selection.as_ref();
                        self.component_revision_for_replay = snapshot.component_revision;
                        self.authoritative_snapshot = Some(AuthoritativeSnapshot {
                            index: snapshot.index,
                            kind: AuthoritativeSnapshotKind::SnapshotAssistedAutomatic {
                                filesystem_snapshot: snapshot.filesystem_snapshot.clone(),
                            },
                            bootstrap: bootstrap.clone(),
                        });
                    }
                    Some(PendingUpdateRef {
                        kind: PendingUpdateKind::Automatic,
                        ..
                    })
                    | None => {}
                }
            }
            (
                OplogEntry::Snapshot {
                    timestamp,
                    filesystem_snapshot,
                    bootstrap,
                    ..
                },
                _,
            ) => {
                // A usable candidate becomes the fallback, also when the new record reuses its
                // filesystem snapshot name: each record has its own application snapshot, which
                // can fail to load on its own.
                if let Some(usable) = self
                    .last_automatic_snapshot
                    .take()
                    .and_then(AutomaticSnapshot::into_usable)
                {
                    self.previous_usable_automatic_snapshot = Some(usable);
                }
                self.last_automatic_snapshot = Some(AutomaticSnapshot {
                    index: oplog_idx,
                    timestamp: *timestamp,
                    component_revision: self.component_revision,
                    files: SnapshotFiles::named(filesystem_snapshot.clone()),
                    bootstrap: bootstrap.clone(),
                });
            }
            (
                OplogEntry::SnapshotConfirmed {
                    filesystem_snapshot,
                    ..
                },
                _,
            ) => {
                self.last_automatic_snapshot =
                    self.last_automatic_snapshot
                        .take()
                        .map(|last| AutomaticSnapshot {
                            files: last.files.confirmed(filesystem_snapshot),
                            ..last
                        });
            }
            _ => {}
        }
        Ok(self)
    }
}

/// Gives `fields` after each entry of `entries` outside the deleted regions, with the update
/// steps of the region fold. An entry without a step has the step [`UpdateStep::Unchanged`].
pub(super) fn calculate_update_fields(
    fields: UpdateFields,
    deleted_regions: &DeletedRegions,
    steps: &BTreeMap<OplogIndex, UpdateStep>,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> Result<UpdateFields, String> {
    entries
        .iter()
        .filter(|(oplog_idx, _)| !deleted_regions.is_in_deleted_region(**oplog_idx))
        .try_fold(fields, |fields, (oplog_idx, entry)| {
            fields.after(
                *oplog_idx,
                entry,
                steps.get(oplog_idx).unwrap_or(&UpdateStep::Unchanged),
            )
        })
}

/// The waiters after `entries`. A registration is added unless the waiter is already there, or
/// `invocation_results`, the results after `entries`, still hold a result position of the
/// invocation before it; `RpcWaitersWoken` removes the invocation's waiters. Results that the
/// membership no longer holds are not checked, so a registration after an old result can stay
/// until the start of the agent wakes the waiters of the invocations that have a result.
///
/// Deleted regions do not apply: a registration is not agent state but another agent's wait, and a
/// revert that drops the result lets a new result come, whose waiters must still be woken.
pub(super) fn calculate_rpc_waiters(
    mut rpc_waiters: HashMap<InvocationId, Vec<RpcWaiter>>,
    invocation_results: &InvocationResultMembership,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> HashMap<InvocationId, Vec<RpcWaiter>> {
    for (index, entry) in entries {
        match entry {
            OplogEntry::RpcWaiterRegistered {
                invocation_id,
                waiter_agent_id,
                waiter_environment_id,
                waiter_fingerprint,
                ..
            } => {
                if invocation_results
                    .get(invocation_id)
                    .is_some_and(|terminal| terminal < index)
                {
                    continue;
                }
                let waiter = RpcWaiter {
                    owned_agent_id: OwnedAgentId::new(*waiter_environment_id, waiter_agent_id),
                    fingerprint: *waiter_fingerprint,
                };
                let waiters = rpc_waiters.entry(*invocation_id).or_default();
                if !waiters.contains(&waiter) {
                    waiters.push(waiter);
                }
            }
            OplogEntry::RpcWaitersWoken { invocation_id, .. } => {
                rpc_waiters.remove(invocation_id);
            }
            _ => {}
        }
    }
    rpc_waiters
}

pub(super) fn calculate_invocation_results(
    invocation_results: InvocationResultMembership,
    requests: InvocationRequests,
    deleted_regions: &DeletedRegions,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
    invocations_since_snapshot: &mut u64,
) -> (InvocationResultMembership, InvocationRequests, RunningAfter) {
    let mut invocation_results = invocation_results;
    let revert_count = entries
        .values()
        .filter(|entry| matches!(entry, OplogEntry::Revert { .. }))
        .count() as u64;
    invocation_results.set_revert_generation(
        invocation_results
            .revert_generation()
            .wrapping_add(revert_count),
    );
    let mut requests = requests;

    let last_snapshot = entries.iter().rev().find_map(|(index, entry)| {
        (matches!(entry, OplogEntry::Snapshot { .. })
            && !deleted_regions.is_in_deleted_region(*index))
        .then_some(*index)
    });
    if last_snapshot.is_some() {
        *invocations_since_snapshot = 0;
    }

    let running_after =
        fold_invocation_result_entries(&mut requests, deleted_regions, entries, |key, position| {
            // A withdrawal never replaces a result the membership holds. A key that only the
            // Bloom filter may contain still records its withdrawal: the recent results must
            // hold every result after the oldest one they keep, so the persisted index can
            // answer a miss from them.
            if position.end == InvocationEnd::Withdrawn && invocation_results.contains_key(key) {
                return;
            }
            // Count only completions accepted by the result fold. In particular, a rejection
            // after a user cancellation is not another completed invocation.
            if last_snapshot.is_none_or(|snapshot| position.terminal > snapshot)
                && matches!(
                    position.end,
                    InvocationEnd::Completed | InvocationEnd::Failed
                )
                && matches!(
                    entries.get(&position.terminal),
                    Some(
                        OplogEntry::AgentInvocationFinished { .. }
                            | OplogEntry::AgentInvocationFailed {
                                entity_parent_start_index: None,
                                ..
                            }
                            | OplogEntry::Error {
                                kind: OplogErrorKind::Invocation,
                                invocation_id: Some(_),
                                entity_parent_start_index: None,
                                error: AgentError::InvalidRequest(_)
                                    | AgentError::PermissionDenied(_),
                                ..
                            }
                    )
                )
            {
                *invocations_since_snapshot = invocations_since_snapshot.saturating_add(1);
            }
            // A rejection `Error` names its cancelled request only when the cancellation was
            // folded with it; otherwise the earlier fold has recorded the request.
            let position = match invocation_results.position(key) {
                Some(known) if position.request.is_none() => InvocationResultPosition {
                    request: known.request,
                    operation: known.operation.clone(),
                    accepted_at: known.accepted_at,
                    creation_record: known.creation_record.clone(),
                    ..position
                },
                _ => position,
            };
            invocation_results.insert(*key, position)
        });

    (invocation_results, requests, running_after)
}

/// Whether the agent holds a running invocation after each entry of a fold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningAfter {
    initially: bool,
    changes: Vec<(OplogIndex, bool)>,
}

impl RunningAfter {
    fn new(initially: bool) -> Self {
        Self {
            initially,
            changes: Vec::new(),
        }
    }

    fn record(&mut self, index: OplogIndex, running: bool) {
        if self
            .changes
            .last()
            .map_or(self.initially, |(_, last)| *last)
            != running
        {
            self.changes.push((index, running));
        }
    }

    /// Whether the agent holds a running invocation after the entry at `index`.
    pub fn at(&self, index: OplogIndex) -> bool {
        match self.changes.partition_point(|(change, _)| *change <= index) {
            0 => self.initially,
            after => self.changes[after - 1].1,
        }
    }
}

/// The request entries of the invocations whose results a fold has not seen yet: the
/// `AgentInvocationStarted` entry of the running invocation and the `PendingAgentInvocation`
/// entries of the pending ones. A result takes the position of its request from here.
#[derive(Clone, Debug, Default, PartialEq, Eq, desert_rust::BinaryCodec)]
pub struct InvocationRequests {
    pub stderr: golem_common::model::agent::StderrHistory,
    /// The invocations that started and have not settled. Kept across folds, and in the status as
    /// `AgentStatusRecord::running`, so a give-up in a later fold is attributed to a settling one.
    pub running: RunningInvocations,
    pub pending: HashMap<InvocationId, InvocationRequestRef>,
    /// The last invocation cancelled before it started, with its `PendingAgentInvocation` entry.
    /// A rejection `Error` can follow the cancellation and name the same invocation.
    pub cancelled: Option<(InvocationId, InvocationRequestRef)>,
    /// The last invocation cancelled again while it was neither pending nor running: its
    /// rejection pair was written after a user cancellation had withdrawn it, and that
    /// cancellation stays its result. Kept across folds, and in the status as
    /// `AgentStatusRecord::withdrawn_again`, so a split pair is attributed the same.
    pub withdrawn_again: Option<InvocationId>,
    /// The pending or running invocations with a recorded cancel request, with the entry of
    /// their first request. Kept across folds, and in the status as
    /// `AgentStatusRecord::cancel_requests`.
    pub cancel_requests: HashMap<InvocationCancelScope, OplogIndex>,
    /// The open entity Starts at this fold position, seeded from the status baseline.
    open_entities: HashSet<OplogIndex>,
    skipped_regions: DeletedRegions,
}

impl InvocationRequests {
    /// The requests at `status`, whose pending invocations still hold their request entries.
    pub fn of_status(status: &AgentStatusRecord, skipped_regions: DeletedRegions) -> Self {
        Self {
            stderr: status.history.stderr.clone(),
            running: status.running.clone(),
            pending: status
                .pending_invocations
                .iter()
                .filter_map(|pending| {
                    pending.idempotency_key.map(|key| {
                        (
                            key,
                            InvocationRequestRef {
                                index: pending.oplog_index,
                                accepted_at: pending.timestamp,
                                operation: pending.operation.clone(),
                                creation_record: pending.creation_record.clone(),
                            },
                        )
                    })
                })
                .collect(),
            cancelled: None,
            withdrawn_again: status.withdrawn_again,
            cancel_requests: status.cancel_requests.clone(),
            open_entities: status.entity_replay_progress.open.keys().copied().collect(),
            skipped_regions,
        }
    }

    fn request_of(&self, key: &InvocationId) -> Option<&InvocationRequestRef> {
        match self.running.get(key) {
            Some(running) if running.is_executing() => Some(running.request()),
            _ => self
                .cancelled
                .as_ref()
                .filter(|(cancelled, _)| cancelled == key)
                .map(|(_, request)| request),
        }
    }
}

/// Gives every invocation result in `entries` to `observe_result`, with the position of its
/// request, and keeps `requests` as the running and pending invocations. Returns whether an
/// invocation runs after each entry.
///
/// `AgentInvocationFinished` entries name their invocation, so they are attributed by that name
/// and not by their position. An invocation `Error` is attributed to the invocation it names only
/// while that invocation executes, or when it is the agent's `InvalidRequest`, `PermissionDenied`
/// or `ReentrantCall` rejection of a cancelled pending invocation. A retry error of a background
/// task that outlives its invocation, or of an entity body, therefore never replaces a finished
/// result. `Exited` names no invocation and is attributed to every executing one.
///
/// A result recorded at the export's return (`awaits_settlement`) stays settling until its
/// `AgentInvocationSettled`, also while other invocations start and end. When the agent gives up
/// while a successful result settles, the result becomes
/// [`InvocationEnd::BackgroundFailed`]. The give-up is an
/// `Exited`, or an invocation `Error` that names no invocation, belongs to no entity body and has
/// an exhausted retry state: every give-up during the drain writes one, and every retry that may
/// still recover writes a state that is not exhausted. The background failure stays when a revived
/// agent later settles the invocation: every result changes at the entry being folded, which the
/// recent results and the persisted index rely on.
///
/// A withdrawal, a result whose end is [`InvocationEnd::Withdrawn`], is the result of its
/// invocation only when the invocation has no result yet: the invocation loop also withdraws a
/// queued duplicate of an invocation that already has one. The fold does not know the results of
/// earlier folds, so `observe_result` decides this.
pub(crate) fn fold_invocation_result_entries(
    requests: &mut InvocationRequests,
    deleted_regions: &DeletedRegions,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
    mut observe_result: impl FnMut(&InvocationId, InvocationResultPosition),
) -> RunningAfter {
    let mut running_after = RunningAfter::new(!requests.running.is_empty());
    for (oplog_idx, entry) in entries {
        // Pending requests follow `calculate_pending_invocations`, which keeps them in deleted
        // regions too.
        let pending_request = match entry {
            OplogEntry::PendingAgentInvocation {
                invocation_id,
                timestamp,
                creation_record,
                ..
            } => {
                requests.pending.insert(
                    *invocation_id,
                    InvocationRequestRef {
                        index: *oplog_idx,
                        accepted_at: *timestamp,
                        operation: request_operation(entry),
                        creation_record: creation_record.as_deref().cloned(),
                    },
                );
                None
            }
            OplogEntry::AgentInvocationStarted { invocation_id, .. }
            | OplogEntry::CancelPendingInvocation { invocation_id, .. } => {
                requests.pending.remove(invocation_id)
            }
            _ => None,
        };

        // Skipping entries in deleted regions (by revert)
        if deleted_regions.is_in_deleted_region(*oplog_idx) {
            continue;
        }

        if !requests.skipped_regions.is_in_deleted_region(*oplog_idx) {
            match entry {
                OplogEntry::Start {
                    function_name: golem_common::model::oplog::host_functions::HostFunctionName::GolemEntityInvoke
                        | golem_common::model::oplog::host_functions::HostFunctionName::GolemToolInvocationRejected,
                    ..
                } => {
                    requests.open_entities.insert(*oplog_idx);
                }
                OplogEntry::End { start_index, .. }
                | OplogEntry::Cancelled { start_index, .. } => {
                    requests.open_entities.remove(start_index);
                }
                OplogEntry::InvocationCancelRequested {
                    invocation_id,
                    entity_parent_start_index: Some(start),
                    ..
                } if requests.open_entities.contains(start) => {
                    requests.cancel_requests.entry(InvocationCancelScope {
                        invocation_id: *invocation_id,
                        entity_parent_start_index: Some(*start),
                    }).or_insert(*oplog_idx);
                }
                _ => {}
            }
        }

        record_stderr(&mut requests.stderr, *oplog_idx, entry);
        let changed_at = entry.timestamp();
        let position = |end, request: Option<&InvocationRequestRef>| InvocationResultPosition {
            stderr: if matches!(
                entry,
                OplogEntry::AgentInvocationFailed { .. } | OplogEntry::Error { .. }
            ) {
                requests.stderr.logs.clone()
            } else {
                VecDeque::new()
            },
            terminal: *oplog_idx,
            request: request.map(|request| request.index),
            end,
            operation: request.and_then(|request| request.operation.clone()),
            accepted_at: request.map(|request| request.accepted_at),
            creation_record: request.and_then(|request| request.creation_record.clone()),
            changed_at,
        };
        match entry {
            OplogEntry::AgentInvocationStarted { invocation_id, .. } => {
                let request = match pending_request {
                    Some(pending) => InvocationRequestRef {
                        index: *oplog_idx,
                        ..pending
                    },
                    None => InvocationRequestRef {
                        index: *oplog_idx,
                        accepted_at: changed_at,
                        operation: request_operation(entry),
                        creation_record: None,
                    },
                };
                requests.running.start(*invocation_id, request, changed_at);
            }
            OplogEntry::AgentInvocationReturned { invocation_id, .. } => {
                requests.running.record_returned(invocation_id, *oplog_idx);
            }
            OplogEntry::AgentInvocationFinished {
                invocation_id,
                awaits_settlement,
                ..
            }
            | OplogEntry::AgentInvocationFailed {
                invocation_id,
                entity_parent_start_index: None,
                awaits_settlement,
                ..
            } => {
                let end = match entry {
                    OplogEntry::AgentInvocationFinished { .. } => InvocationEnd::Completed,
                    OplogEntry::AgentInvocationFailed {
                        error: AgentError::Cancelled,
                        ..
                    } => InvocationEnd::Cancelled,
                    _ => InvocationEnd::Failed,
                };
                let result = position(end, requests.request_of(invocation_id));
                requests
                    .running
                    .end(invocation_id, awaits_settlement.then(|| result.clone()));
                observe_result(invocation_id, result);
            }
            OplogEntry::AgentInvocationSettled { invocation_id, .. } => {
                requests.running.settle(invocation_id);
            }
            // Only the first request of a pending or running invocation counts; a request after
            // the invocation settled, after a result that awaits no settlement, or after the
            // agent gave up its background work, changes nothing.
            OplogEntry::InvocationCancelRequested {
                invocation_id,
                entity_parent_start_index: None,
                ..
            } => {
                if requests
                    .running
                    .get(invocation_id)
                    .is_some_and(|running| running.accepts_cancel_request())
                    || requests.pending.contains_key(invocation_id)
                {
                    requests
                        .cancel_requests
                        .entry((*invocation_id).into())
                        .or_insert(*oplog_idx);
                }
            }
            OplogEntry::CancelPendingInvocation { invocation_id, .. } => {
                if !requests.running.is_executing(invocation_id) {
                    observe_result(
                        invocation_id,
                        position(InvocationEnd::Withdrawn, pending_request.as_ref()),
                    );
                    requests.withdrawn_again = pending_request.is_none().then_some(*invocation_id);
                    requests.cancelled = pending_request.map(|request| (*invocation_id, request));
                }
            }
            // A rejection names the invocation it rejects, and fails only that one.
            OplogEntry::Error {
                kind: OplogErrorKind::Invocation,
                invocation_id: Some(invocation_id),
                entity_parent_start_index: None,
                error:
                    AgentError::InvalidRequest(_)
                    | AgentError::PermissionDenied(_)
                    | AgentError::ReentrantCall(_),
                ..
            } => {
                if requests.running.is_executing(invocation_id)
                    || requests.withdrawn_again.as_ref() != Some(invocation_id)
                {
                    observe_result(
                        invocation_id,
                        position(InvocationEnd::Failed, requests.request_of(invocation_id)),
                    );
                    requests.running.end(invocation_id, None);
                }
            }
            // A constructor that ended because of a cancel request fails the agent, and its
            // invocation reads cancelled.
            OplogEntry::Error {
                kind: OplogErrorKind::Invocation,
                invocation_id: Some(invocation_id),
                entity_parent_start_index: None,
                retry_at: None,
                error: AgentError::Cancelled,
                ..
            } if requests.running.is_executing(invocation_id)
                && requests.request_of(invocation_id).is_some_and(|request| {
                    request.operation == Some(golem_common::model::InvocationOperation::Constructor)
                }) =>
            {
                observe_result(
                    invocation_id,
                    position(InvocationEnd::Cancelled, requests.request_of(invocation_id)),
                );
                requests.running.end(invocation_id, None);
            }
            // A failure inside the named invocation, which the invocation retries alone: the
            // trap of an entity body it runs, or an in-function retry of one of its host calls.
            OplogEntry::Error {
                kind: OplogErrorKind::Invocation,
                invocation_id: Some(invocation_id),
                entity_parent_start_index,
                retry_at,
                ..
            } if entity_parent_start_index.is_some() || retry_at.is_some() => {
                if requests.running.is_executing(invocation_id) {
                    observe_result(
                        invocation_id,
                        position(InvocationEnd::Retrying, requests.request_of(invocation_id)),
                    );
                    requests
                        .running
                        .record_change(invocation_id, *oplog_idx, changed_at);
                }
            }
            // A trap of the agent stops every running invocation, whichever one it names: each
            // invocation without a result retries with the agent, and a give-up fails the
            // background work of each invocation that recorded its result.
            OplogEntry::Error {
                kind: OplogErrorKind::Invocation,
                entity_parent_start_index: None,
                retry_at: None,
                retry_policy_state,
                ..
            } => {
                for running in requests.running.executing() {
                    observe_result(
                        running.key(),
                        position(InvocationEnd::Retrying, Some(running.request())),
                    );
                }
                requests
                    .running
                    .record_change_of_all(*oplog_idx, changed_at);
                if retry_policy_state
                    .as_ref()
                    .is_some_and(|state| state.is_exhausted())
                {
                    for (key, mut result) in requests.running.fail_settling(*oplog_idx, changed_at)
                    {
                        result.stderr = requests.stderr.logs.clone();
                        observe_result(&key, result);
                    }
                }
            }
            OplogEntry::Exited { .. } => {
                for running in requests.running.executing() {
                    observe_result(
                        running.key(),
                        position(InvocationEnd::Failed, Some(running.request())),
                    );
                }
                for (key, result) in requests.running.fail_settling(*oplog_idx, changed_at) {
                    observe_result(&key, result);
                }
            }
            OplogEntry::Interrupted { .. }
            | OplogEntry::Suspend { .. }
            | OplogEntry::Resumed { .. } => {
                requests
                    .running
                    .record_change_of_all(*oplog_idx, changed_at);
            }
            _ => {}
        }
        if !requests.cancel_requests.is_empty() {
            let InvocationRequests {
                running,
                pending,
                cancel_requests,
                open_entities,
                ..
            } = requests;
            cancel_requests.retain(|key, _| match key.entity_parent_start_index {
                Some(start) => open_entities.contains(&start),
                None => {
                    running
                        .get(&key.invocation_id)
                        .is_some_and(|running| running.accepts_cancel_request())
                        || pending.contains_key(&key.invocation_id)
                }
            });
        }
        running_after.record(*oplog_idx, !requests.running.is_empty());
    }
    running_after
}

/// The creation records of the agent's tool invocations. A skipped `Start` keeps its record, as
/// the result of a skipped invocation stays.
pub(super) fn calculate_tool_creation_records(
    initial: OrdMap<OplogIndex, EntityCreationRecord>,
    deleted_regions: &DeletedRegions,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> OrdMap<OplogIndex, EntityCreationRecord> {
    entries
        .iter()
        .filter(|(index, _)| !deleted_regions.is_in_deleted_region(**index))
        .fold(initial, |mut records, (index, entry)| {
            if let OplogEntry::Start {
                creation_record: Some(record),
                ..
            } = entry
            {
                records.insert(*index, record.as_ref().clone());
            }
            records
        })
}

pub(super) fn calculate_total_linear_memory_size(
    total: u64,
    skipped_regions: &DeletedRegions,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> u64 {
    let mut result = total;
    for (idx, entry) in entries {
        // Skipping entries in skipped regions as they are not applied during replay
        if skipped_regions.is_in_deleted_region(*idx) {
            continue;
        }

        match entry {
            OplogEntry::Create { parameters, .. } => {
                result = parameters.initial_total_linear_memory_size;
            }
            OplogEntry::GrowMemory { delta, .. } => {
                result = result.saturating_add(*delta);
            }
            OplogEntry::MemorySizeReconciled { bytes, .. } => {
                result = *bytes;
            }
            OplogEntry::SuccessfulUpdate {
                new_total_linear_memory_size: Some(new_total),
                ..
            } => {
                result = *new_total;
            }
            _ => {}
        }
    }
    result
}

pub(super) fn collect_resources(
    initial: HashMap<AgentResourceId, AgentResourceDescription>,
    skipped_regions: &DeletedRegions,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> HashMap<AgentResourceId, AgentResourceDescription> {
    let mut result = initial;
    for (idx, entry) in entries {
        // Skipping entries in deleted regions as they are not applied during replay
        if skipped_regions.is_in_deleted_region(*idx) {
            continue;
        }

        match entry {
            OplogEntry::CreateResource {
                id,
                timestamp,
                resource_type_id,
                ..
            } => {
                result.insert(
                    *id,
                    AgentResourceDescription {
                        created_at: *timestamp,
                        resource_owner: resource_type_id.owner.clone(),
                        resource_name: resource_type_id.name.clone(),
                    },
                );
            }
            OplogEntry::DropResource { id, .. } => {
                result.remove(id);
            }

            _ => {}
        }
    }
    result
}

/// True when the status keeps the [`OplogProcessorCheckpointState`] of `grant_id`: the plugin is
/// active, or it has entries in flight (sent and not confirmed).
fn keeps_processor_checkpoint(
    active: &HashSet<PluginInstallationId>,
    grant_id: &PluginInstallationId,
    state: &OplogProcessorCheckpointState,
) -> bool {
    active.contains(grant_id) || state.sending_up_to > state.confirmed_up_to
}

/// The [`OplogProcessorCheckpointState`] of a plugin that starts at the activation at `idx`.
fn fresh_processor_checkpoint(idx: OplogIndex) -> OplogProcessorCheckpointState {
    OplogProcessorCheckpointState {
        target_agent_id: None,
        confirmed_up_to: idx,
        sending_up_to: idx,
        last_batch_start: idx,
        delivery: None,
    }
}

/// The active plugins and the oplog processor checkpoints of a status.
pub(super) type PluginStatus = (
    HashSet<PluginInstallationId>,
    HashMap<PluginInstallationId, OplogProcessorCheckpointState>,
);

/// Applies `entry` to the active plugins and the oplog processor checkpoints of a status.
/// `Create` sets the initial plugins. `ActivatePlugin` adds a plugin, and `DeactivatePlugin`
/// removes it. `SuccessfulUpdate` sets the plugins of the new revision. An activation keeps the
/// checkpoint state of a plugin that has one. After the entry, the status keeps a checkpoint
/// state only for a plugin that is active or has entries in flight
/// ([`keeps_processor_checkpoint`]).
fn apply_plugin_entry(
    (mut active, mut checkpoints): PluginStatus,
    idx: OplogIndex,
    entry: &OplogEntry,
) -> PluginStatus {
    match entry {
        OplogEntry::Create { parameters, .. } => {
            active = parameters.initial_active_plugins.clone();
            checkpoints
                .retain(|grant_id, state| keeps_processor_checkpoint(&active, grant_id, state));
        }
        OplogEntry::ActivatePlugin {
            installation_id, ..
        } => {
            active.insert(*installation_id);
            checkpoints
                .entry(*installation_id)
                .or_insert_with(|| fresh_processor_checkpoint(idx));
        }
        OplogEntry::DeactivatePlugin {
            installation_id, ..
        } => {
            active.remove(installation_id);
            if checkpoints
                .get(installation_id)
                .is_some_and(|state| !keeps_processor_checkpoint(&active, installation_id, state))
            {
                checkpoints.remove(installation_id);
            }
        }
        OplogEntry::SuccessfulUpdate {
            new_active_plugins, ..
        } => {
            active = new_active_plugins.clone();
            checkpoints
                .retain(|grant_id, state| keeps_processor_checkpoint(&active, grant_id, state));
            new_active_plugins.iter().for_each(|grant_id| {
                checkpoints
                    .entry(*grant_id)
                    .or_insert_with(|| fresh_processor_checkpoint(idx));
            });
        }
        OplogEntry::OplogProcessorCheckpoint {
            installation_id,
            target_agent_id,
            confirmed_up_to,
            sending_up_to,
            last_batch_start,
            delivery,
            ..
        } => {
            let state = OplogProcessorCheckpointState {
                target_agent_id: Some(*target_agent_id),
                confirmed_up_to: *confirmed_up_to,
                sending_up_to: *sending_up_to,
                last_batch_start: *last_batch_start,
                delivery: delivery.clone(),
            };
            if keeps_processor_checkpoint(&active, installation_id, &state) {
                checkpoints.insert(*installation_id, state);
            } else {
                checkpoints.remove(installation_id);
            }
        }
        _ => {}
    }
    (active, checkpoints)
}

/// The active plugins and the oplog processor checkpoints after `entries`, folded from
/// `active_plugins` and `checkpoints` of the status before `entries`. `deleted_regions` are the
/// deleted regions of the whole range that the fold covers.
///
/// After every entry, the result holds a checkpoint state only for a plugin that is active or has
/// entries in flight. Before the first entry, the fold removes every state of the start status
/// that this rule does not keep. Thus a fold from a status that this fold gave (an accepted
/// status baseline) gives the result of a fold of the whole oplog. A fold in chunks gives the
/// same result.
///
/// A second activation of an active plugin does not reset its progress. After a deactivation, a
/// confirmation of the last entries in flight and a new activation, the state starts at the new
/// activation.
pub(super) fn calculate_plugin_status(
    active_plugins: HashSet<PluginInstallationId>,
    mut checkpoints: HashMap<PluginInstallationId, OplogProcessorCheckpointState>,
    deleted_regions: &DeletedRegions,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> PluginStatus {
    checkpoints
        .retain(|grant_id, state| keeps_processor_checkpoint(&active_plugins, grant_id, state));
    // Replay does not apply the entries of a deleted region.
    entries
        .iter()
        .filter(|(idx, _)| !deleted_regions.is_in_deleted_region(**idx))
        .fold(
            (active_plugins, checkpoints),
            |plugin_status, (idx, entry)| apply_plugin_entry(plugin_status, *idx, entry),
        )
}

/// The owner's webhooks, promises, queued webhook deliveries and next webhook or promise number
/// after `entries`.
///
/// A revert undoes the creation, the closing, the gate and the promise send that the reverted
/// region holds, but the number of a reverted webhook or promise stays used: a number that the
/// owner handed out must never name a second webhook or promise. A webhook delivery follows its
/// pending invocation across a revert: a delivery accepted in the reverted region stays queued, a
/// delivery whose start the revert drops never runs and leaves its webhook, and a delivery whose
/// finish the revert drops runs again and still counts.
///
/// A delivery's request counts against its webhook until the delivery finishes, which buffers
/// the request, or until a `CancelPendingInvocation` removes it. A failed delivery runs again,
/// so its request still counts. Only the first send to a promise is kept.
///
/// A promise finishes at its first send, and a webhook when it is closed or used and no delivery
/// of it is queued. The finished record leaves `webhooks` or `promises` for `finished`, by the
/// entry that finished it.
pub(super) struct WebhookAndPromiseFields {
    pub webhooks: BTreeMap<u64, WebhookRecord>,
    pub promises: BTreeMap<u64, PromiseRecord>,
    pub webhook_deliveries: BTreeMap<InvocationId, QueuedWebhookDelivery>,
    pub finished: FinishedTargets,
    pub latest_promise_send: Option<OplogIndex>,
    pub next_number: Option<u64>,
    /// Whether a finished record can leave `finished`. An ephemeral agent keeps every one,
    /// because no index holds the records that leave it.
    pub evicts: bool,
    /// Whether the fold read an entry that can change `webhooks`, `promises` or
    /// `webhook_deliveries`. It is never reset.
    pub open_changed: bool,
}

impl WebhookAndPromiseFields {
    pub(super) fn fold(
        mut self,
        entries: &BTreeMap<OplogIndex, OplogEntry>,
        deleted_regions: &DeletedRegions,
    ) -> Self {
        for (index, entry) in entries {
            if deleted_regions.is_in_deleted_region(*index) {
                match entry {
                    OplogEntry::WebhookCreated { number, .. }
                    | OplogEntry::PromiseCreated { number, .. } => {
                        self.allocate(*number);
                        continue;
                    }
                    OplogEntry::WebhookClosed { .. }
                    | OplogEntry::WebhookGate { .. }
                    | OplogEntry::PromiseCompleted { .. } => continue,
                    // The delivery runs again from its retained start, so it still counts.
                    OplogEntry::AgentInvocationFinished { .. } => continue,
                    // The start took the delivery out of the pending invocations, and the
                    // revert drops the start, so the delivery never runs.
                    OplogEntry::AgentInvocationStarted { invocation_id, .. } => {
                        self.dequeue(invocation_id, None, *index);
                        continue;
                    }
                    _ => {}
                }
            }
            match entry {
                OplogEntry::WebhookCreated {
                    number,
                    kind,
                    options,
                    ..
                } => {
                    self.allocate(*number);
                    self.open_changed = true;
                    self.webhooks.entry(*number).or_insert(WebhookRecord {
                        kind: *kind,
                        options: options.as_ref().clone(),
                        state: WebhookState::Open,
                        pending_count: 0,
                        pending_bytes: 0,
                        gate_open: true,
                        removed_by_age: 0,
                        removed_after_failure: 0,
                    });
                }
                OplogEntry::PromiseCreated {
                    number,
                    schema,
                    creating_invocation_id,
                    ..
                } => {
                    self.allocate(*number);
                    self.open_changed = true;
                    self.promises.entry(*number).or_insert(PromiseRecord {
                        schema_entry: *index,
                        schema: schema.reference(),
                        state: PromiseState::Open,
                        creating_invocation_id: *creating_invocation_id,
                    });
                }
                OplogEntry::WebhookClosed { number, .. } => {
                    if let Some(webhook) = self.webhooks.get_mut(number) {
                        self.open_changed = true;
                        webhook.state = WebhookState::Closed;
                        self.finish_drained_webhook(*number, *index);
                    } else {
                        self.finished.close_webhook(*number);
                    }
                }
                OplogEntry::WebhookGate { number, open, .. } => {
                    if let Some(webhook) = self.webhooks.get_mut(number) {
                        self.open_changed = true;
                        webhook.gate_open = *open;
                    }
                }
                OplogEntry::PromiseCompleted { number, .. } => {
                    if let Some(mut promise) = self.promises.remove(number) {
                        self.open_changed = true;
                        promise.state = PromiseState::Sent(*index);
                        self.latest_promise_send = Some(*index);
                        self.finished.insert(
                            *number,
                            *index,
                            FinishedTarget::Promise(promise),
                            self.evicts,
                        );
                    }
                }
                OplogEntry::PendingAgentInvocation {
                    invocation_id,
                    operation,
                    ..
                } => {
                    if let InvocationRequestOperation::WebhookDelivery {
                        webhook_number,
                        request_bytes,
                    } = operation.as_ref()
                        && !self.webhook_deliveries.contains_key(invocation_id)
                    {
                        self.open_changed = true;
                        self.webhook_deliveries.insert(
                            *invocation_id,
                            QueuedWebhookDelivery {
                                webhook_number: *webhook_number,
                                request_bytes: *request_bytes,
                            },
                        );
                        if let Some(webhook) = self.webhooks.get_mut(webhook_number) {
                            webhook.pending_count += 1;
                            webhook.pending_bytes += request_bytes;
                            if webhook.kind == WebhookKind::OneShot
                                && webhook.state == WebhookState::Open
                            {
                                webhook.state = WebhookState::Used;
                            }
                        }
                    }
                }
                OplogEntry::AgentInvocationFinished { invocation_id, .. } => {
                    self.dequeue(invocation_id, None, *index);
                }
                OplogEntry::CancelPendingInvocation {
                    invocation_id,
                    removal_reason,
                    ..
                } => {
                    self.dequeue(invocation_id, *removal_reason, *index);
                }
                _ => {}
            }
        }
        self
    }

    /// Moves the next number past `number`.
    fn allocate(&mut self, number: u64) {
        if self.next_number.is_some_and(|next| next <= number) {
            self.next_number = number.checked_add(1);
        }
    }

    /// Takes the delivery `invocation_id` out of the queue of its webhook at the entry `index`.
    fn dequeue(
        &mut self,
        invocation_id: &InvocationId,
        removal_reason: Option<PendingInvocationRemovalReason>,
        index: OplogIndex,
    ) {
        let Some(delivery) = self.webhook_deliveries.remove(invocation_id) else {
            return;
        };
        self.open_changed = true;
        if let Some(webhook) = self.webhooks.get_mut(&delivery.webhook_number) {
            webhook.pending_count -= 1;
            webhook.pending_bytes -= delivery.request_bytes;
            match removal_reason {
                Some(PendingInvocationRemovalReason::Age) => webhook.removed_by_age += 1,
                Some(PendingInvocationRemovalReason::Failed) => webhook.removed_after_failure += 1,
                None => {}
            }
            self.finish_drained_webhook(delivery.webhook_number, index);
        }
    }

    /// Moves the webhook `number` to the finished records at the entry `index` when it is closed
    /// or used and no delivery of it is queued.
    fn finish_drained_webhook(&mut self, number: u64, index: OplogIndex) {
        if let Some(webhook) = self.webhooks.remove(&number) {
            if webhook.state != WebhookState::Open && webhook.pending_count == 0 {
                self.finished
                    .insert(number, index, FinishedTarget::Webhook(webhook), self.evicts);
            } else {
                self.webhooks.insert(number, webhook);
            }
        }
    }
}

/// The open webhooks and promises, and the queued webhook deliveries, that the catch-up of the
/// webhook and promise index carries from one oplog chunk to the next.
#[derive(Clone, Debug, Default, PartialEq, desert_rust::BinaryCodec)]
pub struct OpenWebhooksAndPromises {
    pub webhooks: BTreeMap<u64, WebhookRecord>,
    pub promises: BTreeMap<u64, PromiseRecord>,
    pub webhook_deliveries: BTreeMap<InvocationId, QueuedWebhookDelivery>,
}

/// What the fold of one oplog chunk gives the webhook and promise index.
pub(crate) struct FoldedChunk {
    /// The webhooks and promises that the chunk finished, by the fold of the status.
    pub finished: Vec<FinishedTargetRecord>,
    /// The numbers of the webhooks that the chunk closed after an earlier chunk finished them as
    /// used.
    pub closed_after_finish: Vec<u64>,
    /// Whether the chunk can have changed the open webhooks and promises or the queued
    /// deliveries. When it is false, they are the same as before the chunk.
    pub open_changed: bool,
}

/// Moves `open` past `entries` with the fold of the status.
pub(crate) fn fold_finished_webhooks_and_promises(
    open: &mut OpenWebhooksAndPromises,
    deleted_regions: &DeletedRegions,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> FoldedChunk {
    let folded = WebhookAndPromiseFields {
        webhooks: std::mem::take(&mut open.webhooks),
        promises: std::mem::take(&mut open.promises),
        webhook_deliveries: std::mem::take(&mut open.webhook_deliveries),
        finished: FinishedTargets::default(),
        latest_promise_send: None,
        next_number: None,
        evicts: false,
        open_changed: false,
    }
    .fold(entries, deleted_regions);
    let closed_after_finish = entries
        .iter()
        .filter(|(index, _)| !deleted_regions.is_in_deleted_region(**index))
        .filter_map(|(_, entry)| match entry {
            OplogEntry::WebhookClosed { number, .. }
                if !folded.webhooks.contains_key(number)
                    && folded.finished.get(*number).is_none() =>
            {
                Some(*number)
            }
            _ => None,
        })
        .collect();
    *open = OpenWebhooksAndPromises {
        webhooks: folded.webhooks,
        promises: folded.promises,
        webhook_deliveries: folded.webhook_deliveries,
    };
    FoldedChunk {
        finished: folded.finished.iter().cloned().collect(),
        closed_after_finish,
        open_changed: folded.open_changed,
    }
}

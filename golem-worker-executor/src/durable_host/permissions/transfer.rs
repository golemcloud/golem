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

use super::UNSUPPORTED_INSTALL_TARGET_ERROR;
use super::{
    AgentCardHolder, AgentId, AgentPermissionMonomorphizationContext, CardHolder, CardId,
    CardManagedBy, CardManagedByRuntimeDerived, CardTransferData, DurableWorkerCtx,
    GolemPermissionsInstallTransfer, HasWorker, HostRequest, HostRequestPermissionCardTransfer,
    InstallAgentTarget, OplogEntry, OplogIndex, OplogOps, OwnedAgentId, PendingCardEventRef,
    PendingSourceCardTransferRetry, PendingSourceTransferProgress, PermissionCardDeriveError,
    QueuedCardEvent, QueuedCardEventTransfer, RecipientOwnerContext, RecipientPattern,
    RuntimeCardCreation, SourceTransferProgress, StoredCard, Timestamp, Uuid, WorkerCtx,
    WorkerExecutorError, anyhow, card_matches_agent_recipient,
    ensure_install_permission_in_surface, permissions_types, refused_runtime_card_parent,
    serialize, worker_error_to_permission_error,
};
use golem_common::model::AgentStatusRecord;
use golem_common::model::card::{SourceCardTransferRecords, SourceCardTransferState};
use golem_common::model::oplog::HostPayloadPair;

/// Decodes a value that the durable call whose `Start` is at `start_index` recorded in the oplog of
/// `agent_id`. A value that does not decode is corrupt history: the error is `OplogFailed` for
/// that agent, and names `what`, the `Start` and the decoder reason.
pub(super) fn decode_recorded_value<T: desert_rust::BinaryDeserializer>(
    agent_id: &AgentId,
    start_index: OplogIndex,
    what: &str,
    bytes: &[u8],
) -> Result<T, WorkerExecutorError> {
    use crate::services::oplog::{OplogReadError, OplogReadSource, UnreadableOplog};

    golem_common::serialization::decode(bytes).map_err(|error| {
        WorkerExecutorError::from(UnreadableOplog::new(
            agent_id,
            OplogReadError::corruption(
                OplogReadSource::Other("permission card"),
                format!(
                    "failed to decode the recorded {what} of the durable call at oplog index {start_index}: {error}"
                ),
            ),
        ))
    })
}

pub(super) fn agent_recipient_pattern(
    context: &AgentPermissionMonomorphizationContext,
) -> RecipientPattern {
    match &context.owner {
        RecipientOwnerContext::AgentType(agent_type) => RecipientPattern::Agent {
            account: context.account.clone(),
            application: context.application.clone(),
            environment: context.environment.clone(),
            component: context.component.clone(),
            agent_type: agent_type.clone(),
        },
        RecipientOwnerContext::ComponentExternalToolOwner => {
            RecipientPattern::ComponentExternalToolOwner {
                account: context.account.clone(),
                application: context.application.clone(),
                environment: context.environment.clone(),
                component: context.component.clone(),
            }
        }
    }
}

pub(super) fn require_agent_install_target(
    target: permissions_types::Holder,
) -> Result<AgentId, permissions_types::PermissionError> {
    match target {
        permissions_types::Holder::Agent(target) => {
            Ok(golem_component_host::agent::decode_agent_id(target))
        }
        permissions_types::Holder::Account(_) | permissions_types::Holder::App(_) => {
            Err(permissions_types::PermissionError::NotPermitted(
                UNSUPPORTED_INSTALL_TARGET_ERROR.to_string(),
            ))
        }
    }
}

pub(super) async fn resolve_install_target_context<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    target: AgentId,
) -> Result<InstallAgentTarget, permissions_types::PermissionError> {
    let owned_target = OwnedAgentId::new(ctx.owned_agent_id().environment_id(), &target);
    let target_metadata = ctx
        .state
        .worker_service
        .get(&owned_target)
        .await
        .map_err(|error| {
            permissions_types::PermissionError::NotPermitted(format!(
                "install-card target metadata lookup failed: {error}"
            ))
        })?
        .ok_or_else(|| {
            permissions_types::PermissionError::InvalidRecipient(format!(
                "install target agent {target} does not exist"
            ))
        })?;
    if target_metadata.initial_worker_metadata.owner_kind
        != golem_common::model::agent::OwnerKind::ComponentAgent
    {
        return Err(permissions_types::PermissionError::InvalidRecipient(
            "install-card target must be a component agent".to_string(),
        ));
    }
    let component_id = target_metadata
        .initial_worker_metadata
        .component_id
        .ok_or_else(|| {
            permissions_types::PermissionError::InvalidRecipient(format!(
                "install target agent {target} has no component"
            ))
        })?;
    let target_revision = Some(&target_metadata).map(|metadata| {
        metadata
            .last_known_status
            .as_ref()
            .map(|status| status.component_revision)
            .unwrap_or(
                metadata
                    .initial_worker_metadata
                    .last_known_status
                    .component_revision,
            )
    });
    let component = ctx
        .state
        .component_service
        .get_metadata(component_id, target_revision)
        .await
        .map_err(|error| {
            permissions_types::PermissionError::NotPermitted(format!(
                "install-card target metadata lookup failed: {error}"
            ))
        })?;
    let agent_type = target_metadata
        .initial_worker_metadata
        .agent_type_name
        .clone()
        .ok_or_else(|| "Owner has no agent type".to_string())
        .map_err(|error| {
            permissions_types::PermissionError::InvalidRecipient(format!(
                "invalid install target agent ID: {error}"
            ))
        })?;

    Ok(InstallAgentTarget {
        agent_id: target,
        holder: AgentPermissionMonomorphizationContext {
            account: component.account_email,
            application: component.application_name,
            environment: component.environment_name,
            component: component.component_name,
            agent: golem_common::model::card::owner::AgentOwnerLeaf {
                agent_id: target,
                agent_type: Some(agent_type.clone()),
            },
            owner: RecipientOwnerContext::AgentType(agent_type),
        },
    })
}

/// Decides whether the caller may install `source_card` on the `target` agent, and resolves the
/// target's holder identity that a template card is instantiated for.
pub(super) async fn decide_install<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    source_card: &StoredCard,
    target: AgentId,
) -> anyhow::Result<Result<InstallAgentTarget, permissions_types::PermissionError>> {
    let target = match resolve_install_target_context(ctx, target).await {
        Ok(target) => target,
        Err(error) => return Ok(Err(error)),
    };
    let target_recipient = agent_recipient_pattern(&target.holder);
    if let Err(error) = ctx
        .with_agent_authority_at_boundary(|ctx| {
            ensure_install_permission_in_surface(
                ctx.state.authority().effective_surface(),
                &ctx.state.created_by_email,
                source_card.card_id(),
                &target_recipient,
            )
        })
        .await
        .map_err(worker_error_to_permission_error)?
    {
        return Ok(Err(error));
    }
    if !card_matches_agent_recipient(source_card, &target.holder) {
        return Ok(Err(
            permissions_types::PermissionError::InstallRecipientMismatch(
                "the target agent does not match any recipient pattern of the card".to_string(),
            ),
        ));
    }
    Ok(Ok(target))
}

impl CardTransferData {
    pub(super) fn request(&self) -> anyhow::Result<HostRequestPermissionCardTransfer> {
        Ok(HostRequestPermissionCardTransfer {
            transfer_id: self.transfer_id,
            source_card: serialize(&self.source_card).map_err(|error| {
                anyhow!(
                    "failed to serialize source permission card {}: {error}",
                    self.source_card.card_id()
                )
            })?,
            installed_card: serialize(&self.installed_card).map_err(|error| {
                anyhow!(
                    "failed to serialize installed permission card {}: {error}",
                    self.installed_card.card_id()
                )
            })?,
            installed_card_provenance: self
                .installed_card_provenance
                .as_ref()
                .map(serialize)
                .transpose()
                .map_err(|error| {
                    anyhow!("failed to serialize installed permission-card provenance: {error}")
                })?,
            target_agent_id: self.target_agent_id,
        })
    }

    /// The transfer that the request recorded at `start_index` in the oplog of `agent_id` holds.
    pub(super) fn from_request(
        agent_id: &AgentId,
        start_index: OplogIndex,
        request: HostRequestPermissionCardTransfer,
    ) -> Result<Self, WorkerExecutorError> {
        let source_card: StoredCard = decode_recorded_value(
            agent_id,
            start_index,
            "source permission card",
            &request.source_card,
        )?;
        let installed_card: StoredCard = decode_recorded_value(
            agent_id,
            start_index,
            "installed permission card",
            &request.installed_card,
        )?;
        let installed_card_provenance = request
            .installed_card_provenance
            .map(|provenance| {
                decode_recorded_value(
                    agent_id,
                    start_index,
                    "installed permission-card provenance",
                    &provenance,
                )
            })
            .transpose()?;

        match &source_card {
            StoredCard::Concrete(_)
                if source_card != installed_card || installed_card_provenance.is_some() =>
            {
                return Err(WorkerExecutorError::unexpected_oplog_entry(
                    start_index,
                    "a concrete source card transferred without modification",
                    format!(
                        "source card {} and installed card {} differ",
                        source_card.card_id(),
                        installed_card.card_id()
                    ),
                ));
            }
            StoredCard::Polymorphic(_) => {
                let StoredCard::Concrete(installed_child) = &installed_card else {
                    return Err(WorkerExecutorError::unexpected_oplog_entry(
                        start_index,
                        "a concrete child for a polymorphic source transfer",
                        "a polymorphic installed card",
                    ));
                };
                if installed_child.parent_ids != [source_card.card_id()] {
                    return Err(WorkerExecutorError::unexpected_oplog_entry(
                        start_index,
                        "an installed child parented directly to its polymorphic source",
                        format!(
                            "installed card {} has parents {:?}",
                            installed_child.card_id, installed_child.parent_ids
                        ),
                    ));
                }
                if installed_card_provenance.is_none() {
                    return Err(WorkerExecutorError::unexpected_oplog_entry(
                        start_index,
                        "runtime provenance for an installed polymorphic child",
                        "missing provenance",
                    ));
                }
            }
            StoredCard::Concrete(_) => {}
        }

        Ok(Self {
            transfer_id: request.transfer_id,
            source_card,
            installed_card,
            installed_card_provenance,
            target_agent_id: request.target_agent_id,
        })
    }

    pub(super) fn source_holder<Ctx: WorkerCtx>(&self, ctx: &DurableWorkerCtx<Ctx>) -> CardHolder {
        CardHolder::Agent(AgentCardHolder {
            environment_id: ctx.owned_agent_id.environment_id,
            agent_id: ctx.owned_agent_id.agent_id,
        })
    }

    /// Card transfers stay within the source agent's environment.
    pub(super) fn target_holder<Ctx: WorkerCtx>(&self, ctx: &DurableWorkerCtx<Ctx>) -> CardHolder {
        CardHolder::Agent(AgentCardHolder {
            environment_id: ctx.owned_agent_id.environment_id,
            agent_id: self.target_agent_id,
        })
    }
}

pub(super) fn installed_card_matches_request(
    actual: &StoredCard,
    requested: &StoredCard,
    provenance: Option<&CardManagedByRuntimeDerived>,
) -> bool {
    if provenance.is_none() {
        return actual == requested;
    }
    match (actual, requested) {
        (StoredCard::Concrete(actual), StoredCard::Concrete(requested)) => {
            actual.card_id == requested.card_id
                && actual.parent_ids == requested.parent_ids
                && actual.lower_positive == requested.lower_positive
                && actual.lower_negative == requested.lower_negative
                && actual.upper_positive == requested.upper_positive
                && actual.upper_negative == requested.upper_negative
                && actual.created_at.as_nanosecond().div_euclid(1_000)
                    == requested.created_at.as_nanosecond().div_euclid(1_000)
                && actual
                    .expires_at
                    .map(|value| value.as_nanosecond().div_euclid(1_000))
                    == requested
                        .expires_at
                        .map(|value| value.as_nanosecond().div_euclid(1_000))
                && actual.system_card == requested.system_card
                && actual.managed_by == provenance.cloned().map(CardManagedBy::RuntimeDerived)
                && requested.managed_by.is_none()
        }
        (StoredCard::Polymorphic(actual), StoredCard::Polymorphic(requested)) => {
            actual == requested
        }
        _ => false,
    }
}

pub(super) fn transfer_progress_mismatch(
    index: OplogIndex,
    message: impl std::fmt::Display,
) -> WorkerExecutorError {
    WorkerExecutorError::unexpected_oplog_entry(
        index,
        "durable permission-card transfer state matching its persisted request",
        message.to_string(),
    )
}

/// The source-side records of `transfer_id`, as the agent status folds them from the oplog.
fn source_transfer_records(
    status: &AgentStatusRecord,
    transfer_id: Uuid,
    index: OplogIndex,
) -> Result<Option<&SourceCardTransferRecords>, WorkerExecutorError> {
    match status.source_card_transfers.get(&transfer_id) {
        None => Ok(None),
        Some(SourceCardTransferState::Recorded(records)) => Ok(Some(records)),
        Some(SourceCardTransferState::Conflict) => Err(transfer_progress_mismatch(
            index,
            format!("transfer {transfer_id} has conflicting durable records of the same kind"),
        )),
    }
}

pub(super) async fn source_transfer_progress<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    transfer: &CardTransferData,
    start_index: OplogIndex,
) -> Result<SourceTransferProgress, WorkerExecutorError> {
    let status = ctx.public_state.worker().get_repaired_status().await?;
    let mut progress = SourceTransferProgress::default();
    let Some(records) = source_transfer_records(&status, transfer.transfer_id, start_index)? else {
        return Ok(progress);
    };
    let source_card_id = transfer.source_card.card_id();
    let installed_card_id = transfer.installed_card.card_id();
    let source_holder = transfer.source_holder(ctx);
    let target_holder = transfer.target_holder(ctx);

    if let Some(card) = &records.derived_card {
        if card.card_id() != installed_card_id
            || !installed_card_matches_request(
                card,
                &transfer.installed_card,
                transfer.installed_card_provenance.as_ref(),
            )
            || transfer.installed_card_provenance.is_none()
        {
            return Err(transfer_progress_mismatch(
                start_index,
                format!(
                    "derived card {} conflicts with transfer {}",
                    card.card_id(),
                    transfer.transfer_id
                ),
            ));
        }
        progress.derived_card = Some(card.clone());
    }
    if let Some(queued) = &records.queued {
        let Some(queued_card) = queued.card.as_ref() else {
            return Err(transfer_progress_mismatch(
                start_index,
                format!(
                    "queued transfer {} is missing its installed card payload",
                    transfer.transfer_id
                ),
            ));
        };
        if queued.card_id != source_card_id
            || !installed_card_matches_request(
                queued_card,
                &transfer.installed_card,
                transfer.installed_card_provenance.as_ref(),
            )
            || queued.target_holder != target_holder
        {
            return Err(transfer_progress_mismatch(
                start_index,
                format!(
                    "queued transfer {} has a conflicting payload or target",
                    transfer.transfer_id
                ),
            ));
        }
        progress.queued = true;
        progress.queued_card = Some(queued_card.clone());
    }
    if let Some(started) = &records.started {
        if started.card_id != source_card_id
            || started.source_holder != source_holder
            || started.target_holder != target_holder
        {
            return Err(transfer_progress_mismatch(
                start_index,
                format!(
                    "source transfer intent {} conflicts with its persisted request",
                    transfer.transfer_id
                ),
            ));
        }
        progress.started = true;
    }
    if let Some(confirmed) = &records.confirmed {
        if confirmed.source_card_id != source_card_id
            || confirmed.installed_card_id != installed_card_id
            || confirmed.target_holder != target_holder
        {
            return Err(transfer_progress_mismatch(
                start_index,
                format!(
                    "source transfer receipt {} conflicts with its persisted request",
                    transfer.transfer_id
                ),
            ));
        }
        progress.confirmed = true;
    }

    if progress.started && !progress.queued {
        return Err(transfer_progress_mismatch(
            start_index,
            format!(
                "source transfer intent {} has no preceding queued payload",
                transfer.transfer_id
            ),
        ));
    }
    if progress.confirmed && !progress.started {
        return Err(transfer_progress_mismatch(
            start_index,
            format!(
                "source transfer receipt {} has no source intent",
                transfer.transfer_id
            ),
        ));
    }
    if transfer.installed_card_provenance.is_some()
        && (progress.queued || progress.started || progress.confirmed)
        && progress.derived_card.is_none()
    {
        return Err(transfer_progress_mismatch(
            start_index,
            format!(
                "polymorphic transfer {} has no preceding CardDerived audit event",
                transfer.transfer_id
            ),
        ));
    }

    Ok(progress)
}

pub(super) async fn load_card_transfer_request<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    start_index: OplogIndex,
) -> Result<HostRequestPermissionCardTransfer, WorkerExecutorError> {
    let entry = ctx.state.oplog.read(start_index).await?;
    let (function_name, request) = match entry {
        OplogEntry::Start {
            function_name,
            request: Some(request),
            ..
        } => (function_name, request),
        other => {
            return Err(WorkerExecutorError::unexpected_oplog_entry(
                start_index,
                format!("{other:?}"),
                "permission-card transfer Start with a request",
            ));
        }
    };
    if function_name != GolemPermissionsInstallTransfer::HOST_FUNCTION_NAME {
        return Err(WorkerExecutorError::unexpected_oplog_entry(
            start_index,
            function_name.to_string(),
            GolemPermissionsInstallTransfer::FQFN,
        ));
    }
    let request: HostRequest =
        ctx.state
            .oplog
            .download_payload(request)
            .await
            .map_err(|error| {
                WorkerExecutorError::runtime(format!(
                    "failed to load durable permission-card transfer request: {error}"
                ))
            })?;
    request.try_into().map_err(|error| {
        WorkerExecutorError::unexpected_oplog_entry(
            start_index,
            "permission-card transfer request payload",
            error,
        )
    })
}

pub(super) async fn complete_source_card_transfer<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    entity_parent_start_index: Option<OplogIndex>,
    transfer_id: Uuid,
    source_card_id: CardId,
    installed_card: &StoredCard,
    target_agent_id: &AgentId,
    started: bool,
    remove_source_membership: bool,
) -> Result<(), WorkerExecutorError> {
    let target_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: ctx.owned_agent_id.environment_id,
        agent_id: *target_agent_id,
    });

    ensure_source_card_transfer_started(
        ctx,
        entity_parent_start_index,
        transfer_id,
        source_card_id,
        &target_holder,
        started,
        remove_source_membership,
    )
    .await?;

    ctx.worker_proxy()
        .deliver_card_transfer(
            target_agent_id,
            ctx.owned_agent_id.environment_id,
            transfer_id,
            source_card_id,
            installed_card,
        )
        .await
        .map_err(|error| {
            WorkerExecutorError::runtime(format!(
                "permission-card transfer delivery failed: {error}"
            ))
        })?;

    ctx.public_state
        .worker()
        .add_and_commit_oplog(OplogEntry::card_transfer_confirmed(
            entity_parent_start_index,
            transfer_id,
            source_card_id,
            installed_card.card_id(),
            target_holder,
        ))
        .await?;

    Ok(())
}

pub(super) async fn ensure_source_card_transfer_started<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    entity_parent_start_index: Option<OplogIndex>,
    transfer_id: Uuid,
    source_card_id: CardId,
    target_holder: &CardHolder,
    started: bool,
    remove_source_membership: bool,
) -> Result<(), WorkerExecutorError> {
    if started {
        return Ok(());
    }

    if ctx.state.is_live() {
        return ctx
            .commit_wallet_entry(OplogEntry::card_transfer_started(
                entity_parent_start_index,
                transfer_id,
                source_card_id,
                CardHolder::Agent(AgentCardHolder {
                    environment_id: ctx.owned_agent_id.environment_id,
                    agent_id: ctx.owned_agent_id.agent_id,
                }),
                target_holder.clone(),
                0,
            ))
            .await;
    }

    if remove_source_membership
        && crate::durable_host::remove_wallet_card(
            &mut ctx.state.agent_wallet_cards,
            &mut ctx.state.wallet_generation,
            source_card_id,
        )?
    {
        ctx.rederive_agent_effective_surface_from_wallet();
    }

    ctx.public_state
        .worker()
        .add_and_commit_oplog(OplogEntry::card_transfer_started(
            entity_parent_start_index,
            transfer_id,
            source_card_id,
            CardHolder::Agent(AgentCardHolder {
                environment_id: ctx.owned_agent_id.environment_id,
                agent_id: ctx.owned_agent_id.agent_id,
            }),
            target_holder.clone(),
            ctx.state.wallet_generation,
        ))
        .await?;

    Ok(())
}

/// Executes the source side of a card transfer. The card service refuses the installed child of
/// a template card whose parent is revoked or expired on every attempt, so that refusal is
/// returned instead of trapping.
pub(super) async fn execute_source_card_transfer<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    transfer: &CardTransferData,
    start_index: OplogIndex,
) -> anyhow::Result<Result<(), PermissionCardDeriveError>> {
    ctx.process_pending_replay_events().await?;
    let progress = source_transfer_progress(ctx, transfer, start_index).await?;
    if progress.confirmed {
        return Ok(Ok(()));
    }

    let mut installed_card = progress
        .queued_card
        .clone()
        .or_else(|| progress.derived_card.clone())
        .unwrap_or_else(|| transfer.installed_card.clone());
    if !progress.queued {
        if matches!(&transfer.source_card, StoredCard::Polymorphic(_))
            && progress.derived_card.is_none()
        {
            let provenance = transfer.installed_card_provenance.clone().ok_or_else(|| {
                anyhow!("polymorphic transfer is missing installed child provenance")
            })?;
            let persisted = match ctx
                .state
                .card_service
                .create_runtime_card(transfer.installed_card.clone(), provenance)
                .await
            {
                Ok(RuntimeCardCreation::Created(persisted)) => *persisted,
                Ok(RuntimeCardCreation::Revoked) => {
                    return Ok(Err(PermissionCardDeriveError::CardRevoked(format!(
                        "installed permission card {} was revoked before the transfer completed",
                        transfer.installed_card.card_id()
                    ))));
                }
                Err(error) => {
                    return match refused_runtime_card_parent(
                        ctx,
                        &transfer.installed_card,
                        transfer.source_card.expires_at(),
                    )
                    .await
                    {
                        Ok(Some(refusal)) => Ok(Err(refusal)),
                        Ok(None) => Err(error.into()),
                        Err(lookup_error) => Err(anyhow!(
                            "{error}; checking the parents of permission card {} also failed: {lookup_error}",
                            transfer.installed_card.card_id()
                        )),
                    };
                }
            };
            if !installed_card_matches_request(
                &persisted,
                &transfer.installed_card,
                transfer.installed_card_provenance.as_ref(),
            ) {
                return Err(anyhow!(
                    "persisted installed permission card {} differs from its durable transfer payload",
                    persisted.card_id()
                ));
            }
            installed_card = persisted;
            ctx.commit_wallet_entry(OplogEntry::CardDerived {
                timestamp: Timestamp::now_utc(),
                entity_parent_start_index: ctx.entity_parent_start_index(),
                card: Box::new(installed_card.clone()),
                wallet_generation: 0,
                transfer_id: Some(transfer.transfer_id),
            })
            .await?;
        }

        ctx.public_state
            .worker()
            .add_and_commit_oplog(OplogEntry::card_event_queued(
                ctx.entity_parent_start_index(),
                Box::new(QueuedCardEvent::transfer_started_with_source(
                    transfer.transfer_id,
                    transfer.source_card.card_id(),
                    installed_card.clone(),
                    transfer.target_holder(ctx),
                )),
            ))
            .await?;
    }

    complete_source_card_transfer(
        ctx,
        ctx.entity_parent_start_index(),
        transfer.transfer_id,
        transfer.source_card.card_id(),
        &installed_card,
        &transfer.target_agent_id,
        progress.started,
        matches!(&transfer.source_card, StoredCard::Concrete(_)),
    )
    .await?;

    Ok(Ok(()))
}

fn pending_source_transfer_progress(
    status: &AgentStatusRecord,
    source: &OwnedAgentId,
    transfer: &QueuedCardEventTransfer,
    installed_card: &StoredCard,
    target_agent_id: &AgentId,
    index: OplogIndex,
) -> Result<PendingSourceTransferProgress, WorkerExecutorError> {
    let source_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: source.environment_id,
        agent_id: source.agent_id,
    });
    let target_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: source.environment_id,
        agent_id: *target_agent_id,
    });
    let Some(records) = source_transfer_records(status, transfer.transfer_id, index)? else {
        return Err(transfer_progress_mismatch(
            index,
            format!(
                "pending transfer {} has no durable queued retry payload",
                transfer.transfer_id
            ),
        ));
    };
    let Some(queued) = &records.queued else {
        return Err(transfer_progress_mismatch(
            index,
            format!(
                "pending transfer {} has no durable queued retry payload",
                transfer.transfer_id
            ),
        ));
    };
    if queued.card_id != transfer.card_id
        || queued.card.as_ref() != Some(installed_card)
        || queued.target_holder != target_holder
    {
        return Err(transfer_progress_mismatch(
            index,
            format!(
                "queued transfer {} has a conflicting retry payload",
                transfer.transfer_id
            ),
        ));
    }

    let mut progress = PendingSourceTransferProgress::default();
    if let Some(started) = &records.started {
        if started.card_id != transfer.card_id
            || started.source_holder != source_holder
            || started.target_holder != target_holder
        {
            return Err(transfer_progress_mismatch(
                index,
                format!(
                    "source transfer intent {} conflicts with its queued retry payload",
                    transfer.transfer_id
                ),
            ));
        }
        progress.started = true;
    }
    if let Some(confirmed) = &records.confirmed {
        if confirmed.source_card_id != transfer.card_id
            || confirmed.installed_card_id != installed_card.card_id()
            || confirmed.target_holder != target_holder
        {
            return Err(transfer_progress_mismatch(
                index,
                format!(
                    "source transfer receipt {} conflicts with its queued retry payload",
                    transfer.transfer_id
                ),
            ));
        }
        progress.confirmed = true;
    }
    if progress.confirmed && !progress.started {
        return Err(transfer_progress_mismatch(
            index,
            format!(
                "source transfer receipt {} has no source intent",
                transfer.transfer_id
            ),
        ));
    }

    Ok(progress)
}

pub(super) fn pending_transfer_target_agent_id(
    index: OplogIndex,
    transfer_id: Uuid,
    target_holder: &CardHolder,
) -> Result<&AgentId, WorkerExecutorError> {
    match target_holder {
        CardHolder::Agent(target_holder) => Ok(&target_holder.agent_id),
        CardHolder::Account(_) | CardHolder::Application(_) => Err(transfer_progress_mismatch(
            index,
            format!("pending transfer {transfer_id} targets an unsupported non-agent holder"),
        )),
    }
}

impl PendingSourceCardTransferRetry {
    pub(crate) fn entity_parent_start_index(&self) -> Option<OplogIndex> {
        self.pending.entity_parent_start_index
    }

    pub(crate) fn is_confirmed(
        &self,
        status: &AgentStatusRecord,
        source: &OwnedAgentId,
    ) -> Result<bool, WorkerExecutorError> {
        Ok(pending_source_transfer_progress(
            status,
            source,
            &self.transfer,
            &self.installed_card,
            &self.target_agent_id,
            self.pending.oplog_index,
        )?
        .confirmed)
    }
}

pub(crate) fn prepare_pending_source_card_transfer_retry(
    status: &AgentStatusRecord,
    source: &OwnedAgentId,
    pending: &PendingCardEventRef,
    transfer: &QueuedCardEventTransfer,
) -> Result<Option<PendingSourceCardTransferRetry>, WorkerExecutorError> {
    let installed_card = transfer.card.as_ref().ok_or_else(|| {
        transfer_progress_mismatch(
            pending.oplog_index,
            format!(
                "pending transfer {} is missing its installed card payload",
                transfer.transfer_id
            ),
        )
    })?;
    let target_agent_id = pending_transfer_target_agent_id(
        pending.oplog_index,
        transfer.transfer_id,
        &transfer.target_holder,
    )?;
    let progress = pending_source_transfer_progress(
        status,
        source,
        transfer,
        installed_card,
        target_agent_id,
        pending.oplog_index,
    )?;
    if progress.confirmed {
        return Ok(None);
    }

    if transfer.card_id == installed_card.card_id() {
        if !matches!(installed_card, StoredCard::Concrete(_)) {
            return Err(transfer_progress_mismatch(
                pending.oplog_index,
                format!(
                    "concrete source transfer {} carries a polymorphic installed card",
                    transfer.transfer_id
                ),
            ));
        }
    } else {
        let StoredCard::Concrete(installed_child) = installed_card else {
            return Err(transfer_progress_mismatch(
                pending.oplog_index,
                format!(
                    "polymorphic source transfer {} carries a polymorphic installed card",
                    transfer.transfer_id
                ),
            ));
        };
        if installed_child.parent_ids != [transfer.card_id] {
            return Err(transfer_progress_mismatch(
                pending.oplog_index,
                format!(
                    "installed card {} is not parented directly to pending transfer source {}",
                    installed_child.card_id, transfer.card_id
                ),
            ));
        }
    }

    Ok(Some(PendingSourceCardTransferRetry {
        transfer_id: transfer.transfer_id,
        source_card_id: transfer.card_id,
        installed_card: installed_card.clone(),
        target_agent_id: *target_agent_id,
        started: progress.started,
        pending: pending.clone(),
        transfer: transfer.clone(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_service_base::error::worker_executor::OplogFailure;
    use test_r::test;

    /// A recorded transfer whose source card does not decode is corrupt history at the `Start`
    /// of the transfer: `OplogFailed` with the index and the version byte.
    #[test]
    fn an_undecodable_recorded_source_card_is_unreadable_at_its_call() {
        let request = HostRequestPermissionCardTransfer {
            transfer_id: Uuid::from_u128(0x7a),
            source_card: vec![255, 7, 7],
            installed_card: vec![255, 7, 7],
            installed_card_provenance: None,
            target_agent_id: AgentId::from_parts(3, 5),
        };

        let agent_id = AgentId::from_parts(4, 6);

        let error = CardTransferData::from_request(&agent_id, OplogIndex::from_u64(9), request)
            .expect_err("an undecodable card must fail");

        let WorkerExecutorError::OplogFailed {
            agent_id: failed,
            failure: OplogFailure::Failed { details },
        } = &error
        else {
            panic!("expected an unreadable oplog, got {error:?}");
        };
        assert_eq!(*failed, agent_id);
        assert!(details.contains("oplog index 9:"), "{details}");
        assert!(
            details.contains("unknown serialization version: 255"),
            "{details}"
        );
    }
}

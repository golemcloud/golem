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

use super::handles::{HandleCard, handle_card};
use super::{
    CardId, CardResourcePattern, CardRevokeResult, CardVerb, DurabilityHost, DurableCallSession,
    DurableFunctionType, DurableWorkerCtx, GolemPermissionsRevokePersist,
    HostRequestPermissionCardRevoke, HostResponsePermissionCardsRevoked, NotCancellable,
    PermissionCardHandleRep, PermissionCardResolver, PermissionCardRevokeError, Resource,
    StoredCard, WorkerCtx, WorkerExecutorError, anyhow, effective_surface_without_card,
    ensure_card_permission, ensure_card_permission_in_surface, permissions_revoke,
    permissions_types, resolve_permission_card_within_recorded_call, scope_card_operation_error,
};
use crate::durable_host::attribution::with_import_access;
use crate::durable_host::call_coordinator::{
    apply_card_revoked_cascade_initiation, run_in_worker_task,
    with_agent_authority_at_boundary_initiation,
};
use crate::durable_host::concurrent::initiation::InlineInitiationAccess;
use crate::durable_host::concurrent::{
    AccessClaimOptions, AccessorContext, DeferredCallReplayOutcome, access_invocation_id,
};
use crate::durable_host::golem::v1x::retained_access;
use crate::services::HasWorker;
use golem_common::model::account::AccountEmail;
use golem_common::model::card::EffectiveSurface;
use golem_schema::schema::schema_value::PermissionCardValuePayload;
use wasmtime::component::{Accessor, HasSelf};

pub(super) fn ensure_revoke_authority(
    target_and_ancestor_ids: &[CardId],
    active_wallet_card_ids: &[CardId],
) -> Result<(), permissions_types::PermissionError> {
    if active_wallet_card_ids
        .iter()
        .any(|card_id| target_and_ancestor_ids.contains(card_id))
    {
        Ok(())
    } else {
        Err(permissions_types::PermissionError::NotPermitted(
            "revoke requires possession of the target card or one of its live ancestors"
                .to_string(),
        ))
    }
}

/// The authority of a revoke, captured when the revoke starts. A wallet card gives authority only
/// while the owner's wallet still holds it; the revoke checks both of its requirements again under
/// the card-event boundary, just before the card service revokes.
pub(super) struct RevokeAuthority {
    pub(super) surface: EffectiveSurface,
    pub(super) created_by_email: AccountEmail,
    pub(super) wallet_card_ids: Vec<CardId>,
    pub(super) scope_card_ids: Vec<CardId>,
}

impl RevokeAuthority {
    /// Checks the revoke against the cards that the owner holds now: the `card : revoke`
    /// permission of the authority that remains without the wallet cards that left, and possession
    /// of the target or one of its live ancestors. Returns the held cards, which the revoke pins
    /// until it ends, because they authorize both checks.
    pub(super) fn at_boundary(
        &self,
        holds: impl Fn(&CardId) -> bool,
        target_and_ancestor_ids: &[CardId],
    ) -> Result<Vec<CardId>, permissions_types::PermissionError> {
        let (held_wallet, left): (Vec<CardId>, Vec<CardId>) =
            self.wallet_card_ids.iter().copied().partition(&holds);
        let surface = left.iter().fold(self.surface.clone(), |surface, card_id| {
            effective_surface_without_card(&surface, *card_id)
        });
        ensure_card_permission_in_surface(
            &surface,
            &self.created_by_email,
            CardVerb::Revoke,
            CardResourcePattern::Any,
        )?;
        let held: Vec<CardId> = held_wallet
            .into_iter()
            .chain(self.scope_card_ids.iter().copied())
            .collect();
        ensure_revoke_authority(target_and_ancestor_ids, &held)?;
        Ok(held)
    }
}

pub(super) fn capture_revoke_authority<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
) -> Result<RevokeAuthority, permissions_types::PermissionError> {
    ensure_card_permission(ctx, CardVerb::Revoke, CardResourcePattern::Any)?;
    let wallet = if ctx.state.is_live() {
        &ctx.state.authority_wallet.cards
    } else {
        &ctx.state.agent_wallet_cards
    };
    let (wallet_card_ids, scope_card_ids) = ctx
        .state
        .authority()
        .effective_surface()
        .source_card_ids
        .iter()
        .copied()
        .partition(|card_id| wallet.contains_key(card_id));
    Ok(RevokeAuthority {
        surface: ctx.state.authority().effective_surface().clone(),
        created_by_email: ctx.state.created_by_email.clone(),
        wallet_card_ids,
        scope_card_ids,
    })
}

/// Resolves the revoked card, checks that the caller holds it or a live ancestor, and revokes it
/// at the card service. Runs inside the `persist-revoked-cards` call, whose response records the
/// outcome. The check reads the owner's current wallet under its card-event boundary, under which
/// every wallet change commits, so a card that a concurrent call gave away since the revoke
/// started gives no authority. The check pins the authorizing wallet cards and releases the
/// boundary before the card service revokes, so card events do not wait for the card service,
/// and a transfer of a pinned card waits until the revoke has ended.
async fn permission_card_revoke_response<U, Ctx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    snapshot: &PermissionCardValuePayload,
    cached: Option<StoredCard>,
    authority: Result<RevokeAuthority, permissions_types::PermissionError>,
) -> Result<HostResponsePermissionCardsRevoked, WorkerExecutorError>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
{
    let card_id = CardId(snapshot.card_id);
    let authority = match authority {
        Ok(card_ids) => card_ids,
        Err(error) => {
            return Ok(HostResponsePermissionCardsRevoked {
                result: Err(permission_error_to_revoke_error(error)?),
            });
        }
    };
    let card = match resolve_permission_card_within_recorded_call(accessor, snapshot, cached).await
    {
        Ok(card) => card,
        Err(error) => {
            return Ok(HostResponsePermissionCardsRevoked {
                result: Err(permission_error_to_revoke_error(error)?),
            });
        }
    };
    if card.card_id() != card_id {
        return Err(WorkerExecutorError::runtime(format!(
            "permission-card revoke handle resolved to {}, expected {card_id}",
            card.card_id()
        )));
    }
    let (worker, owner, card_service) = with_import_access(accessor, |mut access| {
        let ctx = access.get();
        (
            ctx.public_state.worker(),
            ctx.state.owner_wallet.clone(),
            ctx.state.card_service.clone(),
        )
    });
    let ancestor_ids = card_service.live_ancestor_ids_including_self(&card).await?;
    let task_worker = worker.clone();
    let pin = run_in_worker_task(&task_worker, async move {
        let boundary = owner.lock_boundary().await?;
        let wallet = owner.snapshot();
        let authorizing = match authority
            .at_boundary(|card_id| wallet.cards.contains_key(card_id), &ancestor_ids)
        {
            Ok(authorizing) => authorizing,
            Err(error) => return Ok(Err(error)),
        };
        let pin = owner.revoke_pins.pin(authorizing);
        drop(boundary);
        Ok(Ok(pin))
    })
    .await?;
    let pin = match pin {
        Ok(pin) => pin,
        Err(error) => {
            return Ok(HostResponsePermissionCardsRevoked {
                result: Err(permission_error_to_revoke_error(error)?),
            });
        }
    };
    let revoked = card_service.revoke_card(card_id).await?;
    drop(pin);

    let result = match revoked {
        CardRevokeResult::Revoked(card_ids) => {
            Ok(card_ids.into_iter().map(|card_id| card_id.0).collect())
        }
        CardRevokeResult::AlreadyRevoked(message) => {
            Err(PermissionCardRevokeError::AlreadyRevoked(message))
        }
        CardRevokeResult::NotPermitted(message) => {
            Err(PermissionCardRevokeError::NotPermitted(message))
        }
    };
    Ok(HostResponsePermissionCardsRevoked { result })
}

pub(super) fn permission_error_to_revoke_error(
    error: permissions_types::PermissionError,
) -> Result<PermissionCardRevokeError, WorkerExecutorError> {
    match error {
        permissions_types::PermissionError::CardRevoked(message) => {
            Ok(PermissionCardRevokeError::CardRevoked(message))
        }
        permissions_types::PermissionError::NotPermitted(message) => {
            Ok(PermissionCardRevokeError::NotPermitted(message))
        }
        error => Err(WorkerExecutorError::runtime(format!(
            "unexpected permission-card revoke error: {error:?}"
        ))),
    }
}

/// The cards that a revoke response removes from the caller's own view.
fn locally_revoked_card_ids(
    response: &HostResponsePermissionCardsRevoked,
    card_id: CardId,
) -> Vec<CardId> {
    match &response.result {
        Ok(card_ids) => card_ids.iter().copied().map(CardId).collect(),
        Err(PermissionCardRevokeError::AlreadyRevoked(_))
        | Err(PermissionCardRevokeError::CardRevoked(_)) => vec![card_id],
        Err(PermissionCardRevokeError::NotPermitted(_)) => Vec::new(),
    }
}

/// The guest result of a recorded revoke response.
fn revoke_result(
    response: HostResponsePermissionCardsRevoked,
) -> anyhow::Result<Result<u32, permissions_types::PermissionError>> {
    match response.result {
        Ok(revoked_card_ids) => {
            let count = u32::try_from(revoked_card_ids.len())
                .map_err(|_| anyhow!("permission-card revoke count exceeds u32"))?;
            Ok(Ok(count))
        }
        Err(PermissionCardRevokeError::AlreadyRevoked(message))
        | Err(PermissionCardRevokeError::CardRevoked(message)) => Ok(Err(
            permissions_types::PermissionError::CardRevoked(message),
        )),
        Err(PermissionCardRevokeError::NotPermitted(message)) => Ok(Err(
            permissions_types::PermissionError::NotPermitted(message),
        )),
    }
}

impl<Ctx: WorkerCtx> permissions_revoke::Host for DurableWorkerCtx<Ctx> {}

impl<U: Send + 'static, Ctx: WorkerCtx> permissions_revoke::HostWithStore<U>
    for HasSelf<DurableWorkerCtx<Ctx>>
{
    /// Revokes the card in one `persist-revoked-cards` call, which captures the caller's revoke
    /// authority when it starts, revokes the card at the card service and applies the cascade
    /// to the caller's wallet before it completes. The card's handle is released when the
    /// import is called; a scope card or an invalid handle is refused without a durable call.
    async fn revoke_card(
        accessor: &Accessor<U, Self>,
        c: Resource<PermissionCardHandleRep>,
    ) -> anyhow::Result<Result<u32, permissions_types::PermissionError>> {
        let call_invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let card = with_import_access(accessor, |mut access| {
            let ctx = access.get();
            DurabilityHost::observe_function_call(ctx, "golem::permissions::revoke", "revoke-card");
            let card = handle_card(ctx, &c);
            ctx.drop_permission_card_handle(c);
            card
        });
        let (snapshot, cached) = match card {
            Ok(HandleCard::Scope(_)) => return Ok(Err(scope_card_operation_error("revoke-card"))),
            Ok(HandleCard::Persistent { snapshot, cached }) => (snapshot, cached),
            Err(error) => {
                return Ok(Err(permissions_types::PermissionError::NotPermitted(
                    format!("invalid permission-card handle: {error}"),
                )));
            }
        };
        let card_id = CardId(snapshot.card_id);
        let (response, delivery) =
            retained_access(accessor, "permission-card revoke", move |accessor| {
                Box::pin(async move {
                    let mut admitted = None;
                    let mut handle = DurableCallSession::<
                        GolemPermissionsRevokePersist,
                        NotCancellable,
                    >::start_access_with_options_and_agent_authority_capture(
                        accessor,
                        accessor.getter(),
                        DurableFunctionType::WriteRemote,
                        AccessClaimOptions {
                            invocation_id: call_invocation_id,
                            ..Default::default()
                        },
                        capture_revoke_authority,
                        async |start, captured| {
                            if start.is_live {
                                admitted = captured;
                            }
                            Ok(HostRequestPermissionCardRevoke { card_id: card_id.0 })
                        },
                    )
                    .await?;
                    let (response, delivery) = 'result: {
                        let authority = if handle.is_live() {
                            match admitted {
                                Some(authority) => authority,
                                None => {
                                    return Err(handle.trap(WorkerExecutorError::runtime(
                                        "live permission-card revoke has no captured authority",
                                    )));
                                }
                            }
                        } else {
                            match handle
                                .replay_access_deferred(accessor, accessor.getter())
                                .await?
                            {
                                DeferredCallReplayOutcome::Replayed(response, delivery) => {
                                    break 'result (response, delivery);
                                }
                                DeferredCallReplayOutcome::Incomplete(live) => {
                                    handle = live;
                                    let mut context =
                                        AccessorContext::new(accessor, accessor.getter());
                                    match with_agent_authority_at_boundary_initiation(
                                        &mut InlineInitiationAccess::new(&mut context),
                                        capture_revoke_authority,
                                    )
                                    .await
                                    {
                                        Ok(authority) => authority,
                                        Err(error) => return Err(handle.trap(error)),
                                    }
                                }
                            }
                        };
                        let response = match permission_card_revoke_response(
                            accessor, &snapshot, cached, authority,
                        )
                        .await
                        {
                            Ok(response) => response,
                            Err(error) => return Err(handle.trap(error)),
                        };
                        let revoked = locally_revoked_card_ids(&response, card_id);
                        let parent = with_import_access(accessor, |mut access| {
                            access.get().entity_parent_start_index()
                        });
                        // The cascade removes queued revocations of these cards from the pending
                        // card events, which the card event boundary reads from the agent status
                        // only. A live revoke commits and folds the cascade before it completes;
                        // the finish commit of an ephemeral agent would not fold it.
                        let mut context = AccessorContext::new(accessor, accessor.getter());
                        if let Err(error) = apply_card_revoked_cascade_initiation(
                            &mut InlineInitiationAccess::new(&mut context),
                            parent,
                            &revoked,
                        )
                        .await
                        {
                            return Err(handle.trap(error));
                        }
                        handle
                            .complete_access_deferred(accessor, accessor.getter(), response)
                            .await?
                    };
                    let revoked = locally_revoked_card_ids(&response, card_id);
                    if !revoked.is_empty() {
                        let card_service = with_import_access(accessor, |mut access| {
                            access.get().state.card_service.clone()
                        });
                        card_service.record_revoked_cards(&revoked).await;
                    }
                    Ok((response, delivery))
                })
            })
            .await?;
        delivery
            .deliver_at_accessor_terminal_with_result(
                accessor,
                || revoke_result(response),
                Box::new(|_| {}),
            )
            .await
    }
}

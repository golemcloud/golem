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

use super::CardId;
use super::decisions::record_card_decision_access;
use super::handles::{
    HandleCard, handle_card, invalid_handle_permission_error, resolve_permission_card_access,
    scope_card_operation_error,
};
use super::operation::OperationDelivery;
use super::transfer::{
    decide_install_access, decode_recorded_value, execute_source_card_transfer_access,
};
use super::{
    CardManagedByRuntimeDerived, CardResourcePattern, CardTransferData, CardVerb, CommitLevel,
    DurabilityHost, DurableCallSession, DurableFunctionType, DurableWorkerCtx,
    GolemPermissionsInstallDecision, GolemPermissionsInstallTransfer, GolemPermissionsSelfVersion,
    GolemPermissionsSelfWallet, HasWorker, HostRequestNoInput,
    HostResponsePermissionCardTransferComplete, HostResponsePermissionWallet,
    HostResponsePermissionWalletVersion, InstallAgentTarget, NotCancellable, OwnedAgentId,
    PermissionCardEntry, PermissionCardHandleRep, PermissionCardResolver, Resource, ScopeCard,
    StoredCard, WorkerCtx, anyhow, derive_error_to_permission_error, durable_now_access,
    ensure_card_permission, instantiate_polymorphic_card_for_agent, load_card_transfer_request,
    permissions_types, permissions_wallet, require_agent_install_target, serialize,
};
use crate::durable_host::InvocationKey;
use crate::durable_host::attribution::with_import_access;
use crate::durable_host::authorization::context::{installed_child_card_id, transfer_id};
use crate::durable_host::call_coordinator::{
    active_agent_wallet_cards_snapshot_initiation, process_pending_replay_events_access,
    with_agent_authority_at_boundary_initiation,
};
use crate::durable_host::concurrent::initiation::{InitiationAccess, InlineInitiationAccess};
use crate::durable_host::concurrent::{
    AccessClaimOptions, AccessorContext, DeferredCallReplayOutcome, access_invocation_id,
};
use crate::durable_host::golem::v1x::retained_access;
use crate::durable_host::runtime_image::resources::PushResource;
use golem_common::model::oplog::OplogIndex;
use golem_common::model::{AgentId, InvocationId};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::sync::{Arc, Mutex};
use wasmtime::component::{Accessor, HasSelf};

/// Reads the wallet that a live `self-wallet` call lists. The result is recorded: replay applies
/// the card events of an invocation at their recorded positions, but an unrecorded read has no
/// position, so replay could apply an event committed between two reads before both of them.
async fn observe_self_wallet_access<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
) -> anyhow::Result<HostResponsePermissionWallet> {
    let mut context = AccessorContext::new(accessor, accessor.getter());
    let mut access = InlineInitiationAccess::new(&mut context);
    let cards = active_agent_wallet_cards_snapshot_initiation(&mut access)
        .await?
        .iter()
        .map(|card| {
            serialize(card).map_err(|err| {
                anyhow!(
                    "failed to serialize observed wallet card {}: {err}",
                    card.card_id()
                )
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    // A scope card lent to this invocation is listed only to a holder that may inspect cards;
    // for any other holder it stays sealed: it still authorizes, but is not enumerated. The
    // card is read after the boundary has applied revocations and expiry, so a scope card
    // invalidated at this boundary is never handed out again. Once the invocation's export
    // returned, the card no longer bounds the calls it makes, and is not listed to them.
    let scope_card = with_agent_authority_at_boundary_initiation(&mut access, |ctx| {
        let scope_card = ctx.state.authority().bound_scope_card().cloned()?;
        ensure_card_permission(ctx, CardVerb::Inspect, CardResourcePattern::Any)
            .ok()
            .map(|()| scope_card)
    })
    .await?
    .map(|scope_card| {
        serialize(&scope_card).map_err(|err| {
            anyhow!(
                "failed to serialize lent scope card {}: {err}",
                scope_card.scope_card_id
            )
        })
    })
    .transpose()?;

    Ok(HostResponsePermissionWallet { cards, scope_card })
}

/// The cards and the lent scope card that a `self-wallet` call whose `Start` is at `start_index`
/// recorded.
fn decode_observed_wallet(
    agent_id: &AgentId,
    start_index: OplogIndex,
    observed: HostResponsePermissionWallet,
) -> anyhow::Result<(Vec<StoredCard>, Option<ScopeCard>)> {
    let cards = observed
        .cards
        .iter()
        .map(|bytes| decode_recorded_value(agent_id, start_index, "wallet card", bytes))
        .collect::<Result<Vec<StoredCard>, _>>()?;
    let scope_card = observed
        .scope_card
        .map(|bytes| decode_recorded_value(agent_id, start_index, "lent scope card", &bytes))
        .transpose()?;
    Ok((cards, scope_card))
}

/// Whether the handle of the lent scope card `scope_card_id`, created for the invocation
/// `invocation_key`, is held when the guest receives it: the delivering host code is still
/// attributed to that invocation, and the invocation is still bound to the card. A delivery that
/// falls back to another invocation's entry, or that comes after the scope ended, creates the
/// handle retired.
fn scope_handle_held(
    attributed: InvocationKey,
    bound_scope_card_id: Option<CardId>,
    invocation_key: golem_common::model::InvocationId,
    scope_card_id: CardId,
) -> bool {
    attributed == InvocationKey::Invocation(invocation_key)
        && bound_scope_card_id == Some(scope_card_id)
}

/// Pushes the handles of a `self-wallet` result. The lent scope card's handle belongs to
/// `invocation_key`, the invocation the import is attributed to; see [`scope_handle_held`].
fn push_wallet_handles<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    cards: Vec<StoredCard>,
    scope_card: Option<ScopeCard>,
    invocation_key: Option<golem_common::model::InvocationId>,
) -> anyhow::Result<Vec<permissions_types::WalletCard>> {
    let mut wallet_cards = cards
        .into_iter()
        .map(|card| {
            let template = matches!(card, StoredCard::Polymorphic(_));
            let handle = ctx.table().push_resource(PermissionCardHandleRep::new(
                PermissionCardEntry::from_card(card),
            ))?;
            Ok(if template {
                permissions_types::WalletCard::Template(handle)
            } else {
                permissions_types::WalletCard::Concrete(handle)
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    if let Some(scope_card) = scope_card {
        let invocation_key = invocation_key
            .ok_or_else(|| anyhow!("an admitted scope card requires an active invocation"))?;
        let bound = scope_handle_held(
            ctx.state.attributed_key(),
            ctx.state
                .authority()
                .bound_scope_card()
                .map(|bound| bound.scope_card_id),
            invocation_key,
            scope_card.scope_card_id,
        );
        let root_card_ids = scope_card.root_card_ids.clone();
        let mut entry =
            PermissionCardEntry::from_scope(scope_card, invocation_key, Default::default());
        if !bound {
            entry.retire();
        }
        let handle = ctx
            .table()
            .push_resource(PermissionCardHandleRep::new(entry))?;
        if bound {
            ctx.state
                .authority_mut()
                .hold_scope_handle(handle.rep(), root_card_ids);
        }
        wallet_cards.push(permissions_types::WalletCard::Scope(handle));
    }

    Ok(wallet_cards)
}

impl<U: Send + 'static, Ctx: WorkerCtx> permissions_wallet::HostWithStore<U>
    for HasSelf<DurableWorkerCtx<Ctx>>
{
    async fn self_wallet(
        accessor: &Accessor<U, Self>,
    ) -> anyhow::Result<Vec<permissions_types::WalletCard>> {
        let invocation_key = with_import_access(accessor, |mut access| {
            access.get().state.get_current_idempotency_key()
        });
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (cards, scope_card, delivery) =
            retained_access(accessor, "self-wallet read", move |accessor| {
                Box::pin(async move {
                    let mut handle =
                        DurableCallSession::<GolemPermissionsSelfWallet, NotCancellable>::start_access_with_options(
                            accessor,
                            accessor.getter(),
                            DurableFunctionType::ReadLocal,
                            AccessClaimOptions {
                                invocation_id,
                                ..Default::default()
                            },
                            HostRequestNoInput {},
                        )
                        .await?;
                    let start_index = handle.start_index();
                    let (observed, delivery) = 'result: {
                        if !handle.is_live() {
                            match handle
                                .replay_access_deferred(accessor, accessor.getter())
                                .await?
                            {
                                DeferredCallReplayOutcome::Replayed(response, delivery) => {
                                    break 'result (response, delivery);
                                }
                                DeferredCallReplayOutcome::Incomplete(live) => handle = live,
                            }
                        }
                        let observed = match observe_self_wallet_access(accessor).await {
                            Ok(observed) => observed,
                            Err(error) => return Err(handle.trap(error)),
                        };
                        handle
                            .complete_access_deferred(accessor, accessor.getter(), observed)
                            .await?
                    };
                    let agent_id = with_import_access(accessor, |mut access| {
                        access.get().state.owned_agent_id.agent_id
                    });
                    match decode_observed_wallet(&agent_id, start_index, observed) {
                        Ok((cards, scope_card)) => Ok((cards, scope_card, delivery)),
                        Err(error) => {
                            delivery.suppress();
                            Err(error)
                        }
                    }
                })
            })
            .await?;
        delivery
            .deliver_at_accessor_terminal_with_result(
                accessor,
                || {
                    with_import_access(accessor, |mut access| {
                        push_wallet_handles(access.get(), cards, scope_card, invocation_key)
                    })
                },
                Box::new(|_| {}),
            )
            .await
    }

    async fn self_version(
        accessor: &Accessor<U, Self>,
    ) -> anyhow::Result<permissions_types::WalletVersionToken> {
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (observed, delivery) =
            retained_access(accessor, "self-version read", move |accessor| {
                Box::pin(async move {
                    let mut handle = DurableCallSession::<
                        GolemPermissionsSelfVersion,
                        NotCancellable,
                    >::start_access_with_options(
                        accessor,
                        accessor.getter(),
                        DurableFunctionType::ReadLocal,
                        AccessClaimOptions {
                            invocation_id,
                            ..Default::default()
                        },
                        HostRequestNoInput {},
                    )
                    .await?;
                    if !handle.is_live() {
                        match handle
                            .replay_access_deferred(accessor, accessor.getter())
                            .await?
                        {
                            DeferredCallReplayOutcome::Replayed(response, delivery) => {
                                return Ok((response, delivery));
                            }
                            DeferredCallReplayOutcome::Incomplete(live) => handle = live,
                        }
                    }
                    let observed = async {
                        let mut context = AccessorContext::new(accessor, accessor.getter());
                        let mut access = InlineInitiationAccess::new(&mut context);
                        active_agent_wallet_cards_snapshot_initiation(&mut access).await?;
                        access
                            .window(|ctx| HostResponsePermissionWalletVersion {
                                wallet_id_hash: ctx.wallet_id_hash().to_vec(),
                                generation: ctx.wallet_generation(),
                            })
                            .await
                    }
                    .await;
                    let observed = match observed {
                        Ok(observed) => observed,
                        Err(error) => return Err(handle.trap(error)),
                    };
                    Ok(handle
                        .complete_access_deferred(accessor, accessor.getter(), observed)
                        .await?)
                })
            })
            .await?;
        delivery
            .deliver_at_accessor_terminal_with_result(
                accessor,
                || {
                    Ok::<_, anyhow::Error>(permissions_types::WalletVersionToken {
                        wallet_id_hash: observed.wallet_id_hash,
                        generation: observed.generation,
                    })
                },
                Box::new(|_| {}),
            )
            .await
    }

    /// Resolves the card's liveness, decides the install in a recorded call, reads the clock for
    /// a template card, then transfers the card in the call whose result ends the operation. The
    /// card's handle is released when the import is called.
    async fn install_card(
        accessor: &Accessor<U, Self>,
        card: Resource<PermissionCardHandleRep>,
        target: permissions_types::Holder,
    ) -> anyhow::Result<Result<(), permissions_types::PermissionError>> {
        let call_invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (card, invocation_id, invocation_key, owned_agent_id) =
            with_import_access(accessor, |mut access| {
                let ctx = access.get();
                DurabilityHost::observe_function_call(
                    ctx,
                    "golem::permissions::wallet",
                    "install-card",
                );
                let held = handle_card(ctx, &card);
                ctx.drop_permission_card_handle(card);
                (
                    held,
                    ctx.attribution
                        .resolve()
                        .and_then(|key| key.invocation_id()),
                    ctx.state.get_current_idempotency_key(),
                    ctx.owned_agent_id.clone(),
                )
            });
        let (result, delivery) =
            retained_access(accessor, "permission-card install", move |accessor| {
                Box::pin(async move {
                    let mut delivery = OperationDelivery::default();
                    let outcome = async {
                        let target = match require_agent_install_target(target) {
                            Ok(target) => target,
                            Err(error) => return anyhow::Ok(Err(error)),
                        };
                        let (snapshot, cached) = match card {
                            Err(error) => {
                                return anyhow::Ok(Err(invalid_handle_permission_error(error)));
                            }
                            Ok(HandleCard::Scope(_)) => {
                                return anyhow::Ok(Err(scope_card_operation_error("install-card")));
                            }
                            Ok(HandleCard::Persistent { snapshot, cached }) => (snapshot, cached),
                        };
                        let (resolved, liveness_delivery) = resolve_permission_card_access(
                            accessor,
                            call_invocation_id,
                            snapshot,
                            cached,
                        )
                        .await?;
                        delivery.keep(liveness_delivery)?;
                        let source_card = match resolved {
                            Ok(card) => card,
                            Err(error) => return anyhow::Ok(Err(error)),
                        };
                        let decision_source = source_card.clone();
                        delivery.settle()?;
                        let (decided, decision_delivery) = record_card_decision_access::<
                            _,
                            _,
                            GolemPermissionsInstallDecision,
                            InstallAgentTarget,
                            _,
                        >(
                            accessor,
                            call_invocation_id,
                            invocation_id,
                            vec![source_card.card_id().0],
                            move |accessor| {
                                Box::pin(async move {
                                    decide_install_access(accessor, &decision_source, target).await
                                })
                            },
                        )
                        .await?;
                        delivery.keep(decision_delivery)?;
                        let target = match decided {
                            Ok(target) => target,
                            Err(error) => return anyhow::Ok(Err(error)),
                        };
                        // Replay and the repair of an incomplete transfer read this from the
                        // recorded decision.
                        let source_in_wallet = target.source_in_wallet;
                        let invocation_key = invocation_key.ok_or_else(|| {
                            anyhow!("permission-card transfer requires an active invocation")
                        })?;
                        let created_at = match &source_card {
                            StoredCard::Concrete(_) => None,
                            StoredCard::Polymorphic(_) => {
                                delivery.settle()?;
                                let (now, now_delivery) =
                                    durable_now_access(accessor, call_invocation_id).await?;
                                delivery.keep(now_delivery)?;
                                Some(now)
                            }
                        };
                        delivery.settle()?;
                        let built = Arc::new(Mutex::new(None));
                        let slot = built.clone();
                        let transfer_owner = owned_agent_id.clone();
                        // The transfer derives from the call's own `Start` index, which live and replay
                        // agree on.
                        let mut handle = DurableCallSession::<
                            GolemPermissionsInstallTransfer,
                            NotCancellable,
                        >::start_access_with_options_and_indexed_request(
                            accessor,
                            accessor.getter(),
                            DurableFunctionType::WriteLocal,
                            AccessClaimOptions {
                                invocation_id: call_invocation_id,
                                ..Default::default()
                            },
                            move |start_index| {
                                let transfer = card_transfer_at(
                                    source_card,
                                    &target,
                                    created_at,
                                    &transfer_owner,
                                    invocation_key,
                                    start_index,
                                );
                                let request = transfer.request().map_err(|error| {
                                    WorkerExecutorError::runtime(error.to_string())
                                })?;
                                *slot.lock().unwrap() = Some(transfer);
                                Ok(request)
                            },
                        )
                        .await?;
                        let start_index = handle.start_index();
                        let mut transfer = built.lock().unwrap().take();
                        if handle.is_live() {
                            let worker = with_import_access(accessor, |mut access| {
                                access.get().public_state.worker()
                            });
                            worker
                                .commit_oplog_and_update_state(CommitLevel::Always)
                                .await?;
                        } else {
                            match handle
                                .replay_access_deferred(accessor, accessor.getter())
                                .await?
                            {
                                DeferredCallReplayOutcome::Replayed(response, replay_delivery) => {
                                    delivery.keep(replay_delivery)?;
                                    process_pending_replay_events_access(
                                        accessor,
                                        accessor.getter(),
                                    )
                                    .await?;
                                    return anyhow::Ok(
                                        response.result.map_err(derive_error_to_permission_error),
                                    );
                                }
                                DeferredCallReplayOutcome::Incomplete(live) => {
                                    handle = live;
                                    let oplog = with_import_access(accessor, |mut access| {
                                        access.get().state.oplog.clone()
                                    });
                                    transfer = Some(CardTransferData::from_request(
                                        &owned_agent_id.agent_id,
                                        start_index,
                                        load_card_transfer_request(
                                            &oplog,
                                            start_index,
                                            handle.recorded_request_ref()?,
                                        )
                                        .await?,
                                    )?);
                                }
                            }
                        }
                        let transfer = transfer.expect("a live transfer has its request");
                        let result = match execute_source_card_transfer_access(
                            accessor,
                            &transfer,
                            start_index,
                            source_in_wallet,
                        )
                        .await
                        {
                            Ok(result) => result,
                            Err(error) => return Err(handle.trap(error)),
                        };
                        let (response, completion) = handle
                            .complete_access_deferred(
                                accessor,
                                accessor.getter(),
                                HostResponsePermissionCardTransferComplete { result },
                            )
                            .await?;
                        delivery.keep(completion)?;
                        anyhow::Ok(response.result.map_err(derive_error_to_permission_error))
                    }
                    .await;
                    delivery.finish(outcome)
                })
            })
            .await?;
        delivery.deliver(accessor, move |_| Ok(result)).await
    }
}

/// The transfer of `source_card` to `target` that the install call whose `Start` is at
/// `operation_index` makes. A template card is instantiated for the target at `created_at`.
fn card_transfer_at(
    source_card: StoredCard,
    target: &InstallAgentTarget,
    created_at: Option<jiff::Timestamp>,
    owned_agent_id: &OwnedAgentId,
    invocation_key: InvocationId,
    operation_index: OplogIndex,
) -> CardTransferData {
    let (installed_card, installed_card_provenance) = match (&source_card, created_at) {
        (StoredCard::Polymorphic(source), Some(created_at)) => (
            StoredCard::Concrete(instantiate_polymorphic_card_for_agent(
                source,
                &target.holder,
                installed_child_card_id(owned_agent_id, &invocation_key, operation_index),
                created_at,
            )),
            Some(CardManagedByRuntimeDerived {
                environment_id: owned_agent_id.environment_id,
                agent_id: owned_agent_id.agent_id,
                invocation_key,
                oplog_index: operation_index,
            }),
        ),
        _ => (source_card.clone(), None),
    };
    CardTransferData {
        transfer_id: transfer_id(owned_agent_id, &invocation_key, operation_index),
        source_card,
        installed_card,
        installed_card_provenance,
        target_agent_id: target.agent_id,
    }
}

impl<Ctx: WorkerCtx> permissions_wallet::Host for DurableWorkerCtx<Ctx> {}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::InvocationId;
    use test_r::test;

    #[test]
    fn a_lent_scope_handle_is_held_only_by_its_attributed_and_bound_invocation() {
        let invocation = InvocationId::from(uuid::Uuid::from_u128(1));
        let other_invocation = InvocationId::from(uuid::Uuid::from_u128(2));
        let scope_card_id = CardId(uuid::Uuid::from_u128(10));
        let other_scope_card_id = CardId(uuid::Uuid::from_u128(11));
        let attributed = InvocationKey::Invocation(invocation);

        assert!(scope_handle_held(
            attributed,
            Some(scope_card_id),
            invocation,
            scope_card_id
        ));
        assert!(
            !scope_handle_held(attributed, None, invocation, scope_card_id),
            "a scope that ended before the delivery retires the handle"
        );
        assert!(
            !scope_handle_held(
                attributed,
                Some(other_scope_card_id),
                invocation,
                scope_card_id
            ),
            "another bound scope card does not hold the handle"
        );
        assert!(
            !scope_handle_held(
                InvocationKey::Invocation(other_invocation),
                Some(scope_card_id),
                invocation,
                scope_card_id
            ),
            "a delivery that reads another invocation's entry, bound to the same card, retires \
             the handle"
        );
        assert!(!scope_handle_held(
            InvocationKey::AgentLevel,
            Some(scope_card_id),
            invocation,
            scope_card_id
        ));
    }
}

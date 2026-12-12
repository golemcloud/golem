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

use super::transfer::decode_recorded_value;
use super::{
    CallReplayOutcome, CardManagedByRuntimeDerived, CardResourcePattern, CardTransferData,
    CardVerb, CommitLevel, DurabilityHost, DurableCallSession, DurableFunctionType,
    DurableWorkerCtx, GolemPermissionsInstallDecision, GolemPermissionsInstallTransfer,
    GolemPermissionsSelfVersion, GolemPermissionsSelfWallet, HasWorker, HostRequestNoInput,
    HostResponsePermissionCardTransferComplete, HostResponsePermissionWallet,
    HostResponsePermissionWalletVersion, NotCancellable, PermissionCardEntry,
    PermissionCardHandleRep, PermissionCardResolver, ResolvedCall, Resource, ScopeCard, StoredCard,
    WorkerCtx, anyhow, decide_install, derive_error_to_permission_error, durable_now,
    ensure_card_permission, execute_source_card_transfer, instantiate_polymorphic_card_for_agent,
    load_card_transfer_request, permissions_types, permissions_wallet, record_card_decision,
    require_agent_install_target, resolve_permission_card_handle, serialize,
};
use crate::durable_host::attribution::with_import_access;
use crate::durable_host::authorization::context::{installed_child_card_id, transfer_id};
use crate::durable_host::call_coordinator::{
    active_agent_wallet_cards_snapshot_initiation, with_agent_authority_at_boundary_initiation,
};
use crate::durable_host::concurrent::initiation::{InitiationAccess, InlineInitiationAccess};
use crate::durable_host::concurrent::{
    AccessClaimOptions, AccessorContext, DeferredCallReplayOutcome, access_invocation_id,
};
use crate::durable_host::golem::v1x::retained_access;
use golem_common::model::AgentId;
use golem_common::model::oplog::OplogIndex;
use golem_service_base::error::worker_executor::WorkerExecutorError;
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

/// Pushes the handles of a `self-wallet` result. The lent scope card's handle belongs to
/// `invocation_key`, the invocation the import is attributed to. It is held for that invocation
/// only while the invocation is still bound to the card; otherwise the scope already ended, and
/// the handle is created retired, as the end of the scope would have retired it.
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
            let handle = ctx.table().push(PermissionCardHandleRep::new(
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
        let bound = ctx
            .state
            .authority()
            .bound_scope_card()
            .is_some_and(|bound| bound.scope_card_id == scope_card.scope_card_id);
        let root_card_ids = scope_card.root_card_ids.clone();
        let mut entry =
            PermissionCardEntry::from_scope(scope_card, invocation_key, Default::default());
        if !bound {
            entry.retire();
        }
        let handle = ctx.table().push(PermissionCardHandleRep::new(entry))?;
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
}

impl<Ctx: WorkerCtx> permissions_wallet::Host for DurableWorkerCtx<Ctx> {
    async fn install_card(
        &mut self,
        card: Resource<PermissionCardHandleRep>,
        target: permissions_types::Holder,
    ) -> anyhow::Result<Result<(), permissions_types::PermissionError>> {
        DurabilityHost::observe_function_call(self, "golem::permissions::wallet", "install-card");
        let result: anyhow::Result<Result<(), permissions_types::PermissionError>> = async {
            let target = match require_agent_install_target(target) {
                Ok(target) => target,
                Err(error) => return Ok(Err(error)),
            };
            let source_card = match resolve_permission_card_handle(self, &card)
                .await?
                .and_then(|card| card.into_persistent("install-card"))
            {
                Ok(card) => card,
                Err(error) => return Ok(Err(error)),
            };
            let target = match record_card_decision::<_, GolemPermissionsInstallDecision, _, _>(
                self,
                vec![source_card.card_id().0],
                async |ctx| decide_install(ctx, &source_card, target).await,
            )
            .await?
            {
                Ok(target) => target,
                Err(error) => return Ok(Err(error)),
            };

            let invocation_key = self
                .state
                .get_current_idempotency_key()
                .ok_or_else(|| anyhow!("permission-card transfer requires an active invocation"))?;
            let begun =
                DurableCallSession::<GolemPermissionsInstallTransfer, NotCancellable>::begin(
                    self,
                    DurableFunctionType::WriteLocal,
                )
                .await?;
            // The transfer derives from the call's own `Start` index, which live and replay
            // agree on.
            let created_at = match &source_card {
                StoredCard::Concrete(_) => None,
                StoredCard::Polymorphic(_) => Some(durable_now(self).await?),
            };
            let owned_agent_id = self.owned_agent_id.clone();
            let holder = target.holder.clone();
            let target_agent_id = target.agent_id;
            let transfer_at = move |operation_index: OplogIndex| {
                let (installed_card, installed_card_provenance) = match (&source_card, created_at) {
                    (StoredCard::Polymorphic(source), Some(created_at)) => (
                        StoredCard::Concrete(instantiate_polymorphic_card_for_agent(
                            source,
                            &holder,
                            installed_child_card_id(
                                &owned_agent_id,
                                &invocation_key,
                                operation_index,
                            ),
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
                    transfer_id: transfer_id(&owned_agent_id, &invocation_key, operation_index),
                    source_card,
                    installed_card,
                    installed_card_provenance,
                    target_agent_id,
                }
            };
            let mut transfer = None;
            let mut handle = match begun.resolve(self).await? {
                ResolvedCall::Live(begun) => {
                    let built = std::sync::Arc::new(std::sync::Mutex::new(None));
                    let slot = built.clone();
                    let handle = begun
                        .start_live_at_index(self, move |start_index| {
                            let transfer = transfer_at(start_index);
                            let request = transfer
                                .request()
                                .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
                            *slot.lock().unwrap() = Some(transfer);
                            Ok(request)
                        })
                        .await?;
                    transfer = built.lock().unwrap().take();
                    handle
                }
                ResolvedCall::Replay(handle) => handle,
            };
            if handle.is_live() {
                self.public_state
                    .worker()
                    .commit_oplog_and_update_state(CommitLevel::Always)
                    .await?;
            }
            let start_index = handle.start_index();

            if !handle.is_live() {
                match handle.replay(self).await? {
                    CallReplayOutcome::Replayed(response) => {
                        self.process_pending_replay_events().await?;
                        return Ok(response.result.map_err(derive_error_to_permission_error));
                    }
                    CallReplayOutcome::Incomplete(live) => {
                        handle = live;
                        transfer = Some(CardTransferData::from_request(
                            &self.state.owned_agent_id.agent_id,
                            start_index,
                            load_card_transfer_request(self, start_index).await?,
                        )?);
                    }
                }
            }

            let transfer = transfer.expect("a live transfer has its request");
            let result = match execute_source_card_transfer(self, &transfer, start_index).await {
                Ok(result) => result,
                Err(error) => {
                    handle.abandon_for_trap();
                    return Err(error);
                }
            };
            let response = handle
                .complete(self, HostResponsePermissionCardTransferComplete { result })
                .await?;
            Ok(response.result.map_err(derive_error_to_permission_error))
        }
        .await;
        self.drop_permission_card_handle(card);
        result
    }
}

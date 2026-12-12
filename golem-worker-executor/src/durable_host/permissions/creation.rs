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

use super::{
    CardId, CardManagedByRuntimeDerived, CardRevokeResult, CardState, DurableCallSession,
    DurableFunctionType, DurableWorkerCtx, HostPayloadPair, HostRequestPermissionCardDerive,
    HostResponsePermissionCardDerived, NotCancellable, OplogEntry, OplogIndex,
    PermissionCardDeriveError, RuntimeCardCreation, StoredCard, Timestamp, WorkerCtx,
    WorkerExecutorError, anyhow, derive_error_to_permission_error,
    permission_error_to_derive_error, permissions_types, serialize,
};
use crate::durable_host::IdempotencyKeyPosition;
use crate::durable_host::attribution::with_import_access;
use crate::durable_host::call_coordinator::{
    commit_wallet_entry_initiation, process_pending_replay_events_access,
    with_agent_authority_at_boundary_initiation,
};
use crate::durable_host::concurrent::initiation::InlineInitiationAccess;
use crate::durable_host::concurrent::{
    AccessClaimOptions, AccessorContext, CompletionDelivery, DeferredCallReplayOutcome,
    InvocationIdSource, continue_live_at_replay_tail_access,
};
use crate::services::card::CardService;
use golem_common::model::{InvocationId, OwnedAgentId};
use std::sync::Arc;
use wasmtime::component::{Accessor, HasSelf};

/// Decodes a permission card that the durable call whose `Start` is at `start_index` recorded in
/// the oplog of `agent_id`. A card that does not decode is corrupt history: the error is
/// `OplogFailed` for that agent and names the `Start` and the decoder reason.
pub(super) fn decode_recorded_card(
    agent_id: &golem_common::model::AgentId,
    start_index: OplogIndex,
    bytes: &[u8],
) -> anyhow::Result<StoredCard> {
    use crate::services::oplog::{OplogReadError, OplogReadSource, UnreadableOplog};

    golem_common::serialization::decode(bytes).map_err(|error| {
        anyhow::Error::from(WorkerExecutorError::from(UnreadableOplog::new(
            agent_id,
            OplogReadError::corruption(
                OplogReadSource::Other("permission card"),
                format!(
                    "failed to decode the recorded permission card of the durable call at oplog index {start_index}: {error}"
                ),
            ),
        )))
    })
}

/// After the card service refused a runtime card, names the first parent of the card that is no
/// longer live. The card service refuses a child of a revoked or expired parent on every attempt,
/// so that refusal is returned to the guest; any other refusal traps and is retried. A parent the
/// card service omits from its answer has no settled state yet, so the omission is a lookup
/// failure.
///
/// The card service reports an expired card as revoked, so `parent_expires_at`, the expiry of the
/// card's parent, tells the two apart.
pub(super) async fn refused_runtime_card_parent(
    card_service: &dyn CardService,
    card: &StoredCard,
    parent_expires_at: Option<jiff::Timestamp>,
) -> Result<Option<PermissionCardDeriveError>, WorkerExecutorError> {
    let parent_ids = card.parent_ids().to_vec();
    if parent_ids.is_empty() {
        return Ok(None);
    }
    let states = card_service.check_cards(parent_ids.clone()).await?;
    for parent_id in parent_ids {
        match states.get(&parent_id) {
            Some(CardState::Live(_)) => {}
            Some(CardState::Revoked) | Some(CardState::Unknown) => {
                return Ok(Some(
                    if parent_expires_at
                        .is_some_and(|expires_at| expires_at <= jiff::Timestamp::now())
                    {
                        PermissionCardDeriveError::CardExpired(format!(
                            "parent card {} is expired",
                            parent_id.0
                        ))
                    } else {
                        PermissionCardDeriveError::CardRevoked(format!(
                            "parent card {} is revoked",
                            parent_id.0
                        ))
                    },
                ));
            }
            None => {
                return Err(WorkerExecutorError::runtime(format!(
                    "the card service returned no state for parent card {parent_id}"
                )));
            }
        }
    }
    Ok(None)
}

/// Completes the call that creates a runtime card, from a Store task.
async fn complete_runtime_card_creation_access<U, Ctx, Pair>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    card_service: &Arc<dyn CardService>,
    mut handle: DurableCallSession<Pair, NotCancellable>,
    card: StoredCard,
    parent_expires_at: Option<jiff::Timestamp>,
    provenance: CardManagedByRuntimeDerived,
) -> anyhow::Result<(HostResponsePermissionCardDerived, CompletionDelivery)>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    Pair: HostPayloadPair<
            Req = HostRequestPermissionCardDerive,
            Resp = HostResponsePermissionCardDerived,
        >,
{
    let card_id = card.card_id();
    let result = match card_service
        .create_runtime_card(card.clone(), provenance)
        .await
    {
        Ok(RuntimeCardCreation::Created(created)) => {
            let created = *created;
            if created.card_id() != card_id {
                return Err(handle.trap(anyhow!(
                    "runtime permission-card creation returned {}, expected {card_id}",
                    created.card_id()
                )));
            }
            Ok(serialize(&created).map_err(|err| {
                handle.trap(anyhow!(
                    "failed to serialize runtime permission card {card_id}: {err}"
                ))
            })?)
        }
        // A card that an earlier attempt of this call created was revoked before the call
        // completed, for example by a repair that was refused. The card service never creates it
        // again, so the refusal is settled.
        Ok(RuntimeCardCreation::Revoked) => Err(PermissionCardDeriveError::CardRevoked(format!(
            "permission card {card_id} was revoked before its creation completed"
        ))),
        Err(error) => {
            match refused_runtime_card_parent(card_service.as_ref(), &card, parent_expires_at).await
            {
                Ok(Some(refusal)) => Err(refusal),
                Ok(None) => return Err(handle.trap(error)),
                Err(lookup_error) => {
                    return Err(handle.trap(anyhow!(
                        "{error}; checking the parents of permission card {card_id} also failed: {lookup_error}"
                    )));
                }
            }
        }
    };
    Ok(handle
        .complete_access_deferred(
            accessor,
            accessor.getter(),
            HostResponsePermissionCardDerived { result },
        )
        .await?)
}

/// Creates a runtime card in one durable call. An interrupted call is repaired only while
/// `repair_authorization` still permits the creation; otherwise the call completes with that
/// refusal, which the guest has not observed yet.
///
/// The import runs in a Store task. `invocation_key` is the invocation that the import is
/// attributed to, and `key_position` the position that the card's
/// id derives from, both read when the import was called. The creation call's guest completion
/// is returned for the caller to deliver.
#[allow(clippy::too_many_arguments)]
pub(super) async fn persist_runtime_card_access<U, Ctx, Pair, BuildCard, RepairAuthorization>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    call_invocation_id: InvocationIdSource,
    invocation_key: Option<InvocationId>,
    key_position: IdempotencyKeyPosition,
    derive_card_id: fn(&OwnedAgentId, &InvocationId, OplogIndex) -> CardId,
    build_card: BuildCard,
    parent_expires_at: Option<jiff::Timestamp>,
    repair_authorization: RepairAuthorization,
) -> anyhow::Result<(
    Result<StoredCard, permissions_types::PermissionError>,
    CompletionDelivery,
)>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    Pair: HostPayloadPair<
            Req = HostRequestPermissionCardDerive,
            Resp = HostResponsePermissionCardDerived,
        >,
    BuildCard: FnOnce(CardId) -> StoredCard + Send + 'static,
    RepairAuthorization: FnMut(&mut DurableWorkerCtx<Ctx>) -> Result<(), permissions_types::PermissionError>
        + Send
        + 'static,
{
    let invocation_key = invocation_key
        .ok_or_else(|| anyhow!("runtime permission-card creation requires an active invocation"))?;
    let (owned_agent_id, card_service, owner, replay_state, hook, parent) =
        with_import_access(accessor, |mut access| {
            let ctx = access.get();
            (
                ctx.owned_agent_id.clone(),
                ctx.state.card_service.clone(),
                ctx.state.owner_wallet.clone(),
                ctx.state.replay_state.clone(),
                ctx.replay_admission_hook(),
                ctx.entity_parent_start_index(),
            )
        });
    // The card derives from the call's own `Start` index, which live and replay agree on.
    let card_at = {
        let owned_agent_id = owned_agent_id.clone();
        move |start_index: OplogIndex| {
            let card_id = derive_card_id(
                &owned_agent_id,
                &invocation_key,
                key_position.index(start_index),
            );
            let provenance = CardManagedByRuntimeDerived {
                environment_id: owned_agent_id.environment_id,
                agent_id: owned_agent_id.agent_id,
                invocation_key,
                oplog_index: start_index,
            };
            (card_id, provenance, build_card(card_id))
        }
    };
    let built = Arc::new(std::sync::Mutex::new(None));
    let slot = built.clone();
    let card_at = Arc::new(std::sync::Mutex::new(Some(card_at)));
    let live_card_at = card_at.clone();
    // Runtime-card creation is byte-idempotent for its deterministic card ID. It therefore uses
    // the re-executable write class so a committed Start without an End can safely retry.
    let mut handle =
        DurableCallSession::<Pair, NotCancellable>::start_access_with_options_and_indexed_request(
            accessor,
            accessor.getter(),
            DurableFunctionType::WriteLocal,
            AccessClaimOptions {
                invocation_id: call_invocation_id,
                ..Default::default()
            },
            move |start_index| {
                let card_at = live_card_at
                    .lock()
                    .unwrap()
                    .take()
                    .expect("the runtime card is built once");
                let (card_id, provenance, card) = card_at(start_index);
                let request = HostRequestPermissionCardDerive {
                    card: serialize(&card).map_err(|err| {
                        WorkerExecutorError::runtime(format!(
                            "failed to serialize runtime permission card {card_id}: {err}"
                        ))
                    })?,
                    provenance: serialize(&provenance).map_err(|err| {
                        WorkerExecutorError::runtime(format!(
                            "failed to serialize provenance for permission card {card_id}: {err}"
                        ))
                    })?,
                };
                *slot.lock().unwrap() = Some((card_id, provenance, card));
                Ok(request)
            },
        )
        .await?;
    let start = handle.start_index();
    let was_live = handle.is_live();
    if !was_live {
        let card_at = card_at
            .lock()
            .unwrap()
            .take()
            .expect("a claimed Start builds the runtime card");
        *built.lock().unwrap() = Some(card_at(start));
    }
    let (card_id, provenance, card) = built
        .lock()
        .unwrap()
        .take()
        .expect("the runtime card is built from the claimed or appended Start");

    if !was_live {
        let request = handle
            .recorded_request_access(accessor, accessor.getter())
            .await
            .map_err(|error| handle.trap(error))?;
        let requested = decode_recorded_card(&owned_agent_id.agent_id, start, &request.card)
            .map_err(|error| handle.trap(error))?;
        if requested != card {
            return Err(handle.trap(anyhow!(
                "runtime-card request at {start} differs from the reconstructed card {card_id}"
            )));
        }
    }
    let ((response, delivery), executed_live) = if was_live {
        (
            complete_runtime_card_creation_access(
                accessor,
                &card_service,
                handle,
                card.clone(),
                parent_expires_at,
                provenance,
            )
            .await?,
            true,
        )
    } else {
        match handle
            .replay_access_deferred(accessor, accessor.getter())
            .await?
        {
            DeferredCallReplayOutcome::Replayed(response, delivery) => {
                ((response, delivery), false)
            }
            DeferredCallReplayOutcome::Incomplete(mut handle) => {
                let mut context = AccessorContext::new(accessor, accessor.getter());
                let authorized = match with_agent_authority_at_boundary_initiation(
                    &mut InlineInitiationAccess::new(&mut context),
                    repair_authorization,
                )
                .await
                {
                    Ok(authorized) => authorized,
                    Err(error) => return Err(handle.trap(error)),
                };
                let completed = match authorized {
                    Ok(()) => {
                        complete_runtime_card_creation_access(
                            accessor,
                            &card_service,
                            handle,
                            card.clone(),
                            parent_expires_at,
                            provenance,
                        )
                        .await?
                    }
                    Err(refusal) => {
                        // The interrupted attempt may have created the card before the crash. No
                        // holder receives it after this refusal, so it must not stay live.
                        match card_service.revoke_card(card_id).await {
                            Ok(CardRevokeResult::Revoked(_))
                            | Ok(CardRevokeResult::AlreadyRevoked(_)) => {}
                            Ok(CardRevokeResult::NotPermitted(error)) => {
                                return Err(handle.trap(anyhow!(
                                    "the card service refused to revoke the refused runtime permission card {card_id}: {error}"
                                )));
                            }
                            Err(error) => {
                                return Err(handle.trap(anyhow!(
                                    "failed to revoke the refused runtime permission card {card_id}: {error}"
                                )));
                            }
                        }
                        handle
                            .complete_access_deferred(
                                accessor,
                                accessor.getter(),
                                HostResponsePermissionCardDerived {
                                    result: Err(permission_error_to_derive_error(refusal)),
                                },
                            )
                            .await?
                    }
                };
                (completed, true)
            }
        }
    };

    delivery
        .continue_with(async {
            let created = match response.result {
                Ok(created) => created,
                Err(refusal) => return Ok(Err(derive_error_to_permission_error(refusal))),
            };
            let created = decode_recorded_card(&owned_agent_id.agent_id, start, &created)?;
            if created.card_id() != card_id {
                return Err(anyhow!(
                    "replayed runtime permission-card creation returned {}, expected {card_id}",
                    created.card_id()
                ));
            }
            if !executed_live {
                replay_state
                    .await_card_derivation(card_id, start, parent)
                    .await?;
                if let Some(hook) = &hook {
                    hook.before_runtime_card_audit_lookup(start).await;
                }
            }
            if !owner.recorded_derivation(start, parent, &created).await? {
                if !executed_live {
                    let replay_exhausted = replay_state.at_replay_tail();
                    let rejects = with_import_access(accessor, |mut access| {
                        access.get().rejects_live_continuation_at_replay_tail()
                    });
                    if !replay_exhausted || rejects {
                        return Err(anyhow!(
                            "replayed runtime permission-card creation {card_id} is missing its CardDerived audit event"
                        ));
                    }
                    if !continue_live_at_replay_tail_access(
                        accessor,
                        accessor.getter(),
                        replay_exhausted,
                        format!("repair of runtime-card audit for Start {start}"),
                    )
                    .await?
                    {
                        return Err(anyhow!(
                            "replay resumed before runtime-card audit repair for Start {start}"
                        ));
                    }
                }
                if !with_import_access(accessor, |mut access| access.get().state.is_live()) {
                    return Err(anyhow!(
                        "runtime-card audit repair for Start {start} did not acquire live continuation"
                    ));
                }
                let mut context = AccessorContext::new(accessor, accessor.getter());
                commit_wallet_entry_initiation(
                    &mut InlineInitiationAccess::new(&mut context),
                    OplogEntry::CardDerived {
                        timestamp: Timestamp::now_utc(),
                        entity_parent_start_index: parent,
                        card: Box::new(created.clone()),
                        wallet_generation: 0,
                        transfer_id: None,
                    },
                )
                .await?;
            }
            process_pending_replay_events_access(accessor, accessor.getter()).await?;
            if executed_live && let Some(hook) = &hook {
                hook.after_live_runtime_card_audit(start).await;
            }
            Ok(Ok(created))
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_service_base::error::worker_executor::OplogFailure;
    use test_r::test;

    #[test]
    fn an_undecodable_recorded_card_is_unreadable_at_its_call() {
        let agent_id = crate::test_agent_id("permission-card-unreadable");

        let error = decode_recorded_card(&agent_id, OplogIndex::from_u64(7), &[255, 7, 7])
            .expect_err("an undecodable card must fail");

        let Some(WorkerExecutorError::OplogFailed {
            agent_id: failed,
            failure: OplogFailure::Failed { details },
        }) = error.downcast_ref::<WorkerExecutorError>()
        else {
            panic!("expected an unreadable oplog, got {error:?}");
        };
        assert_eq!(*failed, agent_id);
        assert!(details.contains("oplog index 7:"), "{details}");
        assert!(
            details.contains("unknown serialization version: 255"),
            "{details}"
        );
    }
}

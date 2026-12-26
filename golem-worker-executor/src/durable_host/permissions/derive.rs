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

use super::decisions::record_card_decision_access;
use super::durable_now_access;
use super::grants::normalize_tool_grants_access;
use super::handles::{
    HandleCard, handle_card, invalid_handle_error, invalid_handle_permission_error,
    permission_card_snapshot_from_rep, resolve_permission_card_access, scope_card_operation_error,
    scope_card_snapshot_error,
};
use super::operation::OperationDelivery;
use super::{
    AccountEmail, AgentPermissionMonomorphizationContext, BTreeSet, Card, CardId,
    CardResourcePattern, CardVerb, DecidedScopeParent, DelegationCard, DelegationSurface,
    DerivedGrantSets, DurabilityHost, DurableWorkerCtx, EffectiveSurface,
    GolemPermissionsDeriveDecision, GolemPermissionsDeriveFromWalletDecision,
    GolemPermissionsDerivePersist, GolemPermissionsDeriveScopeDecision, PermissionCardEntry,
    PermissionCardHandleRep, PermissionPattern, PersistentDerivationSource, PolymorphicCard,
    PolymorphicPermissionPattern, Resource, ScopeCard, ScopeDerivationParent,
    SerializablePermissionError, StoredCard, Uuid, WalletDerivationParent, WorkerCtx,
    WorkerExecutorError, agent_delegation_surface_from_wallet, anyhow,
    caller_monomorphization_context, current_scope_owner, derive_expires_at,
    ensure_card_permission, ensure_card_permission_in_surface, monomorphize_card_for_agent,
    parse_polymorphic_permission_fields, permission_card_envelope, permission_error_from_algebra,
    permission_error_from_parse, permission_error_from_serializable,
    permission_error_to_serializable, permissions_derive, permissions_types,
    refuse_cut_off_scope_card, wallet_permission_error_from_algebra,
    worker_error_to_permission_error,
};
use crate::durable_host::IdempotencyKeyPosition;
use crate::durable_host::attribution::with_import_access;
use crate::durable_host::call_coordinator::with_agent_authority_at_boundary_initiation;
use crate::durable_host::concurrent::initiation::InlineInitiationAccess;
use crate::durable_host::concurrent::{AccessorContext, InvocationIdSource, access_invocation_id};
use crate::durable_host::execution_state::ScopeHandleReservation;
use crate::durable_host::golem::v1x::retained_access;
use crate::durable_host::permissions::creation::persist_runtime_card_access;
use golem_schema::schema::schema_value::PermissionCardValuePayload;
use wasmtime::component::{Accessor, HasSelf};

impl DerivedGrantSets {
    pub(super) fn envelope(
        &self,
    ) -> Result<golem_common::model::card::TemplateCardEnvelope, permissions_types::PermissionError>
    {
        permission_card_envelope(
            &self.lower_positive,
            &self.lower_negative,
            &self.upper_positive,
            &self.upper_negative,
        )
        .map_err(permissions_types::PermissionError::InvalidPattern)
    }

    /// Refuses grants with a filesystem path pattern that has more segments than a new permission
    /// card allows.
    pub(super) fn check_path_segment_limit(
        &self,
    ) -> Result<(), permissions_types::PermissionError> {
        [
            &self.lower_positive,
            &self.lower_negative,
            &self.upper_positive,
            &self.upper_negative,
        ]
        .into_iter()
        .flatten()
        .try_for_each(|pattern| pattern.check_path_segment_limit())
        .map_err(permission_error_from_parse)
    }

    pub(super) fn as_concrete(&self) -> Option<DerivedGrantSets<PermissionPattern>> {
        let convert = |grants: &[PolymorphicPermissionPattern]| {
            grants
                .iter()
                .map(PolymorphicPermissionPattern::as_concrete)
                .collect::<Option<Vec<_>>>()
        };
        Some(DerivedGrantSets {
            lower_positive: convert(&self.lower_positive)?,
            lower_negative: convert(&self.lower_negative)?,
            upper_positive: convert(&self.upper_positive)?,
            upper_negative: convert(&self.upper_negative)?,
        })
    }

    pub(super) fn into_card(
        self,
        card_id: CardId,
        parent_id: CardId,
        created_at: jiff::Timestamp,
        expires_at: Option<jiff::Timestamp>,
    ) -> StoredCard {
        match self.as_concrete() {
            Some(grants) => StoredCard::Concrete(Card {
                card_id,
                parent_ids: vec![parent_id],
                lower_positive: grants.lower_positive,
                lower_negative: grants.lower_negative,
                upper_positive: grants.upper_positive,
                upper_negative: grants.upper_negative,
                created_at,
                expires_at,
                system_card: false,
                managed_by: None,
            }),
            None => StoredCard::Polymorphic(PolymorphicCard {
                card_id,
                parent_ids: vec![parent_id],
                lower_positive: self.lower_positive,
                lower_negative: self.lower_negative,
                upper_positive: self.upper_positive,
                upper_negative: self.upper_negative,
                created_at,
                expires_at,
                system_card: false,
            }),
        }
    }
}

impl ScopeDerivationParent {
    pub(super) fn persistent(card: &Card) -> Self {
        Self {
            root_card_ids: vec![card.card_id],
            expires_at: card.expires_at,
            delegation: DelegationCard {
                source_card_id: Some(card.card_id),
                lower_positive: card.lower_positive.clone(),
                lower_negative: card.lower_negative.clone(),
                upper_positive: card.upper_positive.clone(),
                upper_negative: card.upper_negative.clone(),
            },
        }
    }

    pub(super) fn scope(card: &ScopeCard) -> Self {
        Self {
            root_card_ids: card.root_card_ids.clone(),
            expires_at: card.expires_at,
            delegation: DelegationCard {
                source_card_id: Some(card.scope_card_id),
                lower_positive: card.lower_positive.clone(),
                lower_negative: card.lower_negative.clone(),
                upper_positive: card.upper_positive.clone(),
                upper_negative: card.upper_negative.clone(),
            },
        }
    }
}

pub(super) fn derive_grant_sets(
    parent: &Card,
    lower_positive_to_retain: &[permissions_types::PatternGrant],
    lower_negative_to_add: &[permissions_types::PatternGrant],
    upper_positive_to_retain: &[permissions_types::PatternGrant],
    upper_negative_to_add: &[permissions_types::PatternGrant],
) -> Result<DerivedGrantSets, permissions_types::PermissionError> {
    let mut grants = parse_derived_grant_sets(
        lower_positive_to_retain,
        lower_negative_to_add,
        upper_positive_to_retain,
        upper_negative_to_add,
    )?;
    grants
        .lower_negative
        .splice(0..0, parent.lower_negative.iter().cloned().map(Into::into));
    grants
        .upper_negative
        .splice(0..0, parent.upper_negative.iter().cloned().map(Into::into));
    let envelope = grants.envelope()?;

    DelegationSurface::from_cards(std::slice::from_ref(parent))
        .validate_attenuation(
            &envelope.lower_positive,
            &envelope.lower_negative,
            &envelope.upper_positive,
            &envelope.upper_negative,
        )
        .map_err(permission_error_from_algebra)?;

    Ok(grants)
}

pub(super) fn parse_derived_grant_sets(
    lower_positive: &[permissions_types::PatternGrant],
    lower_negative: &[permissions_types::PatternGrant],
    upper_positive: &[permissions_types::PatternGrant],
    upper_negative: &[permissions_types::PatternGrant],
) -> Result<DerivedGrantSets, permissions_types::PermissionError> {
    let parse = |grants: &[permissions_types::PatternGrant]| {
        grants
            .iter()
            .map(|g| {
                parse_polymorphic_permission_fields(
                    &g.class,
                    &g.owner,
                    &g.recipient,
                    &g.verb,
                    &g.resource_id,
                )
                .map_err(permission_error_from_parse)
            })
            .collect::<Result<Vec<_>, _>>()
    };
    Ok(DerivedGrantSets {
        lower_positive: parse(lower_positive)?,
        lower_negative: parse(lower_negative)?,
        upper_positive: parse(upper_positive)?,
        upper_negative: parse(upper_negative)?,
    })
}

/// Refuses a request with a filesystem path pattern that has more segments than a new permission
/// card allows. A grant that does not parse is left to the code that parses the request later, so
/// that it gives the same error as before.
pub(super) fn check_requested_path_lengths(
    grant_sets: [&[permissions_types::PatternGrant]; 4],
) -> Result<(), permissions_types::PermissionError> {
    grant_sets
        .into_iter()
        .flatten()
        .filter_map(|g| {
            parse_polymorphic_permission_fields(
                &g.class,
                &g.owner,
                &g.recipient,
                &g.verb,
                &g.resource_id,
            )
            .ok()
        })
        .try_for_each(|pattern| pattern.check_path_segment_limit())
        .map_err(permission_error_from_parse)
}

pub(super) fn build_scope_card(
    scope_card_id: CardId,
    parents: &[ScopeDerivationParent],
    grants: DerivedGrantSets,
) -> Result<ScopeCard, permissions_types::PermissionError> {
    if parents.is_empty() {
        return Err(permissions_types::PermissionError::NotPermitted(
            "derive-scope requires at least one parent card".to_string(),
        ));
    }

    let grants = grants.as_concrete().ok_or_else(|| permissions_types::PermissionError::InvalidPattern(
        "derive-scope does not support slot-bearing requested grants; scope cards must be concrete".to_string()
    ))?;
    DelegationSurface {
        cards: parents
            .iter()
            .map(|parent| parent.delegation.clone())
            .collect(),
    }
    .validate_attenuation(
        &grants.lower_positive,
        &grants.lower_negative,
        &grants.upper_positive,
        &grants.upper_negative,
    )
    .map_err(permission_error_from_algebra)?;

    let root_card_ids = parents
        .iter()
        .flat_map(|parent| parent.root_card_ids.iter().copied())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    // A derived card never outlives its parent, so the earliest parent expiry is the earliest
    // expiry of every root.
    let expires_at = parents.iter().filter_map(|parent| parent.expires_at).min();

    Ok(ScopeCard {
        scope_card_id,
        root_card_ids,
        lower_positive: grants.lower_positive,
        lower_negative: grants.lower_negative,
        upper_positive: grants.upper_positive,
        upper_negative: grants.upper_negative,
        expires_at,
    })
}

pub(super) fn persistent_scope_parent_from_wallet(
    wallet: &[StoredCard],
    resolved: &StoredCard,
    context: &AgentPermissionMonomorphizationContext,
) -> Result<ScopeDerivationParent, permissions_types::PermissionError> {
    let card = wallet_parent_for_agent(wallet, resolved, context)?;
    Ok(ScopeDerivationParent::persistent(&card))
}

/// Resolves a persistent parent that must be in the caller's active wallet. Template cards are
/// resolved against the caller's holder identity.
pub(super) fn wallet_parent_for_agent(
    wallet: &[StoredCard],
    resolved: &StoredCard,
    context: &AgentPermissionMonomorphizationContext,
) -> Result<Card, permissions_types::PermissionError> {
    let Some(wallet_card) = wallet
        .iter()
        .find(|wallet_card| wallet_card.card_id() == resolved.card_id())
    else {
        return Err(permissions_types::PermissionError::NotPermitted(format!(
            "parent card {} is not in the active invocation wallet",
            resolved.card_id()
        )));
    };
    if wallet_card != resolved {
        return Err(permissions_types::PermissionError::NotPermitted(format!(
            "parent card {} does not match the active invocation wallet",
            resolved.card_id()
        )));
    }
    Ok(monomorphize_card_for_agent(wallet_card, context))
}

pub(super) fn select_wallet_derivation_parent(
    wallet: &[StoredCard],
    context: &golem_common::model::card::AgentPermissionMonomorphizationContext,
    grants: &DerivedGrantSets,
) -> Result<Card, permissions_types::PermissionError> {
    let surface = agent_delegation_surface_from_wallet(context, wallet);
    let envelope = grants.envelope()?;
    let parent_id = match surface
        .select_wallet_derivation_parent(
            &envelope.lower_positive,
            &envelope.lower_negative,
            &envelope.upper_positive,
            &envelope.upper_negative,
        )
        .map_err(wallet_permission_error_from_algebra)?
    {
        WalletDerivationParent::Single(parent_id) => parent_id,
        WalletDerivationParent::MultipleRequired => {
            return Err(
                permissions_types::PermissionError::WalletMultiSourceRequired(
                    "the requested child card requires more than one wallet source; derive from an explicit parent card instead"
                        .to_string(),
                ),
            );
        }
        WalletDerivationParent::NotPermitted => {
            return Err(permissions_types::PermissionError::NotPermitted(
                "no active wallet card permits the requested derivation".to_string(),
            ));
        }
    };

    let parent = wallet
        .iter()
        .find(|card| card.card_id() == parent_id)
        .expect("wallet derivation selector returned a card outside the wallet");
    Ok(monomorphize_card_for_agent(parent, context))
}

pub(super) fn ensure_persistent_derivation_repair_authority(
    surface: &EffectiveSurface,
    created_by_email: &AccountEmail,
    parent_id: CardId,
    source: PersistentDerivationSource,
    parent_is_current_wallet_card: bool,
) -> Result<(), permissions_types::PermissionError> {
    ensure_card_permission_in_surface(
        surface,
        created_by_email,
        CardVerb::Derive,
        CardResourcePattern::Any,
    )?;
    match source {
        PersistentDerivationSource::Wallet if !parent_is_current_wallet_card => {
            Err(permissions_types::PermissionError::NotPermitted(format!(
                "derive-from-wallet parent {parent_id} is no longer in the active wallet"
            )))
        }
        PersistentDerivationSource::ExplicitTemplateCard if !parent_is_current_wallet_card => {
            Err(permissions_types::PermissionError::NotPermitted(format!(
                "template parent {parent_id} is no longer in the active wallet"
            )))
        }
        _ => Ok(()),
    }?;
    Ok(())
}

/// What a derivation import captures in its first Store window, before its durable calls.
struct DerivationCall {
    call_invocation_id: InvocationIdSource,
    invocation_id: Option<golem_common::model::InvocationId>,
    invocation_key: Option<golem_common::model::InvocationId>,
    key_position: IdempotencyKeyPosition,
    context: Result<AgentPermissionMonomorphizationContext, permissions_types::PermissionError>,
}

impl DerivationCall {
    fn capture<Ctx: WorkerCtx>(
        ctx: &mut DurableWorkerCtx<Ctx>,
        call_invocation_id: InvocationIdSource,
    ) -> Self {
        let logical = ctx.state.take_logical_key_position();
        Self {
            call_invocation_id,
            invocation_id: ctx
                .attribution
                .resolve()
                .and_then(|key| key.invocation_id()),
            invocation_key: ctx.state.get_current_idempotency_key(),
            key_position: ctx.idempotency_key_position(logical),
            context: caller_monomorphization_context(ctx),
        }
    }
}

/// Derives a persistent card for a guest import that runs in a Store task: a `WallClockNow`
/// call, then the `persist-derived-card` call, which ends the operation unless the lifespan is
/// refused.
async fn derive_and_persist_card_access<U, Ctx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    call: &DerivationCall,
    delivery: &mut OperationDelivery,
    parent: &Card,
    grants: DerivedGrantSets,
    lifespan: Option<&permissions_types::Duration>,
    source: PersistentDerivationSource,
) -> anyhow::Result<Result<StoredCard, permissions_types::PermissionError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
{
    delivery.settle()?;
    let (now, now_delivery) = durable_now_access(accessor, call.call_invocation_id).await?;
    delivery.keep(now_delivery)?;
    let expires_at = match derive_expires_at(now, lifespan, parent.expires_at) {
        Ok(expires_at) => expires_at,
        Err(error) => return Ok(Err(error)),
    };
    let parent_id = parent.card_id;
    delivery.settle()?;
    let (created, persist_delivery) =
        persist_runtime_card_access::<_, _, GolemPermissionsDerivePersist, _, _>(
            accessor,
            call.call_invocation_id,
            call.invocation_key,
            call.key_position.clone(),
            crate::durable_host::authorization::context::derived_card_id,
            move |card_id| grants.into_card(card_id, parent_id, now, expires_at),
            parent.expires_at,
            move |ctx| {
                ensure_persistent_derivation_repair_authority(
                    ctx.state.authority().effective_surface(),
                    &ctx.state.created_by_email,
                    parent_id,
                    source,
                    ctx.agent_wallet_cards_snapshot()
                        .iter()
                        .any(|card| card.card_id() == parent_id),
                )
            },
        )
        .await?;
    delivery.keep(persist_delivery)?;
    Ok(created)
}

/// The guest handle of a persistent card that a derivation created.
fn push_persistent_card<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    created: StoredCard,
) -> anyhow::Result<permissions_types::PersistentCard> {
    let template = matches!(&created, StoredCard::Polymorphic(_));
    let handle = ctx.table().push(PermissionCardHandleRep::new(
        PermissionCardEntry::from_card(created),
    ))?;
    Ok(if template {
        permissions_types::PersistentCard::Template(handle)
    } else {
        permissions_types::PersistentCard::Concrete(handle)
    })
}

/// What a `derive-scope` import reads from one parent handle when it is called. A borrowed
/// handle is valid only while the import runs, and the retained task can outlive the import.
pub(super) enum ScopeParentHandle {
    Invalid(WorkerExecutorError),
    Scope {
        rep: u32,
        card: ScopeCard,
        owner_invocation_key: Option<golem_common::model::InvocationId>,
        lineage_of_child: BTreeSet<CardId>,
    },
    Persistent {
        snapshot: PermissionCardValuePayload,
        cached: Option<StoredCard>,
    },
}

impl ScopeParentHandle {
    pub(super) fn capture<Ctx: WorkerCtx>(
        ctx: &mut DurableWorkerCtx<Ctx>,
        handle: &Resource<PermissionCardHandleRep>,
    ) -> Self {
        let rep = match ctx.table().get(handle) {
            Ok(rep) => rep,
            Err(error) => return Self::Invalid(invalid_handle_error(error)),
        };
        match rep.downcast_ref::<PermissionCardEntry>() {
            Some(
                entry @ PermissionCardEntry::Scope {
                    card,
                    invocation_key,
                    ..
                },
            ) => Self::Scope {
                rep: handle.rep(),
                card: card.clone(),
                owner_invocation_key: *invocation_key,
                lineage_of_child: entry.scope_lineage_of_child(),
            },
            Some(PermissionCardEntry::Persistent { snapshot, card }) => Self::Persistent {
                snapshot: snapshot.clone(),
                cached: card.clone(),
            },
            None => match permission_card_snapshot_from_rep(rep) {
                Ok(snapshot) => Self::Persistent {
                    snapshot,
                    cached: None,
                },
                Err(error) => Self::Invalid(error),
            },
        }
    }

    pub(super) fn card_id(&self) -> Option<Uuid> {
        match self {
            Self::Invalid(_) => None,
            Self::Scope { card, .. } => Some(card.scope_card_id.0),
            Self::Persistent { snapshot, .. } => Some(snapshot.card_id),
        }
    }

    /// The root cards that a scope card derived from this parent depends on: the roots of a
    /// scope parent, or a persistent parent itself.
    fn root_card_ids(&self) -> Vec<CardId> {
        match self {
            Self::Invalid(_) => Vec::new(),
            Self::Scope { card, .. } => card.root_card_ids.clone(),
            Self::Persistent { snapshot, .. } => vec![CardId(snapshot.card_id)],
        }
    }

    pub(super) fn lineage_of_child(&self) -> BTreeSet<CardId> {
        match self {
            Self::Scope {
                lineage_of_child, ..
            } => lineage_of_child.clone(),
            Self::Invalid(_) | Self::Persistent { .. } => BTreeSet::new(),
        }
    }
}

/// Decides whether a `derive-scope` parent is usable in the invocation `invocation_key`, after
/// the scope card `cut_off` was hidden from the calling code.
pub(super) fn decide_scope_derivation_parent<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    wallet: &[StoredCard],
    parent: &ScopeParentHandle,
    invocation_key: &golem_common::model::InvocationId,
) -> DecidedScopeParent {
    match parent {
        ScopeParentHandle::Invalid(error) => DecidedScopeParent::Refused(
            permission_error_to_serializable(worker_error_to_permission_error(error.clone())),
        ),
        ScopeParentHandle::Scope {
            rep,
            card,
            owner_invocation_key,
            lineage_of_child,
        } => {
            let owner = current_scope_owner(ctx, *rep, card.scope_card_id, *owner_invocation_key);
            if owner.as_ref() != Some(invocation_key) {
                DecidedScopeParent::Refused(SerializablePermissionError::NotPermitted(
                    "scope-card parent is not valid in this invocation".to_string(),
                ))
            } else if let Err(error) = refuse_cut_off_scope_card(
                card.scope_card_id,
                lineage_of_child,
                ctx.state.authority().cut_off_scope_card(),
            ) {
                DecidedScopeParent::Refused(SerializablePermissionError::NotPermitted(error))
            } else {
                DecidedScopeParent::Scope(card.clone())
            }
        }
        ScopeParentHandle::Persistent { snapshot, .. } => DecidedScopeParent::Persistent(
            wallet
                .iter()
                .find(|card| card.card_id().0 == snapshot.card_id)
                .cloned(),
        ),
    }
}

/// Resolves the parents of a scope derivation in argument order from its recorded decision. A
/// persistent parent resolves its liveness in its own recorded `card-liveness` call and must
/// match the wallet copy that the decision saw.
async fn resolve_scope_derivation_parents_access<U, Ctx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    call: &DerivationCall,
    context: &AgentPermissionMonomorphizationContext,
    delivery: &mut OperationDelivery,
    handles: &[ScopeParentHandle],
    decided: Vec<DecidedScopeParent>,
) -> anyhow::Result<Result<Vec<ScopeDerivationParent>, permissions_types::PermissionError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
{
    if decided.len() != handles.len() {
        let last_replayed = with_import_access(accessor, |mut access| {
            access.get().state.replay_state.last_replayed_index()
        });
        return Err(WorkerExecutorError::unexpected_oplog_entry(
            last_replayed,
            format!("a derive-scope decision for {} parents", decided.len()),
            format!("a derive-scope decision for {} parents", handles.len()),
        )
        .into());
    }
    let mut parents = Vec::with_capacity(handles.len());
    for (handle, decided) in handles.iter().zip(decided) {
        match decided {
            DecidedScopeParent::Scope(card) => parents.push(ScopeDerivationParent::scope(&card)),
            DecidedScopeParent::Refused(error) => {
                return Ok(Err(permission_error_from_serializable(error)));
            }
            DecidedScopeParent::Persistent(wallet_card) => {
                let (snapshot, cached) = match handle {
                    ScopeParentHandle::Persistent { snapshot, cached } => {
                        (snapshot.clone(), cached.clone())
                    }
                    ScopeParentHandle::Scope { .. } => {
                        return Ok(Err(invalid_handle_permission_error(
                            scope_card_snapshot_error(),
                        )));
                    }
                    ScopeParentHandle::Invalid(error) => {
                        return Ok(Err(invalid_handle_permission_error(error.clone())));
                    }
                };
                delivery.settle()?;
                let (resolved, liveness_delivery) = resolve_permission_card_access(
                    accessor,
                    call.call_invocation_id,
                    snapshot,
                    cached,
                )
                .await?;
                delivery.keep(liveness_delivery)?;
                let resolved = match resolved {
                    Ok(resolved) => resolved,
                    Err(error) => return Ok(Err(error)),
                };
                match persistent_scope_parent_from_wallet(
                    wallet_card.as_slice(),
                    &resolved,
                    context,
                ) {
                    Ok(parent) => parents.push(parent),
                    Err(error) => return Ok(Err(error)),
                }
            }
        }
    }
    Ok(Ok(parents))
}

/// The guest handle of a scope card that `derive-scope` minted for the invocation
/// `invocation_key`. It is held only while the delivering code is still attributed to that open
/// invocation and the call's handle reservation still stands: no root of the card was revoked,
/// and the invocation's scope was not cleared or replaced, since the import was called.
/// Otherwise the guest receives it retired.
fn push_scope_card<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    card: ScopeCard,
    invocation_key: golem_common::model::InvocationId,
    lineage: BTreeSet<CardId>,
    reservation: Option<ScopeHandleReservation>,
) -> anyhow::Result<Resource<PermissionCardHandleRep>> {
    let held = ctx.state.attributed_to_open_invocation(invocation_key)
        && reservation.is_some_and(|reservation| {
            ctx.state
                .authority_mut()
                .take_scope_handle_reservation(reservation)
        });
    let root_card_ids = card.root_card_ids.clone();
    let mut entry = PermissionCardEntry::from_scope(card, invocation_key, lineage);
    if !held {
        entry.retire();
    }
    let handle = ctx.table().push(PermissionCardHandleRep::new(entry))?;
    if held {
        ctx.state
            .authority_mut()
            .hold_scope_handle(handle.rep(), root_card_ids);
    }
    Ok(handle)
}

impl<U: Send + 'static, Ctx: WorkerCtx> permissions_derive::HostWithStore<U>
    for HasSelf<DurableWorkerCtx<Ctx>>
{
    /// Normalizes tool grants in recorded `get-tool` calls, decides in a recorded call, resolves
    /// the parent's liveness, then creates the card. Every call settles without a guest
    /// observation except the one whose result ends the operation.
    async fn derive(
        accessor: &Accessor<U, Self>,
        parent: Resource<PermissionCardHandleRep>,
        mut lower_positive_to_retain: Vec<permissions_types::PatternGrant>,
        mut lower_negative_to_add: Vec<permissions_types::PatternGrant>,
        mut upper_positive_to_retain: Vec<permissions_types::PatternGrant>,
        mut upper_negative_to_add: Vec<permissions_types::PatternGrant>,
        lifespan: Option<permissions_types::Duration>,
    ) -> anyhow::Result<Result<permissions_types::PersistentCard, permissions_types::PermissionError>>
    {
        let call_invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (card, call) = with_import_access(accessor, |mut access| {
            let ctx = access.get();
            DurabilityHost::observe_function_call(ctx, "golem::permissions::derive", "derive");
            (
                handle_card(ctx, &parent),
                DerivationCall::capture(ctx, call_invocation_id),
            )
        });
        let (result, delivery) =
            retained_access(accessor, "permission-card derivation", move |accessor| {
                Box::pin(async move {
                    let mut delivery = OperationDelivery::default();
                    let outcome = async {
                        if let Err(error) = normalize_tool_grants_access(
                            accessor,
                            call.call_invocation_id,
                            &mut delivery,
                            [
                                &mut lower_positive_to_retain,
                                &mut lower_negative_to_add,
                                &mut upper_positive_to_retain,
                                &mut upper_negative_to_add,
                            ],
                        )
                        .await?
                        {
                            return anyhow::Ok(Err(error));
                        }
                        // The path limit is applied only inside the recorded decision, so a replay
                        // of an older call returns the recorded answer.
                        let path_limit = check_requested_path_lengths([
                            &lower_positive_to_retain,
                            &lower_negative_to_add,
                            &upper_positive_to_retain,
                            &upper_negative_to_add,
                        ]);
                        // A template parent must be in the caller's wallet, so the decision records the
                        // wallet's copy of the parent card.
                        let parent_card_id = card.as_ref().ok().map(HandleCard::card_id);
                        delivery.settle()?;
                        let (decided, decision_delivery) = record_card_decision_access::<
                            _,
                            _,
                            GolemPermissionsDeriveDecision,
                            Option<StoredCard>,
                            _,
                        >(
                            accessor,
                            call.call_invocation_id,
                            call.invocation_id,
                            parent_card_id.into_iter().collect(),
                            move |accessor| {
                                Box::pin(async move {
                                    let mut context =
                                        AccessorContext::new(accessor, accessor.getter());
                                    Ok(with_agent_authority_at_boundary_initiation(
                                        &mut InlineInitiationAccess::new(&mut context),
                                        move |ctx| {
                                            ensure_card_permission(
                                                ctx,
                                                CardVerb::Derive,
                                                CardResourcePattern::Any,
                                            )?;
                                            path_limit.clone()?;
                                            Ok(parent_card_id.and_then(|card_id| {
                                                ctx.agent_wallet_cards_snapshot()
                                                    .into_iter()
                                                    .find(|card| card.card_id().0 == card_id)
                                            }))
                                        },
                                    )
                                    .await?)
                                })
                            },
                        )
                        .await?;
                        delivery.keep(decision_delivery)?;
                        let wallet = match decided {
                            Ok(wallet_parent) => Vec::from_iter(wallet_parent),
                            Err(error) => return anyhow::Ok(Err(error)),
                        };
                        let context = match &call.context {
                            Ok(context) => context,
                            Err(error) => return anyhow::Ok(Err(error.clone())),
                        };
                        let (snapshot, cached) = match card {
                            Err(error) => {
                                return anyhow::Ok(Err(invalid_handle_permission_error(error)));
                            }
                            Ok(HandleCard::Scope(_)) => {
                                return anyhow::Ok(Err(scope_card_operation_error("derive")));
                            }
                            Ok(HandleCard::Persistent { snapshot, cached }) => (snapshot, cached),
                        };
                        delivery.settle()?;
                        let (resolved, liveness_delivery) = resolve_permission_card_access(
                            accessor,
                            call.call_invocation_id,
                            snapshot,
                            cached,
                        )
                        .await?;
                        delivery.keep(liveness_delivery)?;
                        let (parent, source) = match resolved {
                            Ok(StoredCard::Concrete(parent)) => {
                                (parent, PersistentDerivationSource::ExplicitCard)
                            }
                            Ok(template @ StoredCard::Polymorphic(_)) => {
                                match wallet_parent_for_agent(&wallet, &template, context) {
                                    Ok(parent) => {
                                        (parent, PersistentDerivationSource::ExplicitTemplateCard)
                                    }
                                    Err(error) => return anyhow::Ok(Err(error)),
                                }
                            }
                            Err(error) => return anyhow::Ok(Err(error)),
                        };
                        let grants = match derive_grant_sets(
                            &parent,
                            &lower_positive_to_retain,
                            &lower_negative_to_add,
                            &upper_positive_to_retain,
                            &upper_negative_to_add,
                        ) {
                            Ok(grants) => grants,
                            Err(error) => return anyhow::Ok(Err(error)),
                        };
                        let created = derive_and_persist_card_access(
                            accessor,
                            &call,
                            &mut delivery,
                            &parent,
                            grants,
                            lifespan.as_ref(),
                            source,
                        )
                        .await?;
                        anyhow::Ok(created)
                    }
                    .await;
                    delivery.finish(outcome)
                })
            })
            .await?;
        delivery
            .deliver(accessor, move |ctx| match result {
                Ok(created) => Ok(Ok(push_persistent_card(ctx, created)?)),
                Err(error) => Ok(Err(error)),
            })
            .await
    }

    /// Normalizes tool grants in recorded `get-tool` calls, selects the wallet parent in a
    /// recorded decision, then creates the card.
    async fn derive_from_wallet(
        accessor: &Accessor<U, Self>,
        mut lower_positive: Vec<permissions_types::PatternGrant>,
        mut lower_negative: Vec<permissions_types::PatternGrant>,
        mut upper_positive: Vec<permissions_types::PatternGrant>,
        mut upper_negative: Vec<permissions_types::PatternGrant>,
        lifespan: Option<permissions_types::Duration>,
    ) -> anyhow::Result<Result<permissions_types::PersistentCard, permissions_types::PermissionError>>
    {
        let call_invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let call = with_import_access(accessor, |mut access| {
            let ctx = access.get();
            DurabilityHost::observe_function_call(
                ctx,
                "golem::permissions::derive",
                "derive-from-wallet",
            );
            DerivationCall::capture(ctx, call_invocation_id)
        });
        let (result, delivery) = retained_access(
            accessor,
            "permission-card wallet derivation",
            move |accessor| {
                Box::pin(async move {
                    let mut delivery = OperationDelivery::default();
                    let outcome = async {
                        if let Err(error) = normalize_tool_grants_access(
                            accessor,
                            call.call_invocation_id,
                            &mut delivery,
                            [
                                &mut lower_positive,
                                &mut lower_negative,
                                &mut upper_positive,
                                &mut upper_negative,
                            ],
                        )
                        .await?
                        {
                            return anyhow::Ok(Err(error));
                        }
                        let grants = match parse_derived_grant_sets(
                            &lower_positive,
                            &lower_negative,
                            &upper_positive,
                            &upper_negative,
                        ) {
                            Ok(grants) => grants,
                            Err(error) => return anyhow::Ok(Err(error)),
                        };
                        let decision_grants = grants.clone();
                        delivery.settle()?;
                        let (decided, decision_delivery) = record_card_decision_access::<
                            _,
                            _,
                            GolemPermissionsDeriveFromWalletDecision,
                            Card,
                            _,
                        >(
                            accessor,
                            call.call_invocation_id,
                            call.invocation_id,
                            Vec::new(),
                            move |accessor| {
                                Box::pin(async move {
                                    let mut context =
                                        AccessorContext::new(accessor, accessor.getter());
                                    Ok(with_agent_authority_at_boundary_initiation(
                                        &mut InlineInitiationAccess::new(&mut context),
                                        move |ctx| {
                                            ensure_card_permission(
                                                ctx,
                                                CardVerb::Derive,
                                                CardResourcePattern::Any,
                                            )?;
                                            // Applied only inside the recorded decision, so a
                                            // replay of an older call returns the recorded answer.
                                            decision_grants.check_path_segment_limit()?;
                                            select_wallet_derivation_parent(
                                                &ctx.agent_wallet_cards_snapshot(),
                                                &caller_monomorphization_context(ctx)?,
                                                &decision_grants,
                                            )
                                        },
                                    )
                                    .await?)
                                })
                            },
                        )
                        .await?;
                        delivery.keep(decision_delivery)?;
                        let parent = match decided {
                            Ok(parent) => parent,
                            Err(error) => return anyhow::Ok(Err(error)),
                        };
                        let created = derive_and_persist_card_access(
                            accessor,
                            &call,
                            &mut delivery,
                            &parent,
                            grants,
                            lifespan.as_ref(),
                            PersistentDerivationSource::Wallet,
                        )
                        .await?;
                        anyhow::Ok(created)
                    }
                    .await;
                    delivery.finish(outcome)
                })
            },
        )
        .await?;
        delivery
            .deliver(accessor, move |ctx| match result {
                Ok(created) => Ok(Ok(push_persistent_card(ctx, created)?)),
                Err(error) => Ok(Err(error)),
            })
            .await
    }

    /// Normalizes tool grants in recorded `get-tool` calls, decides every parent in a recorded
    /// call, then resolves the liveness of each persistent parent. The scope card's mint ordinal
    /// is reserved when the import is called, so concurrent derivations of one invocation mint
    /// distinct cards.
    async fn derive_scope(
        accessor: &Accessor<U, Self>,
        parents: Vec<Resource<PermissionCardHandleRep>>,
        mut lower_positive: Vec<permissions_types::PatternGrant>,
        mut lower_negative: Vec<permissions_types::PatternGrant>,
        mut upper_positive: Vec<permissions_types::PatternGrant>,
        mut upper_negative: Vec<permissions_types::PatternGrant>,
    ) -> anyhow::Result<Result<Resource<PermissionCardHandleRep>, permissions_types::PermissionError>>
    {
        let call_invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (handles, call, ordinal, reservation) = with_import_access(accessor, |mut access| {
            let ctx = access.get();
            DurabilityHost::observe_function_call(
                ctx,
                "golem::permissions::derive",
                "derive-scope",
            );
            let handles = parents
                .iter()
                .map(|parent| ScopeParentHandle::capture(ctx, parent))
                .collect::<Vec<_>>();
            let ordinal = ctx.state.invocation_state().scope_card_mint_ordinal;
            let reserved = ordinal.checked_add(1).map(|next| {
                ctx.state.invocation_state_mut().scope_card_mint_ordinal = next;
                ordinal
            });
            let call = DerivationCall::capture(ctx, call_invocation_id);
            let reservation = call
                .invocation_key
                .filter(|key| ctx.state.attributed_to_open_invocation(*key))
                .map(|_| {
                    let root_card_ids = handles
                        .iter()
                        .flat_map(ScopeParentHandle::root_card_ids)
                        .collect();
                    ctx.state
                        .authority_mut()
                        .reserve_scope_handle(root_card_ids)
                });
            (handles, call, reserved, reservation)
        });
        let (result, delivery) = retained_access(
            accessor,
            "permission scope-card derivation",
            move |accessor| {
                Box::pin(async move {
                    let mut delivery = OperationDelivery::default();
                    let outcome = async {
                        if let Err(error) = normalize_tool_grants_access(
                            accessor,
                            call.call_invocation_id,
                            &mut delivery,
                            [
                                &mut lower_positive,
                                &mut lower_negative,
                                &mut upper_positive,
                                &mut upper_negative,
                            ],
                        )
                        .await?
                        {
                            return anyhow::Ok(Err(error));
                        }
                        // An unusable parent handle is refused by the decision below.
                        let lineage = handles
                            .iter()
                            .flat_map(ScopeParentHandle::lineage_of_child)
                            .collect::<BTreeSet<_>>();
                        let card_ids = handles
                            .iter()
                            .filter_map(ScopeParentHandle::card_id)
                            .collect();
                        let handles = std::sync::Arc::new(handles);
                        let decision_handles = handles.clone();
                        let invocation_key = call.invocation_key;
                        // The path limit is applied only inside the recorded decision, so a replay
                        // of an older call returns the recorded answer.
                        let path_limit = check_requested_path_lengths([
                            &lower_positive,
                            &lower_negative,
                            &upper_positive,
                            &upper_negative,
                        ]);
                        delivery.settle()?;
                        let (decided, decision_delivery) = record_card_decision_access::<
                            _,
                            _,
                            GolemPermissionsDeriveScopeDecision,
                            Vec<DecidedScopeParent>,
                            _,
                        >(
                            accessor,
                            call.call_invocation_id,
                            call.invocation_id,
                            card_ids,
                            move |accessor| {
                                Box::pin(async move {
                                    let mut context =
                                        AccessorContext::new(accessor, accessor.getter());
                                    Ok(with_agent_authority_at_boundary_initiation(
                                        &mut InlineInitiationAccess::new(&mut context),
                                        move |ctx| {
                                            ensure_card_permission(
                                                ctx,
                                                CardVerb::Derive,
                                                CardResourcePattern::Any,
                                            )?;
                                            let invocation_key = invocation_key.ok_or_else(|| {
                                            permissions_types::PermissionError::NotPermitted(
                                                "derive-scope requires an active invocation"
                                                    .to_string(),
                                            )
                                        })?;
                                            path_limit.clone()?;
                                            let wallet = ctx.agent_wallet_cards_snapshot();
                                            Ok(decision_handles
                                                .iter()
                                                .map(|parent| {
                                                    decide_scope_derivation_parent(
                                                        ctx,
                                                        &wallet,
                                                        parent,
                                                        &invocation_key,
                                                    )
                                                })
                                                .collect())
                                        },
                                    )
                                    .await?)
                                })
                            },
                        )
                        .await?;
                        delivery.keep(decision_delivery)?;
                        let decided = match decided {
                            Ok(decided) => decided,
                            Err(error) => return anyhow::Ok(Err(error)),
                        };
                        let invocation_key = invocation_key
                            .ok_or_else(|| anyhow!("derive-scope requires an active invocation"))?;
                        let context = match &call.context {
                            Ok(context) => context,
                            Err(error) => return anyhow::Ok(Err(error.clone())),
                        };
                        let parents = match resolve_scope_derivation_parents_access(
                            accessor,
                            &call,
                            context,
                            &mut delivery,
                            &handles,
                            decided,
                        )
                        .await?
                        {
                            Ok(parents) => parents,
                            Err(error) => return anyhow::Ok(Err(error)),
                        };
                        let card = (|| {
                            let grants = parse_derived_grant_sets(
                                &lower_positive,
                                &lower_negative,
                                &upper_positive,
                                &upper_negative,
                            )?;
                            let ordinal = ordinal.ok_or_else(|| {
                                permissions_types::PermissionError::NotPermitted(
                                    "scope-card mint ordinal exhausted".to_string(),
                                )
                            })?;
                            let scope_card_id = with_import_access(accessor, |mut access| {
                                access.get().derive_scope_card_id(&invocation_key, ordinal)
                            });
                            build_scope_card(scope_card_id, &parents, grants)
                        })();
                        anyhow::Ok(card.map(|card| (card, invocation_key, lineage)))
                    }
                    .await;
                    delivery.finish(outcome)
                })
            },
        )
        .await?;
        delivery
            .deliver(accessor, move |ctx| match result {
                Ok((card, invocation_key, lineage)) => Ok(Ok(push_scope_card(
                    ctx,
                    card,
                    invocation_key,
                    lineage,
                    reservation,
                )?)),
                Err(error) => Ok(Err(error)),
            })
            .await
    }
}

impl<Ctx: WorkerCtx> permissions_derive::Host for DurableWorkerCtx<Ctx> {}

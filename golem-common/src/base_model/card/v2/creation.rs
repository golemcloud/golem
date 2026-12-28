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

//! Creation cards. A creation card is not stored: the owner of the created entity keeps one
//! creation record per issuance with the entity, and the card is rebuilt from that record alone.

use super::containment::whole_milliseconds;
use super::{
    Bound, Card, CardId, Condition, CreationRecord, EntityRef, Grant, InvocationRef, Support,
};
use crate::base_model::Timestamp;
use crate::base_model::caller::Pair;

/// What the entity owner issues after it admitted the creation. The owner computes the final
/// grants and exceptions of the creation card and assigns the issuance number under its own
/// transaction; the library does neither.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreationIssuance {
    pub entity: EntityRef,
    pub issuance: u32,
    pub creator: Option<Pair>,
    pub creating_instance: Option<InvocationRef>,
    pub grants: Vec<Grant>,
    pub except: Vec<Grant>,
    /// Bounds added to the ones inherited from the admitting cards.
    pub bounds: Vec<Bound>,
    /// Conditions added to the ones inherited from the admitting cards.
    pub conditions: Vec<Condition>,
    /// A lifetime that becomes a time bound at issuance.
    pub expires_in: Option<std::time::Duration>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CreationError {
    #[error("an admitting card, or the token that presented it, is revoked or has ended")]
    SourceEnded,
    #[error("the creation card would keep an unresolved self bound")]
    UnresolvedSelfBound,
    #[error(
        "the confinement of the creation card does not fit its holder, or the admitting cards are confined to different invocations"
    )]
    IncompatibleConfinement,
    #[error(
        "a creation card cannot keep the session binding of a token that presented an admitting card"
    )]
    SessionBoundToken,
    #[error("the lifetime is out of range")]
    LifetimeOutOfRange,
    #[error("a source network condition lists no network")]
    EmptySourceNetworks,
    #[error(transparent)]
    Store(#[from] CreationStoreError),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CreationStoreError {
    #[error("the entity already has a creation record with this issuance")]
    DuplicateIssuance,
    #[error("the entity has no creation record with this issuance")]
    UnknownIssuance,
    #[error("a stored creation record is invalid: {0}")]
    InvalidRecord(String),
    #[error("the creation record store failed: {0}")]
    Storage(String),
}

impl CreationRecord {
    /// The record of one issuance, admitted by `grantors`: every admitting card that the
    /// evaluator returned. The record keeps every bound and condition of every grantor, the
    /// confinement that any of them has, and the token permission only where every grantor
    /// carries it. No grantor becomes an ancestor, so revoking a grantor does not revoke the
    /// creation card.
    ///
    /// A grantor presented through a token also gives the token's expiry as a time bound and
    /// its source networks as one more condition. A session-bound token is refused, because a
    /// card cannot keep a session. A confined record is refused when `creating_instance` names
    /// another invocation, whose invocation wallet refuses the card. A record that an agent
    /// invocation holds must be confined to that invocation, because the wallet of an agent
    /// invocation holds only the issued cards that are confined to it. The card of a creator
    /// without a creating instance enters no wallet, so it keeps the confinement, and only code
    /// running for that invocation can use it. Each time bound has whole milliseconds, the
    /// precision that the stores keep, so the stored record gives back the card that this call
    /// returns.
    ///
    /// An empty `grantors` is an issuance that needs no grant, such as creating one's own
    /// promise; it carries the token permission. Admission and the freshness of the grantors
    /// are the caller's: this call does not authorize.
    pub fn issue(
        request: CreationIssuance,
        grantors: &[Support<'_>],
        now: Timestamp,
    ) -> Result<Self, CreationError> {
        let mut bounds = Vec::new();
        let mut conditions = Vec::new();
        let mut confinement: Option<InvocationRef> = None;
        for support in grantors {
            let card = support.card;
            if card.revoked_at.is_some()
                || card
                    .bounds
                    .iter()
                    .any(|bound| matches!(bound, Bound::Time(end) if *end <= now))
            {
                return Err(CreationError::SourceEnded);
            }
            if let Some(confined) = &card.confinement {
                match &confinement {
                    None => confinement = Some(confined.clone()),
                    Some(kept) if kept == confined => {}
                    Some(_) => return Err(CreationError::IncompatibleConfinement),
                }
            }
            push_new(&mut bounds, card.bounds.iter().cloned());
            push_new(&mut conditions, card.conditions.iter().cloned());
            if let Some(token) = support.token {
                if token.revoked_at.is_some() || token.expires_at.is_some_and(|end| end <= now) {
                    return Err(CreationError::SourceEnded);
                }
                if token.session.is_some() {
                    return Err(CreationError::SessionBoundToken);
                }
                push_new(&mut bounds, token.expires_at.map(Bound::Time));
                if !token.source_networks.is_empty() {
                    push_new(
                        &mut conditions,
                        [Condition::SourceNetworks(token.source_networks.clone())],
                    );
                }
            }
        }
        if let Some(holder) = &request.creating_instance
            && confinement.as_ref() != Some(holder)
            && (confinement.is_some() || matches!(holder, InvocationRef::Agent { .. }))
        {
            return Err(CreationError::IncompatibleConfinement);
        }
        if request
            .conditions
            .contains(&Condition::SourceNetworks(Vec::new()))
        {
            return Err(CreationError::EmptySourceNetworks);
        }
        let relative = request
            .expires_in
            .map(|duration| {
                iso8601_timestamp::Duration::try_from(duration)
                    .ok()
                    .and_then(|duration| now.0.checked_add(duration))
                    .map(|end| Bound::Time(Timestamp(end)))
                    .ok_or(CreationError::LifetimeOutOfRange)
            })
            .transpose()?;
        push_new(&mut bounds, request.bounds.into_iter().chain(relative));
        push_new(&mut conditions, request.conditions);
        if bounds.contains(&Bound::SelfBound) {
            return Err(CreationError::UnresolvedSelfBound);
        }
        let mut rounded = Vec::new();
        push_new(
            &mut rounded,
            bounds.into_iter().map(|bound| match bound {
                Bound::Time(end) => Bound::Time(whole_milliseconds(end)),
                other => other,
            }),
        );
        Ok(Self {
            entity: request.entity,
            issuance: request.issuance,
            creator: request.creator,
            creating_instance: request.creating_instance,
            grants: request.grants,
            except: request.except,
            bounds: rounded,
            conditions,
            token_permission: grantors.iter().all(|support| support.card.token_permission),
            confinement,
            revoked_at: None,
        })
    }

    /// The creation card of this issuance, from the record alone.
    pub fn card(&self) -> Card {
        Card {
            id: CardId::Creation {
                entity: self.entity.clone(),
                issuance: self.issuance,
            },
            ancestors: Vec::new(),
            grants: self.grants.clone(),
            except: self.except.clone(),
            conditions: self.conditions.clone(),
            bounds: self.bounds.clone(),
            token_permission: self.token_permission,
            confinement: self.confinement.clone(),
            revoked_at: self.revoked_at,
        }
    }
}

/// The creation records of one entity owner, keyed by the entity and the issuance number. The
/// owner keeps them with the entity, and an owner that writes in a transaction gives each
/// issuance a store scoped to that transaction, so the record commits with the entity.
#[async_trait::async_trait]
pub trait CreationRecordStore: Send + Sync {
    /// Stores a new issuance. An existing record with the same entity and issuance is never
    /// replaced, not even by an equal one: the insert fails with
    /// [`CreationStoreError::DuplicateIssuance`].
    async fn insert(&self, record: &CreationRecord) -> Result<(), CreationStoreError>;

    /// The record of the issuance, or `None` when the entity has no such issuance. A store
    /// whose key leaves out the owner fingerprint, such as the invocation store keyed by
    /// `EntityInvocationId`, can find a valid record of another lifetime of the owner, with the
    /// same entity and start index. That record is not of this entity, so `get` gives `None`
    /// for it. Any other stored record that names another entity or issuance is
    /// [`CreationStoreError::InvalidRecord`].
    async fn get(
        &self,
        entity: &EntityRef,
        issuance: u32,
    ) -> Result<Option<CreationRecord>, CreationStoreError>;

    /// Every record of the entity, the revoked ones included. A record of another lifetime of
    /// the owner is left out, as in `get`. Any other stored record that names another entity is
    /// [`CreationStoreError::InvalidRecord`].
    async fn for_entity(
        &self,
        entity: &EntityRef,
    ) -> Result<Vec<CreationRecord>, CreationStoreError>;

    /// Writes the tombstone of one issuance. Returns `true` when this call wrote it and `false`
    /// when the issuance was already revoked, whose first time stays. An issuance that the
    /// entity does not have is [`CreationStoreError::UnknownIssuance`].
    async fn revoke(
        &self,
        entity: &EntityRef,
        issuance: u32,
        at: Timestamp,
    ) -> Result<bool, CreationStoreError>;
}

/// Issues the creation card: builds the record, stores it, and returns the card only after the
/// store accepted the record. It makes no token and changes no wallet. With a store scoped to a
/// transaction, the call returns before the commit, so the owner gives out the card, or a token
/// for it, only after the commit.
pub async fn issue_creation_card(
    store: &dyn CreationRecordStore,
    request: CreationIssuance,
    grantors: &[Support<'_>],
    now: Timestamp,
) -> Result<Card, CreationError> {
    let record = CreationRecord::issue(request, grantors, now)?;
    store.insert(&record).await?;
    Ok(record.card())
}

fn push_new<T: PartialEq>(into: &mut Vec<T>, items: impl IntoIterator<Item = T>) {
    for item in items {
        if !into.contains(&item) {
            into.push(item);
        }
    }
}

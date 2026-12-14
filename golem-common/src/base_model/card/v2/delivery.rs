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

use super::{Bound, Card, CardId, CardIdError, InvocationRef};
use crate::base_model::caller::Pair;
use crate::base_model::{AgentFingerprint, Timestamp};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::{Display, Formatter};
use std::str::FromStr;

const REFERENCE_PREFIX: &str = "card-reference:";

/// Names a card by its ID without presenting it. Nothing converts a reference into a card value
/// or a handle.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CardReference {
    card_id: CardId,
}

impl CardReference {
    pub fn new(card_id: CardId) -> Self {
        Self { card_id }
    }

    pub fn card_id(&self) -> &CardId {
        &self.card_id
    }
}

impl Display for CardReference {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{REFERENCE_PREFIX}{}", self.card_id)
    }
}

impl FromStr for CardReference {
    type Err = CardReferenceError;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let card_id = text
            .strip_prefix(REFERENCE_PREFIX)
            .ok_or(CardReferenceError::Prefix)?
            .parse()?;
        Ok(Self { card_id })
    }
}

text_codec!(CardReference);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CardReferenceError {
    #[error("missing 'card-reference:' prefix")]
    Prefix,
    #[error(transparent)]
    CardId(#[from] CardIdError),
}

/// The principal that a delivery reaches. A fork is a new pair, and an agent created again with
/// the same ID has another fingerprint, so neither is the receiver of an earlier delivery.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct Receiver {
    pub pair: Pair,
    pub fingerprint: Option<AgentFingerprint>,
}

/// How a card value reached its receiver: in a call input, as the child of a card attached to
/// a call, or in a result or stream item to the immediate caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum DeliveryVia {
    Input,
    Attached,
    Result,
}

/// One recorded delivery of a card value to its receiver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct Delivery {
    card_id: CardId,
    receiver: Receiver,
    via: DeliveryVia,
    confinement: Option<InvocationRef>,
    expires_at: Option<Timestamp>,
    invocation_bounds: Vec<InvocationRef>,
}

impl Delivery {
    /// Takes the confinement and the bounds that pruning reads from the delivered card itself,
    /// so a delivery never carries facts that its card does not.
    pub fn of(card: &Card, receiver: Receiver, via: DeliveryVia) -> Self {
        let expires_at = card
            .bounds
            .iter()
            .filter_map(|bound| match bound {
                Bound::Time(at) => Some(*at),
                _ => None,
            })
            .min()
            .map(floor_millis);
        let invocation_bounds = card
            .bounds
            .iter()
            .filter_map(|bound| match bound {
                Bound::Invocation(invocation) => Some(invocation.clone()),
                _ => None,
            })
            .collect();
        Self {
            card_id: card.id.clone(),
            receiver,
            via,
            confinement: card.confinement.clone(),
            expires_at,
            invocation_bounds,
        }
    }

    pub fn card_id(&self) -> &CardId {
        &self.card_id
    }

    pub fn receiver(&self) -> &Receiver {
        &self.receiver
    }

    pub fn via(&self) -> DeliveryVia {
        self.via
    }

    pub fn confinement(&self) -> Option<&InvocationRef> {
        self.confinement.as_ref()
    }

    fn invocations(&self) -> impl Iterator<Item = &InvocationRef> {
        self.confinement.iter().chain(&self.invocation_bounds)
    }

    /// Compares whole milliseconds, rounded down. `Delivery::of` stores the expiry in whole
    /// milliseconds, which the binary and JSON snapshots both keep exactly, so a set loaded from
    /// either snapshot prunes the same deliveries as the live set.
    fn expired_before(&self, at: Timestamp) -> bool {
        matches!(self.expires_at, Some(expires_at) if whole_millis(expires_at) < whole_millis(at))
    }
}

fn whole_millis(timestamp: Timestamp) -> i128 {
    timestamp
        .0
        .duration_since(iso8601_timestamp::Timestamp::UNIX_EPOCH)
        .whole_nanoseconds()
        .div_euclid(1_000_000)
}

/// Rounds down to a whole millisecond, also before 1970.
fn floor_millis(timestamp: Timestamp) -> Timestamp {
    let nanos = timestamp
        .0
        .duration_since(iso8601_timestamp::Timestamp::UNIX_EPOCH)
        .whole_nanoseconds()
        .rem_euclid(1_000_000) as i64;
    timestamp
        .0
        .checked_sub(iso8601_timestamp::Duration::nanoseconds(nanos))
        .map_or(timestamp, Timestamp)
}

/// A fact in the receiver's own oplog that changes its delivered-card set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryEvent {
    Delivered(Box<Delivery>),
    /// The final outcome of an invocation: its result, failure, or cancellation.
    InvocationFinished(InvocationRef),
    /// A snapshot, with the time that the oplog records for it.
    Snapshot {
        at: Timestamp,
    },
}

/// The cards delivered to one receiver, folded from that receiver's oplog. Only recorded facts
/// remove a delivery: a time bound that ended before a snapshot, or the final outcome of the
/// invocation that the card is confined or bound to. A revocation or the deletion of another
/// agent removes nothing; every use of such a card fails its own check.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "DeliveredCardsRecord", into = "DeliveredCardsRecord")]
pub struct DeliveredCards {
    receiver: Receiver,
    /// Each delivered card, with the sequence number of its first delivery.
    deliveries: HashMap<CardId, (u64, Delivery)>,
    /// The card IDs in the order of their first delivery, so a snapshot keeps a fixed order.
    order: BTreeMap<u64, CardId>,
    /// The cards whose delivery names each invocation, as confinement or bound, so a final
    /// outcome removes only those cards. Rebuilt from the deliveries, never stored.
    by_invocation: HashMap<InvocationRef, HashSet<CardId>>,
    next: u64,
}

impl DeliveredCards {
    pub fn new(receiver: Receiver) -> Self {
        Self {
            receiver,
            deliveries: HashMap::new(),
            order: BTreeMap::new(),
            by_invocation: HashMap::new(),
            next: 0,
        }
    }

    pub fn fold(receiver: Receiver, events: impl IntoIterator<Item = DeliveryEvent>) -> Self {
        let mut cards = Self::new(receiver);
        for event in events {
            cards.apply(event);
        }
        cards
    }

    pub fn receiver(&self) -> &Receiver {
        &self.receiver
    }

    /// The deliveries in the order of the first delivery of each card.
    pub fn deliveries(&self) -> impl Iterator<Item = &Delivery> {
        self.order
            .values()
            .filter_map(|card_id| self.deliveries.get(card_id))
            .map(|(_, delivery)| delivery)
    }

    pub fn len(&self) -> usize {
        self.deliveries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.deliveries.is_empty()
    }

    pub fn contains(&self, card_id: &CardId) -> bool {
        self.deliveries.contains_key(card_id)
    }

    /// A delivery to another receiver, such as the source of a fork, adds nothing. A later
    /// delivery of a card replaces its record in place, because a redeploy can change the bounds
    /// of a declared card and keep its ID.
    pub fn apply(&mut self, event: DeliveryEvent) {
        match event {
            DeliveryEvent::Delivered(delivery) => {
                if delivery.receiver == self.receiver {
                    self.insert(*delivery);
                }
            }
            DeliveryEvent::InvocationFinished(invocation) => {
                for card_id in self.by_invocation.remove(&invocation).unwrap_or_default() {
                    self.remove(&card_id);
                }
            }
            DeliveryEvent::Snapshot { at } => {
                let expired: Vec<CardId> = self
                    .deliveries
                    .iter()
                    .filter(|(_, (_, delivery))| delivery.expired_before(at))
                    .map(|(card_id, _)| card_id.clone())
                    .collect();
                for card_id in expired {
                    self.remove(&card_id);
                }
            }
        }
    }

    /// The one entry point for the fold and the decoder. It rounds the expiry down to a whole
    /// millisecond, so the binary and JSON snapshots keep it exactly, also for a delivery that
    /// was decoded on its own.
    fn insert(&mut self, mut delivery: Delivery) {
        delivery.expires_at = delivery.expires_at.map(floor_millis);
        let card_id = delivery.card_id.clone();
        let sequence = match self.deliveries.remove(&card_id) {
            Some((sequence, replaced)) => {
                unindex(&mut self.by_invocation, &replaced);
                sequence
            }
            None => {
                let sequence = self.next;
                self.next += 1;
                self.order.insert(sequence, card_id.clone());
                sequence
            }
        };
        index(&mut self.by_invocation, &delivery);
        self.deliveries.insert(card_id, (sequence, delivery));
    }

    fn remove(&mut self, card_id: &CardId) {
        if let Some((sequence, delivery)) = self.deliveries.remove(card_id) {
            self.order.remove(&sequence);
            unindex(&mut self.by_invocation, &delivery);
        }
    }

    /// Decides whether a card value becomes a live handle for the running principal. `held` is
    /// the card that a wallet of the running principal holds, if any; a held card with another
    /// ID counts as not held. Without a held card, this set must belong to the running principal
    /// and name the card. Either way, a confined card must be confined to the invocation that
    /// the host attributes the call to.
    pub fn admit(
        &self,
        running: &Receiver,
        card_id: &CardId,
        attributed: Option<&InvocationRef>,
        held: Option<&Card>,
    ) -> Result<(), HandleRefusal> {
        let confinement = match held.filter(|card| card.id == *card_id) {
            Some(card) => card.confinement.as_ref(),
            None => {
                if *running != self.receiver {
                    return Err(HandleRefusal::NotHeldOrDelivered);
                }
                self.deliveries
                    .get(card_id)
                    .ok_or(HandleRefusal::NotHeldOrDelivered)?
                    .1
                    .confinement
                    .as_ref()
            }
        };
        match confinement {
            Some(confinement) if Some(confinement) != attributed => {
                Err(HandleRefusal::WrongInvocation)
            }
            _ => Ok(()),
        }
    }
}

/// Two sets are equal when they have the same receiver and the same deliveries in the same
/// order. The sequence numbers are not compared: a decoded set numbers its deliveries again.
impl PartialEq for DeliveredCards {
    fn eq(&self, other: &Self) -> bool {
        self.receiver == other.receiver && self.deliveries().eq(other.deliveries())
    }
}

impl Eq for DeliveredCards {}

fn index(by_invocation: &mut HashMap<InvocationRef, HashSet<CardId>>, delivery: &Delivery) {
    for invocation in delivery.invocations() {
        by_invocation
            .entry(invocation.clone())
            .or_default()
            .insert(delivery.card_id.clone());
    }
}

fn unindex(by_invocation: &mut HashMap<InvocationRef, HashSet<CardId>>, delivery: &Delivery) {
    for invocation in delivery.invocations() {
        if let Some(card_ids) = by_invocation.get_mut(invocation) {
            card_ids.remove(&delivery.card_id);
            if card_ids.is_empty() {
                by_invocation.remove(invocation);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum HandleRefusal {
    #[error("the card is neither held by nor delivered to this principal")]
    NotHeldOrDelivered,
    #[error("the card is confined to another invocation")]
    WrongInvocation,
}

#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
struct DeliveredCardsRecord {
    receiver: Receiver,
    deliveries: Vec<Delivery>,
}

impl TryFrom<DeliveredCardsRecord> for DeliveredCards {
    type Error = DeliveredCardsError;

    fn try_from(record: DeliveredCardsRecord) -> Result<Self, Self::Error> {
        let mut cards = Self::new(record.receiver);
        for delivery in record.deliveries {
            if delivery.receiver != cards.receiver {
                return Err(DeliveredCardsError::Receiver);
            }
            if cards.contains(&delivery.card_id) {
                return Err(DeliveredCardsError::Duplicate);
            }
            cards.insert(delivery);
        }
        Ok(cards)
    }
}

impl From<DeliveredCards> for DeliveredCardsRecord {
    fn from(cards: DeliveredCards) -> Self {
        let mut deliveries = cards.deliveries;
        Self {
            receiver: cards.receiver,
            deliveries: cards
                .order
                .into_values()
                .filter_map(|card_id| deliveries.remove(&card_id))
                .map(|(_, delivery)| delivery)
                .collect(),
        }
    }
}

#[cfg(feature = "full")]
impl desert_rust::BinarySerializer for DeliveredCards {
    fn serialize<O: desert_rust::BinaryOutput>(
        &self,
        context: &mut desert_rust::SerializationContext<O>,
    ) -> desert_rust::Result<()> {
        desert_rust::BinarySerializer::serialize(&DeliveredCardsRecord::from(self.clone()), context)
    }
}

#[cfg(feature = "full")]
impl desert_rust::BinaryDeserializer for DeliveredCards {
    fn deserialize(
        context: &mut desert_rust::DeserializationContext<'_>,
    ) -> desert_rust::Result<Self> {
        let record: DeliveredCardsRecord = desert_rust::BinaryDeserializer::deserialize(context)?;
        Self::try_from(record)
            .map_err(|error| desert_rust::Error::DeserializationFailure(error.to_string()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeliveredCardsError {
    #[error("a delivery names another receiver than its set")]
    Receiver,
    #[error("a card is delivered more than once in one set")]
    Duplicate,
}

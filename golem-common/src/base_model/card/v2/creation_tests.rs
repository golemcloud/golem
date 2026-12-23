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

use super::*;
use crate::base_model::authority::{CardTokenId, EntityIdText, SessionRef};
use crate::base_model::caller::Pair;
use crate::base_model::entity::{AgentEntity, EntityInvocationRef};
use crate::base_model::environment::EnvironmentId;
use crate::base_model::{AgentFingerprint, AgentId, InvocationId, OplogIndex, Timestamp};
use std::sync::Mutex;
use std::time::Duration;
use test_r::test;
use uuid::Uuid;

/// An entity owner's records, kept in memory.
#[derive(Default)]
struct MemoryStore {
    records: Mutex<Vec<CreationRecord>>,
    unavailable: bool,
}

impl MemoryStore {
    fn records(&self) -> Vec<CreationRecord> {
        self.records.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl CreationRecordStore for MemoryStore {
    async fn insert(&self, record: &CreationRecord) -> Result<(), CreationStoreError> {
        if self.unavailable {
            return Err(CreationStoreError::Storage("unavailable".into()));
        }
        let mut records = self.records.lock().unwrap();
        if records
            .iter()
            .any(|kept| kept.entity == record.entity && kept.issuance == record.issuance)
        {
            return Err(CreationStoreError::DuplicateIssuance);
        }
        records.push(record.clone());
        Ok(())
    }

    async fn get(
        &self,
        entity: &EntityRef,
        issuance: u32,
    ) -> Result<Option<CreationRecord>, CreationStoreError> {
        Ok(self
            .records()
            .into_iter()
            .find(|record| record.entity == *entity && record.issuance == issuance))
    }

    async fn for_entity(
        &self,
        entity: &EntityRef,
    ) -> Result<Vec<CreationRecord>, CreationStoreError> {
        Ok(self
            .records()
            .into_iter()
            .filter(|record| record.entity == *entity)
            .collect())
    }

    async fn revoke(
        &self,
        entity: &EntityRef,
        issuance: u32,
        at: Timestamp,
    ) -> Result<bool, CreationStoreError> {
        let mut records = self.records.lock().unwrap();
        let record = records
            .iter_mut()
            .find(|record| record.entity == *entity && record.issuance == issuance)
            .ok_or(CreationStoreError::UnknownIssuance)?;
        if record.revoked_at.is_some() {
            return Ok(false);
        }
        record.revoked_at = Some(at);
        Ok(true)
    }
}

fn at(text: &str) -> Timestamp {
    text.parse().unwrap()
}

fn now() -> Timestamp {
    at("2026-12-16T10:00:00Z")
}

fn agent() -> AgentId {
    AgentId::from_parts(7, 19)
}

fn invoke(method: &str) -> Grant {
    format!("agent({}) @ * : invoke : {method}", agent())
        .parse()
        .unwrap()
}

fn networks(text: &str) -> Condition {
    Condition::SourceNetworks(vec![text.parse().unwrap()])
}

fn promise() -> EntityRef {
    EntityRef::Promise(EntityIdText("promise-7".into()))
}

fn agent_invocation(id: u128) -> InvocationRef {
    InvocationRef::Agent {
        agent_id: agent(),
        fingerprint: AgentFingerprint(Uuid::from_u128(37)),
        invocation_id: InvocationId(Uuid::from_u128(id)),
    }
}

fn hosted_tool_invocation(start: u64) -> InvocationRef {
    InvocationRef::Entity(
        EntityInvocationRef::new(
            EnvironmentId(Uuid::from_u128(11)),
            agent(),
            AgentFingerprint(Uuid::from_u128(37)),
            AgentEntity::Tool("search".try_into().unwrap()),
            OplogIndex::from_u64(start),
        )
        .unwrap(),
    )
}

fn source(n: u128, bounds: Vec<Bound>, conditions: Vec<Condition>, token: bool) -> Card {
    Card {
        id: CardId::Stored(Uuid::from_u128(n)),
        ancestors: vec![CardId::Stored(Uuid::from_u128(n + 100))],
        grants: vec![],
        except: vec![],
        conditions,
        bounds,
        token_permission: token,
        confinement: None,
        revoked_at: None,
    }
}

fn token_for(card: &Card) -> Token {
    Token {
        id: CardTokenId(Uuid::from_u128(0x70c0)),
        value_hash: [0; 32],
        card: card.id.clone(),
        maker: None,
        expires_at: None,
        source_networks: vec![],
        session: None,
        revoked_at: None,
    }
}

fn supports(cards: &[Card]) -> Vec<Support<'_>> {
    cards
        .iter()
        .map(|card| Support { card, token: None })
        .collect()
}

fn request(issuance: u32, methods: &[&str]) -> CreationIssuance {
    CreationIssuance {
        entity: promise(),
        issuance,
        creator: Some(Pair::new("golem", "alice")),
        creating_instance: None,
        grants: methods.iter().map(|method| invoke(method)).collect(),
        except: vec![],
        bounds: vec![],
        conditions: vec![],
        expires_in: None,
    }
}

#[test]
async fn two_issuances_revoke_independently() {
    let store = MemoryStore::default();
    let first = issue_creation_card(&store, request(1, &["summary"]), &[], now())
        .await
        .unwrap();
    let mut second_request = request(2, &["chart"]);
    second_request.creator = Some(Pair::new("golem", "bob"));
    let second = issue_creation_card(&store, second_request, &[], now())
        .await
        .unwrap();
    assert_ne!(first.id, second.id);

    let revoked_at = at("2026-12-16T11:00:00Z");
    assert!(store.revoke(&promise(), 1, revoked_at).await.unwrap());
    assert!(
        !store
            .revoke(&promise(), 1, at("2026-12-16T12:00:00Z"))
            .await
            .unwrap()
    );

    let first_record = store.get(&promise(), 1).await.unwrap().unwrap();
    assert_eq!(first_record.revoked_at, Some(revoked_at));
    assert_eq!(first_record.card().revoked_at, Some(revoked_at));
    let second_record = store.get(&promise(), 2).await.unwrap().unwrap();
    assert_eq!(second_record.creator, Some(Pair::new("golem", "bob")));
    assert_eq!(second_record.card(), second);
    assert_eq!(store.for_entity(&promise()).await.unwrap().len(), 2);
    assert_eq!(
        store.revoke(&promise(), 3, revoked_at).await,
        Err(CreationStoreError::UnknownIssuance)
    );
}

#[test]
fn issuance_keeps_all_grants_and_every_grantor_restriction() {
    let x = source(
        1,
        vec![
            Bound::Time(at("2026-12-16T12:00:00Z")),
            Bound::Agent {
                agent_id: agent(),
                fingerprint: AgentFingerprint(Uuid::from_u128(37)),
            },
            Bound::Invocation(agent_invocation(41)),
        ],
        vec![networks("192.0.2.0/24")],
        true,
    );
    let y = source(
        2,
        vec![Bound::Time(at("2026-12-16T11:30:00Z"))],
        vec![networks("192.0.2.0/25")],
        false,
    );
    let mut issuance = request(1, &["summary", "chart", "render"]);
    issuance.except = vec![invoke("chart")];
    issuance.conditions = vec![networks("198.51.100.0/24")];

    let record =
        CreationRecord::issue(issuance, &supports(&[x.clone(), y.clone()]), now()).unwrap();

    assert_eq!(
        record.grants,
        vec![invoke("summary"), invoke("chart"), invoke("render")]
    );
    assert_eq!(record.except, vec![invoke("chart")]);
    assert_eq!(
        record.bounds,
        vec![
            x.bounds[0].clone(),
            x.bounds[1].clone(),
            x.bounds[2].clone(),
            y.bounds[0].clone()
        ]
    );
    // Each grantor's network condition stays its own condition, so a source address must
    // satisfy both: one merged condition would accept an address in either range.
    assert_eq!(
        record.conditions,
        vec![
            networks("192.0.2.0/24"),
            networks("192.0.2.0/25"),
            networks("198.51.100.0/24"),
        ]
    );
    assert!(!record.token_permission);
}

#[test]
fn creation_token_permission_requires_every_grantor() {
    for (tokens, expected) in [
        (vec![true, true], true),
        (vec![true, false], false),
        (vec![false, true], false),
        (vec![], true),
    ] {
        let cards: Vec<Card> = tokens
            .iter()
            .enumerate()
            .map(|(n, token)| source(n as u128, vec![], vec![], *token))
            .collect();
        let record =
            CreationRecord::issue(request(1, &["summary"]), &supports(&cards), now()).unwrap();
        assert_eq!(record.token_permission, expected, "{tokens:?}");
    }
}

#[test]
fn creation_card_is_a_root_rebuilt_from_its_record() {
    let x = source(1, vec![], vec![], true);
    let mut issuance = request(4, &["summary"]);
    issuance.expires_in = Some(Duration::from_secs(60));
    // The clock has digits below a millisecond, which the stores do not keep.
    let record =
        CreationRecord::issue(issuance, &supports(&[x]), at("2026-12-16T10:00:00.000500Z"))
            .unwrap();
    let card = record.card();
    assert_eq!(card.bounds, vec![Bound::Time(at("2026-12-16T10:01:00Z"))]);
    assert_eq!(
        card.id,
        CardId::Creation {
            entity: promise(),
            issuance: 4,
        }
    );
    assert!(card.ancestors.is_empty());
    assert_eq!(card.revoked_at, None);

    let stored = crate::serialization::serialize(&record).unwrap();
    let restored: CreationRecord = crate::serialization::deserialize(&stored).unwrap();
    assert_eq!(restored.card(), card);
}

#[test]
fn creation_keeps_the_confinement_of_its_grantors() {
    let confined_to = hosted_tool_invocation(59);
    let mut confined = source(1, vec![], vec![], true);
    confined.confinement = Some(confined_to.clone());
    let free = source(2, vec![], vec![], true);
    let held_by = |holder: Option<InvocationRef>| {
        let mut issuance = request(1, &["summary"]);
        issuance.creating_instance = holder;
        issuance
    };

    let record = CreationRecord::issue(
        held_by(Some(confined_to.clone())),
        &supports(&[free.clone(), confined.clone(), confined.clone()]),
        now(),
    )
    .unwrap();
    assert_eq!(record.confinement, Some(confined_to.clone()));
    assert_eq!(record.creating_instance, Some(confined_to.clone()));
    assert_eq!(record.card().confinement, record.confinement);
    assert!(InvocationWallet::new(confined_to.clone(), None, vec![], vec![record.card()]).is_ok());

    // A creation card of a signed-in or anonymous creator enters no wallet, so it keeps the
    // confinement, and only code running for the invocation can use it.
    let mut anonymous = held_by(None);
    anonymous.creator = None;
    for issuance in [held_by(None), anonymous] {
        let creator = issuance.creator.clone();
        let record = CreationRecord::issue(
            issuance,
            &supports(&[free.clone(), confined.clone()]),
            now(),
        )
        .unwrap();
        assert_eq!(record.confinement, Some(confined_to.clone()), "{creator:?}");
    }

    // The invocation wallet of another invocation refuses a card confined elsewhere.
    assert_eq!(
        CreationRecord::issue(
            held_by(Some(agent_invocation(41))),
            &supports(&[free.clone(), confined.clone()]),
            now()
        ),
        Err(CreationError::IncompatibleConfinement)
    );

    // A hosted tool invocation holds an unconfined record. The wallet of an agent invocation
    // holds only the issued cards confined to it, so an agent invocation holds only a record
    // confined to it.
    let tool = hosted_tool_invocation(59);
    let record = CreationRecord::issue(
        held_by(Some(tool.clone())),
        &supports(std::slice::from_ref(&free)),
        now(),
    )
    .unwrap();
    assert_eq!(record.confinement, None);
    assert_eq!(record.creating_instance, Some(tool.clone()));
    assert!(InvocationWallet::new(tool, None, vec![], vec![record.card()]).is_ok());

    assert_eq!(
        CreationRecord::issue(
            held_by(Some(agent_invocation(41))),
            &supports(std::slice::from_ref(&free)),
            now()
        ),
        Err(CreationError::IncompatibleConfinement)
    );

    let mut confined_to_agent = source(4, vec![], vec![], true);
    confined_to_agent.confinement = Some(agent_invocation(41));
    let record = CreationRecord::issue(
        held_by(Some(agent_invocation(41))),
        &supports(&[confined_to_agent]),
        now(),
    )
    .unwrap();
    assert_eq!(record.confinement, Some(agent_invocation(41)));
    assert_eq!(record.creating_instance, Some(agent_invocation(41)));
    assert!(InvocationWallet::new(agent_invocation(41), None, vec![], vec![record.card()]).is_ok());

    let mut elsewhere = source(3, vec![], vec![], true);
    elsewhere.confinement = Some(agent_invocation(42));
    assert_eq!(
        CreationRecord::issue(
            held_by(Some(confined_to)),
            &supports(&[confined, elsewhere]),
            now()
        ),
        Err(CreationError::IncompatibleConfinement)
    );
}

#[test]
fn a_presenting_token_restricts_the_creation_card() {
    let card = source(
        1,
        vec![Bound::Time(at("2026-12-16T13:00:00Z"))],
        vec![networks("192.0.2.0/24")],
        true,
    );
    let issue_through = |token: &Token| {
        CreationRecord::issue(
            request(1, &["summary"]),
            &[Support {
                card: &card,
                token: Some(token),
            }],
            now(),
        )
    };

    let mut restricted = token_for(&card);
    restricted.expires_at = Some(at("2026-12-16T12:00:00Z"));
    restricted.source_networks = vec!["203.0.113.0/24".parse().unwrap()];
    let record = issue_through(&restricted).unwrap();
    assert_eq!(
        record.bounds,
        vec![
            Bound::Time(at("2026-12-16T13:00:00Z")),
            Bound::Time(at("2026-12-16T12:00:00Z")),
        ]
    );
    // The token's networks stay their own condition, so a source address must satisfy both.
    assert_eq!(
        record.conditions,
        vec![networks("192.0.2.0/24"), networks("203.0.113.0/24")]
    );

    let unrestricted = issue_through(&token_for(&card)).unwrap();
    assert_eq!(unrestricted.bounds, card.bounds);
    assert_eq!(unrestricted.conditions, card.conditions);

    let mut ended = token_for(&card);
    ended.expires_at = Some(now());
    let mut revoked = token_for(&card);
    revoked.revoked_at = Some(now());
    let mut session_bound = token_for(&card);
    session_bound.session = Some(SessionRef("s1".into()));
    for (token, error) in [
        (ended, CreationError::SourceEnded),
        (revoked, CreationError::SourceEnded),
        (session_bound, CreationError::SessionBoundToken),
    ] {
        assert_eq!(issue_through(&token), Err(error));
    }
}

#[test]
async fn creation_restrictions_are_checked_before_the_record_is_stored() {
    let mut revoked = source(1, vec![], vec![], true);
    revoked.revoked_at = Some(now());
    let mut confined = source(4, vec![], vec![], true);
    confined.confinement = Some(agent_invocation(41));
    let mut elsewhere = source(5, vec![], vec![], true);
    elsewhere.confinement = Some(agent_invocation(42));
    let mut self_bound = request(1, &["summary"]);
    self_bound.bounds = vec![Bound::SelfBound];
    let mut too_long = request(1, &["summary"]);
    too_long.expires_in = Some(Duration::MAX);
    let mut no_network = request(1, &["summary"]);
    no_network.conditions = vec![Condition::SourceNetworks(vec![])];

    let refused = [
        (
            request(1, &["summary"]),
            vec![revoked],
            CreationError::SourceEnded,
        ),
        (
            request(1, &["summary"]),
            vec![source(2, vec![Bound::Time(now())], vec![], true)],
            CreationError::SourceEnded,
        ),
        (
            request(1, &["summary"]),
            vec![source(3, vec![Bound::SelfBound], vec![], true)],
            CreationError::UnresolvedSelfBound,
        ),
        (
            request(1, &["summary"]),
            vec![confined, elsewhere],
            CreationError::IncompatibleConfinement,
        ),
        (self_bound, vec![], CreationError::UnresolvedSelfBound),
        (too_long, vec![], CreationError::LifetimeOutOfRange),
        (no_network, vec![], CreationError::EmptySourceNetworks),
    ];
    for (issuance, cards, error) in refused {
        let store = MemoryStore::default();
        assert_eq!(
            issue_creation_card(&store, issuance, &supports(&cards), now()).await,
            Err(error)
        );
        assert!(store.records().is_empty());
    }

    let store = MemoryStore::default();
    let mut issuance = request(1, &["summary"]);
    issuance.expires_in = Some(Duration::from_secs(60));
    let live = source(
        6,
        vec![Bound::Time(at("2026-12-16T10:00:01Z"))],
        vec![],
        true,
    );
    let card = issue_creation_card(&store, issuance, &supports(&[live]), now())
        .await
        .unwrap();
    assert_eq!(
        card.bounds,
        vec![
            Bound::Time(at("2026-12-16T10:00:01Z")),
            Bound::Time(at("2026-12-16T10:01:00Z")),
        ]
    );
}

#[test]
async fn a_failed_insert_issues_no_card() {
    let unavailable = MemoryStore {
        unavailable: true,
        ..MemoryStore::default()
    };
    assert_eq!(
        issue_creation_card(&unavailable, request(1, &["summary"]), &[], now()).await,
        Err(CreationError::Store(CreationStoreError::Storage(
            "unavailable".into()
        )))
    );

    let store = MemoryStore::default();
    let first = issue_creation_card(&store, request(1, &["summary"]), &[], now())
        .await
        .unwrap();
    assert_eq!(
        issue_creation_card(&store, request(1, &["chart"]), &[], now()).await,
        Err(CreationError::Store(CreationStoreError::DuplicateIssuance))
    );
    assert_eq!(
        store.get(&promise(), 1).await.unwrap().unwrap().card(),
        first
    );
}

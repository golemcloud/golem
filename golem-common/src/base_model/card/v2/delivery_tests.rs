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
use crate::base_model::caller::Pair;
use crate::base_model::{AgentFingerprint, AgentId, InvocationId, Timestamp};
use test_r::test;
use uuid::Uuid;

fn agent(n: u128) -> Receiver {
    Receiver {
        pair: Pair::new("https://golem.example", format!("agent-{n}")),
        fingerprint: Some(AgentFingerprint(Uuid::from_u128(n))),
    }
}

fn successor(receiver: &Receiver) -> Receiver {
    Receiver {
        pair: receiver.pair.clone(),
        fingerprint: Some(AgentFingerprint(Uuid::from_u128(999))),
    }
}

fn invocation(n: u128) -> InvocationRef {
    InvocationRef::Agent {
        agent_id: AgentId::from_parts(7, 19),
        fingerprint: AgentFingerprint(Uuid::from_u128(1)),
        invocation_id: InvocationId(Uuid::from_u128(n)),
    }
}

fn card(n: u128, bounds: Vec<Bound>, confinement: Option<InvocationRef>) -> Card {
    Card {
        id: CardId::Stored(Uuid::from_u128(n)),
        ancestors: vec![],
        grants: vec![],
        except: vec![],
        conditions: vec![],
        bounds,
        token_permission: false,
        confinement,
        revoked_at: None,
    }
}

fn delivered(card: &Card, receiver: &Receiver, via: DeliveryVia) -> DeliveryEvent {
    DeliveryEvent::Delivered(Box::new(Delivery::of(card, receiver.clone(), via)))
}

fn admits(set: &DeliveredCards, running: &Receiver, card: &Card) -> Result<(), HandleRefusal> {
    set.admit(running, &card.id, None, None)
}

#[test]
fn a_delivered_value_gives_a_handle_only_in_its_receiver() {
    let (a, b) = (agent(1), agent(2));
    let c = card(10, vec![], None);
    let a_set = DeliveredCards::fold(a.clone(), [delivered(&c, &a, DeliveryVia::Input)]);
    let b_set = DeliveredCards::new(b.clone());

    assert_eq!(admits(&a_set, &a, &c), Ok(()));
    assert_eq!(
        admits(&b_set, &b, &c),
        Err(HandleRefusal::NotHeldOrDelivered)
    );
    assert_eq!(
        admits(&a_set, &b, &c),
        Err(HandleRefusal::NotHeldOrDelivered)
    );
}

#[test]
fn a_value_without_a_delivery_record_gives_no_handle() {
    let (a, b) = (agent(1), agent(2));
    let delivered_card = card(10, vec![], None);
    let written_by_code = card(11, vec![], None);
    // A passes the value to B through data, so only A's oplog records a delivery.
    let a_events = vec![delivered(&delivered_card, &a, DeliveryVia::Input)];
    let b_set = DeliveredCards::fold(b.clone(), a_events.clone());
    let a_set = DeliveredCards::fold(a.clone(), a_events);

    assert_eq!(
        admits(&a_set, &a, &written_by_code),
        Err(HandleRefusal::NotHeldOrDelivered)
    );
    assert!(b_set.is_empty());
    assert_eq!(
        admits(&b_set, &b, &delivered_card),
        Err(HandleRefusal::NotHeldOrDelivered)
    );
}

#[test]
fn a_held_card_gives_a_handle_without_a_delivery() {
    let a = agent(1);
    let c = card(10, vec![], None);
    let set = DeliveredCards::new(a.clone());
    assert_eq!(set.admit(&a, &c.id, None, Some(&c)), Ok(()));

    // A held card does not depend on whose delivered set is passed.
    let b = agent(2);
    assert_eq!(set.admit(&b, &c.id, None, Some(&c)), Ok(()));
}

#[test]
fn a_held_card_with_another_id_leaves_the_decision_to_the_delivered_set() {
    let a = agent(1);
    let held = card(10, vec![], None);
    let delivered_card = card(11, vec![], Some(invocation(5)));
    let set = DeliveredCards::fold(
        a.clone(),
        [delivered(&delivered_card, &a, DeliveryVia::Attached)],
    );

    assert_eq!(
        set.admit(&a, &delivered_card.id, None, Some(&held)),
        Err(HandleRefusal::WrongInvocation)
    );
    assert_eq!(
        set.admit(&a, &delivered_card.id, Some(&invocation(5)), Some(&held)),
        Ok(())
    );
    assert_eq!(
        set.admit(&a, &card(12, vec![], None).id, None, Some(&held)),
        Err(HandleRefusal::NotHeldOrDelivered)
    );
}

#[test]
fn a_held_confined_card_gives_a_handle_only_in_its_invocation() {
    let a = agent(1);
    let c = card(10, vec![], Some(invocation(5)));
    let set = DeliveredCards::new(a.clone());

    assert_eq!(set.admit(&a, &c.id, Some(&invocation(5)), Some(&c)), Ok(()));
    assert_eq!(
        set.admit(&a, &c.id, Some(&invocation(6)), Some(&c)),
        Err(HandleRefusal::WrongInvocation)
    );
    assert_eq!(
        set.admit(&a, &c.id, None, Some(&c)),
        Err(HandleRefusal::WrongInvocation)
    );
}

#[test]
fn a_later_delivery_of_a_card_replaces_its_record_in_place() {
    let a = agent(1);
    // A redeploy can extend the time bound of a declared card and keep its ID.
    let first = card(
        10,
        vec![
            Bound::Time(Timestamp::from(1_000)),
            Bound::Invocation(invocation(5)),
        ],
        None,
    );
    let redeployed = card(
        10,
        vec![
            Bound::Time(Timestamp::from(3_000)),
            Bound::Invocation(invocation(6)),
        ],
        None,
    );
    let other = card(11, vec![], None);
    let set = DeliveredCards::fold(
        a.clone(),
        [
            delivered(&first, &a, DeliveryVia::Input),
            delivered(&other, &a, DeliveryVia::Input),
            delivered(&redeployed, &a, DeliveryVia::Result),
        ],
    );
    let order: Vec<_> = set.deliveries().map(|d| d.card_id().clone()).collect();
    assert_eq!(order, vec![first.id.clone(), other.id.clone()]);
    assert_eq!(set.deliveries().next().unwrap().via(), DeliveryVia::Result);

    let from_binary: DeliveredCards =
        desert_rust::deserialize(&desert_rust::serialize_to_byte_vec(&set).unwrap()).unwrap();
    let from_json: DeliveredCards =
        serde_json::from_str(&serde_json::to_string(&set).unwrap()).unwrap();
    assert_eq!(from_binary, set);
    assert_eq!(from_json, set);
    for mut set in [set, from_binary, from_json] {
        // A snapshot between the two time bounds keeps the card.
        set.apply(DeliveryEvent::Snapshot {
            at: Timestamp::from(2_000),
        });
        assert!(set.contains(&first.id));
        assert_eq!(admits(&set, &a, &redeployed), Ok(()));
        // Only the invocation that the later record names ends the card.
        set.apply(DeliveryEvent::InvocationFinished(invocation(5)));
        assert!(set.contains(&first.id));
        set.apply(DeliveryEvent::InvocationFinished(invocation(6)));
        assert!(!set.contains(&first.id));
        assert!(set.contains(&other.id));
    }
}

#[test]
fn forks_views_and_successors_inherit_no_delivery() {
    let source = agent(1);
    let fork = agent(2);
    let c = card(10, vec![], None);
    let copied_oplog = vec![
        delivered(&c, &source, DeliveryVia::Input),
        delivered(&c, &source, DeliveryVia::Result),
    ];

    let fork_set = DeliveredCards::fold(fork.clone(), copied_oplog.clone());
    assert!(fork_set.is_empty());
    assert_eq!(
        admits(&fork_set, &fork, &c),
        Err(HandleRefusal::NotHeldOrDelivered)
    );

    let next = successor(&source);
    let successor_set = DeliveredCards::fold(next.clone(), copied_oplog.clone());
    assert!(successor_set.is_empty());
    let source_set = DeliveredCards::fold(source.clone(), copied_oplog);
    assert_eq!(
        admits(&source_set, &next, &c),
        Err(HandleRefusal::NotHeldOrDelivered)
    );

    let imported: CardReference = CardReference::new(c.id.clone())
        .to_string()
        .parse()
        .unwrap();
    assert_eq!(
        fork_set.admit(&fork, imported.card_id(), None, None),
        Err(HandleRefusal::NotHeldOrDelivered)
    );
}

#[test]
fn forwarding_keeps_the_sender_and_the_receiver_copies() {
    let (a, b, c_agent) = (agent(1), agent(2), agent(3));
    let c = card(10, vec![], None);
    let a_set = DeliveredCards::fold(a.clone(), [delivered(&c, &a, DeliveryVia::Attached)]);
    let b_set = DeliveredCards::fold(b.clone(), [delivered(&c, &b, DeliveryVia::Input)]);
    let third = DeliveredCards::new(c_agent.clone());

    assert_eq!(admits(&a_set, &a, &c), Ok(()));
    assert_eq!(admits(&b_set, &b, &c), Ok(()));
    assert_eq!(
        admits(&third, &c_agent, &c),
        Err(HandleRefusal::NotHeldOrDelivered)
    );
}

#[test]
fn a_confined_delivery_gives_a_handle_only_in_its_invocation() {
    let a = agent(1);
    let c = card(10, vec![], Some(invocation(5)));
    let set = DeliveredCards::fold(a.clone(), [delivered(&c, &a, DeliveryVia::Attached)]);

    assert_eq!(set.admit(&a, &c.id, Some(&invocation(5)), None), Ok(()));
    assert_eq!(
        set.admit(&a, &c.id, Some(&invocation(6)), None),
        Err(HandleRefusal::WrongInvocation)
    );
    assert_eq!(
        set.admit(&a, &c.id, None, None),
        Err(HandleRefusal::WrongInvocation)
    );
}

#[test]
fn recovery_and_a_snapshot_load_keep_the_handles() {
    let a = agent(1);
    let plain = card(10, vec![], None);
    let confined = card(11, vec![], Some(invocation(5)));
    let events = vec![
        delivered(&plain, &a, DeliveryVia::Input),
        delivered(&confined, &a, DeliveryVia::Attached),
    ];
    let live = DeliveredCards::fold(a.clone(), events.clone());
    let recovered = DeliveredCards::fold(a.clone(), events);
    let from_binary: DeliveredCards =
        desert_rust::deserialize(&desert_rust::serialize_to_byte_vec(&live).unwrap()).unwrap();
    let from_json: DeliveredCards =
        serde_json::from_str(&serde_json::to_string(&live).unwrap()).unwrap();

    for set in [&live, &recovered, &from_binary, &from_json] {
        assert_eq!(set, &live);
        // Reading the same value again gives a handle again.
        for _ in 0..2 {
            assert_eq!(admits(set, &a, &plain), Ok(()));
            assert_eq!(
                set.admit(&a, &confined.id, Some(&invocation(5)), None),
                Ok(())
            );
        }
    }
}

#[test]
fn pruning_uses_only_recorded_facts() {
    let a = agent(1);
    let other_agent = AgentId::from_parts(8, 21);
    let early = Timestamp::from(1_000);
    let snapshot = Timestamp::from(2_000);
    let late = Timestamp::from(3_000);

    // Also bound to invocation 5, so the snapshot that drops it leaves two other cards that name
    // invocation 5 for the final outcome to drop.
    let expired = card(
        10,
        vec![
            Bound::Time(late),
            Bound::Time(early),
            Bound::Invocation(invocation(5)),
        ],
        None,
    );
    let at_snapshot = card(11, vec![Bound::Time(snapshot)], None);
    let not_yet = card(12, vec![Bound::Time(late)], None);
    let bound = card(13, vec![Bound::Invocation(invocation(5))], None);
    let confined = card(14, vec![], Some(invocation(5)));
    let other_invocation = card(15, vec![Bound::Invocation(invocation(6))], None);
    let mut revoked = card(16, vec![], None);
    revoked.revoked_at = Some(early);
    let deleted_agent = card(
        17,
        vec![Bound::Agent {
            agent_id: other_agent,
            fingerprint: AgentFingerprint(Uuid::from_u128(77)),
        }],
        None,
    );
    let all = [
        &expired,
        &at_snapshot,
        &not_yet,
        &bound,
        &confined,
        &other_invocation,
        &revoked,
        &deleted_agent,
    ];

    let mut set = DeliveredCards::fold(
        a.clone(),
        all.iter().map(|c| delivered(c, &a, DeliveryVia::Input)),
    );
    assert_eq!(set.len(), all.len());

    // Time alone prunes nothing: only a recorded snapshot does.
    assert!(set.contains(&expired.id));
    set.apply(DeliveryEvent::Snapshot { at: snapshot });
    assert!(!set.contains(&expired.id));
    assert!(set.contains(&at_snapshot.id));
    assert!(set.contains(&not_yet.id));

    // A suspension, a crash, or a cancellation request records no final outcome.
    assert!(set.contains(&bound.id));
    assert!(set.contains(&confined.id));
    set.apply(DeliveryEvent::InvocationFinished(invocation(5)));
    assert!(!set.contains(&bound.id));
    assert!(!set.contains(&confined.id));
    assert!(set.contains(&other_invocation.id));

    assert!(set.contains(&revoked.id));
    assert!(set.contains(&deleted_agent.id));
    assert_eq!(admits(&set, &a, &revoked), Ok(()));

    // Pruning keeps the order of the first deliveries, so a snapshot of the set is the same on
    // every replay.
    let kept: Vec<_> = set.deliveries().map(|d| d.card_id().clone()).collect();
    let expected: Vec<_> = [
        &at_snapshot,
        &not_yet,
        &other_invocation,
        &revoked,
        &deleted_agent,
    ]
    .iter()
    .map(|c| c.id.clone())
    .collect();
    assert_eq!(kept, expected);
}

#[test]
fn a_card_delivered_again_after_a_final_outcome_goes_to_the_end_once() {
    let a = agent(1);
    let bound_twice = card(
        10,
        vec![
            Bound::Invocation(invocation(5)),
            Bound::Invocation(invocation(6)),
        ],
        None,
    );
    let permanent = card(11, vec![], None);
    let unbound_again = card(10, vec![], None);
    let mut set = DeliveredCards::fold(
        a.clone(),
        [
            delivered(&bound_twice, &a, DeliveryVia::Input),
            delivered(&permanent, &a, DeliveryVia::Input),
        ],
    );
    set.apply(DeliveryEvent::InvocationFinished(invocation(5)));
    assert!(!set.contains(&bound_twice.id));
    set.apply(delivered(&unbound_again, &a, DeliveryVia::Input));

    // The new record names no invocation, so the outcome of invocation 6 keeps it.
    set.apply(DeliveryEvent::InvocationFinished(invocation(6)));
    let order: Vec<_> = set.deliveries().map(|d| d.card_id().clone()).collect();
    assert_eq!(order, vec![permanent.id.clone(), unbound_again.id.clone()]);

    let from_binary: DeliveredCards =
        desert_rust::deserialize(&desert_rust::serialize_to_byte_vec(&set).unwrap()).unwrap();
    assert_eq!(from_binary, set);
}

#[test]
fn a_snapshot_load_prunes_the_same_deliveries_as_the_live_set() {
    let a = agent(1);
    // The card's end, a snapshot before it, and a snapshot in a later millisecond. The binary
    // codec truncates toward zero and JSON rounds down, which differ only before 1970.
    let cases = [
        (
            "2026-12-10T12:00:00.000900Z",
            "2026-12-10T12:00:00.000500Z",
            "2026-12-10T12:00:00.001100Z",
        ),
        (
            "1969-12-31T23:59:59.998100Z",
            "1969-12-31T23:59:59.998050Z",
            "1969-12-31T23:59:59.999000Z",
        ),
    ];
    for (ends, before, later) in cases {
        let ending = card(10, vec![Bound::Time(ends.parse().unwrap())], None);
        let live = DeliveredCards::fold(a.clone(), [delivered(&ending, &a, DeliveryVia::Input)]);
        let from_binary: DeliveredCards =
            desert_rust::deserialize(&desert_rust::serialize_to_byte_vec(&live).unwrap()).unwrap();
        let from_json: DeliveredCards =
            serde_json::from_str(&serde_json::to_string(&live).unwrap()).unwrap();
        assert_eq!(from_binary, live);
        assert_eq!(from_json, live);

        for mut set in [live, from_binary, from_json] {
            set.apply(DeliveryEvent::Snapshot {
                at: before.parse().unwrap(),
            });
            assert!(set.contains(&ending.id), "{ends} at {before}");
            set.apply(DeliveryEvent::Snapshot {
                at: later.parse().unwrap(),
            });
            assert!(!set.contains(&ending.id), "{ends} at {later}");
        }
    }
}

#[test]
fn a_reference_prints_its_card_id_and_parses_only_into_a_reference() {
    let c = card(10, vec![], Some(invocation(5)));
    let reference = CardReference::new(c.id.clone());
    let text = reference.to_string();
    assert_eq!(text, format!("card-reference:{}", c.id));
    assert_eq!(text.parse::<CardReference>().unwrap(), reference);
    assert_eq!(
        serde_json::from_str::<CardReference>(&serde_json::to_string(&reference).unwrap()).unwrap(),
        reference
    );
    assert_eq!(
        desert_rust::deserialize::<CardReference>(
            &desert_rust::serialize_to_byte_vec(&reference).unwrap()
        )
        .unwrap(),
        reference
    );

    assert!(text.parse::<CardId>().is_err());
    assert!(serde_json::from_value::<Card>(serde_json::Value::String(text.clone())).is_err());
    assert!(golem_schema::schema::canonical::permission_card::from_text(&text).is_err());
    assert!(
        golem_schema::schema::canonical::permission_card::from_json(&serde_json::Value::String(
            text.clone()
        ))
        .is_err()
    );
    assert_eq!(
        c.id.to_string().parse::<CardReference>(),
        Err(CardReferenceError::Prefix)
    );
    assert!(matches!(
        "card-reference:card_s_".parse::<CardReference>(),
        Err(CardReferenceError::CardId(_))
    ));
}

#[test]
fn a_decoded_set_refuses_deliveries_that_its_fold_never_adds() {
    let (a, b) = (agent(1), agent(2));
    let c = card(10, vec![], None);
    let set = DeliveredCards::fold(a.clone(), [delivered(&c, &a, DeliveryVia::Input)]);
    let json = serde_json::to_value(&set).unwrap();

    let mut other_receiver = json.clone();
    other_receiver["receiver"] = serde_json::to_value(&b).unwrap();
    assert!(serde_json::from_value::<DeliveredCards>(other_receiver).is_err());

    let mut duplicate = json.clone();
    let first = duplicate["deliveries"][0].clone();
    duplicate["deliveries"].as_array_mut().unwrap().push(first);
    assert!(serde_json::from_value::<DeliveredCards>(duplicate).is_err());

    assert_eq!(serde_json::from_value::<DeliveredCards>(json).unwrap(), set);

    // A decoded expiry that is not a whole millisecond is rounded down, so the decoded set and
    // its binary copy prune alike.
    let ending = card(
        11,
        vec![Bound::Time("1969-12-31T23:59:59.998Z".parse().unwrap())],
        None,
    );
    let set = DeliveredCards::fold(a.clone(), [delivered(&ending, &a, DeliveryVia::Input)]);
    let mut fractional = serde_json::to_value(&set).unwrap();
    fractional["deliveries"][0]["expires_at"] = "1969-12-31T23:59:59.998100Z".into();
    let decoded: DeliveredCards = serde_json::from_value(fractional).unwrap();
    let from_binary: DeliveredCards =
        desert_rust::deserialize(&desert_rust::serialize_to_byte_vec(&decoded).unwrap()).unwrap();
    assert_eq!(decoded, set);
    assert_eq!(from_binary, set);
    for mut copy in [decoded, from_binary] {
        copy.apply(DeliveryEvent::Snapshot {
            at: "1969-12-31T23:59:59.999Z".parse().unwrap(),
        });
        assert!(!copy.contains(&ending.id));
    }
}

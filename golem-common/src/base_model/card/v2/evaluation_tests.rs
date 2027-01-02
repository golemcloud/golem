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

use super::containment_tests::{Agent, GOLEM, NOW, PERSON, SHOP_PROD, World, at, network, world};
use super::*;
use crate::base_model::account::AccountId;
use crate::base_model::account_path::AccountPath;
use crate::base_model::agent::AgentTypeName;
use crate::base_model::authority::{CardTokenId, Class, EntityIdText, SessionRef, Verb};
use crate::base_model::caller::{GolemSubject, Pair};
use crate::base_model::card::{
    CanonicalToolFlag, CanonicalToolPattern, NetworkResourcePattern, ToolIdentifier,
    ToolInvocation, ToolInvocationValue, ToolResourcePattern, ToolValueLiteral, ToolValuePattern,
};
use crate::base_model::environment::EnvironmentId;
use crate::base_model::tool::ToolName;
use crate::base_model::{AgentFingerprint, AgentId, InvocationId};
use proptest::prelude::*;
use std::cell::Cell;
use std::net::IpAddr;
use test_r::test;
use uuid::Uuid;

/// Lifetimes and tombstones as the loader observed them. Every agent of the world is live with
/// its current fingerprint unless `lifetimes` says otherwise, and every invocation runs unless
/// `ended_invocations` records its final outcome.
#[derive(Default)]
struct Facts {
    revoked: Vec<CardId>,
    ended_invocations: Vec<InvocationRef>,
    lifetimes: Vec<(AgentId, Option<AgentFingerprint>)>,
    agents: Vec<(AgentId, AgentFingerprint)>,
    invalid_sessions: Vec<SessionRef>,
    card_ancestors: Vec<(CardId, Vec<CardId>)>,
    failing_cards: Vec<CardId>,
    failing_agents: bool,
    failing_sessions: bool,
    failed: Cell<bool>,
}

impl Facts {
    fn of(world: &World) -> Self {
        Self {
            agents: world
                .agents
                .iter()
                .map(|agent| (agent.id, agent.fingerprint))
                .collect(),
            ..Self::default()
        }
    }

    fn fail<T>(&self) -> Result<T, ObservationError> {
        self.failed.set(true);
        Err(ObservationError("unavailable".into()))
    }
}

impl Observations for Facts {
    fn revoked(&self, card: &CardId) -> Result<bool, ObservationError> {
        if self.failing_cards.contains(card) {
            return self.fail();
        }
        Ok(self.revoked.contains(card))
    }

    fn agent_fingerprint(
        &self,
        agent_id: &AgentId,
    ) -> Result<Option<AgentFingerprint>, ObservationError> {
        if self.failing_agents {
            return self.fail();
        }
        if let Some((_, lifetime)) = self.lifetimes.iter().find(|(id, _)| id == agent_id) {
            return Ok(*lifetime);
        }
        Ok(self
            .agents
            .iter()
            .find(|(id, _)| id == agent_id)
            .map(|(_, fingerprint)| *fingerprint))
    }

    fn invocation_ended(&self, invocation: &InvocationRef) -> Result<bool, ObservationError> {
        Ok(self.ended_invocations.contains(invocation))
    }

    fn session_valid(&self, session: &SessionRef) -> Result<bool, ObservationError> {
        if self.failing_sessions {
            return self.fail();
        }
        Ok(!self.invalid_sessions.contains(session))
    }

    fn ancestors(&self, card: &CardId) -> Result<Vec<CardId>, ObservationError> {
        match self.card_ancestors.iter().find(|(id, _)| id == card) {
            Some((_, ancestors)) => Ok(ancestors.clone()),
            None => self.fail(),
        }
    }
}

fn verb(class: Class, name: &str) -> Verb {
    class
        .verbs()
        .into_iter()
        .find(|verb| verb.name() == name)
        .unwrap()
}

fn resource(class: Class, text: &str) -> ResourcePattern {
    ResourcePattern::parse(class, text).unwrap()
}

fn customer() -> AccountPath {
    "/acme/customer-1".parse().unwrap()
}

impl World {
    fn agent_target(&self, n: usize) -> PartTarget {
        PartTarget::Agent {
            agent_id: self.agents[n].id,
            fingerprint: Some(self.agents[n].fingerprint),
            place: self.agent(&self.agents[n].id).unwrap(),
        }
    }

    fn place(&self, n: usize) -> EnvironmentPlace {
        self.environment(&EnvironmentId(Uuid::from_u128(100 + n as u128)))
            .unwrap()
    }

    fn invoke(&self, n: usize) -> Part {
        Part {
            verb: verb(Class::Agent, "invoke"),
            target: self.agent_target(n),
            resource: resource(Class::Agent, "answer"),
        }
    }

    fn files(&self, n: usize, name: &str, path: &str) -> Part {
        Part {
            verb: verb(Class::Filesystem, name),
            target: self.agent_target(n),
            resource: resource(Class::Filesystem, path),
        }
    }

    fn git(&self) -> PartTarget {
        PartTarget::Tool {
            environment: self.place(SHOP_PROD),
            tool_name: ToolName::try_from("git").unwrap(),
        }
    }

    /// Adds a Chat agent to shop/prod. Its ID carries the same type tag as every other agent.
    fn add_chat_agent(&mut self) -> usize {
        self.agents.push(Agent {
            id: AgentId::from_parts(7, 9),
            fingerprint: AgentFingerprint(Uuid::from_u128(209)),
            environment: EnvironmentId(Uuid::from_u128(100 + SHOP_PROD as u128)),
            agent_type: "Chat",
        });
        self.agents.len() - 1
    }
}

fn connect(ip: &str, port: u16) -> Part {
    Part {
        verb: verb(Class::Network, "connect"),
        target: PartTarget::Account(customer()),
        resource: ResourcePattern::Network(NetworkResourcePattern::socket_address(
            ip.parse().unwrap(),
            port,
            false,
            vec![],
        )),
    }
}

fn wallet(card: &Card) -> Candidate<'_> {
    Candidate {
        card,
        provenance: Provenance::Wallet,
    }
}

fn token_for(card: &Card, n: u128) -> Token {
    Token {
        id: CardTokenId(Uuid::from_u128(0x70c0 + n)),
        value_hash: [0; 32],
        card: card.id.clone(),
        maker: None,
        expires_at: None,
        source_networks: vec![],
        session: None,
        revoked_at: None,
    }
}

fn request(source: Option<&str>) -> Mode {
    Mode::Request {
        source: source.map(|ip| ip.parse::<IpAddr>().unwrap()),
    }
}

fn run<'a>(
    world: &World,
    facts: &Facts,
    principal: Option<&'a Pair>,
    candidates: &'a [Candidate<'a>],
    limits: &'a [Limit],
    parts: &'a [Part],
    mode: Mode,
) -> Evaluation<'a> {
    evaluate(
        &Check {
            principal,
            candidates,
            invocation: None,
            limits,
            parts,
            mode,
            now: at(NOW),
        },
        world,
        facts,
    )
}

fn allows(
    world: &World,
    principal: Option<&Pair>,
    candidates: &[Candidate<'_>],
    limits: &[Limit],
    parts: &[Part],
) -> bool {
    let facts = Facts::of(world);
    matches!(
        run(
            world,
            &facts,
            principal,
            candidates,
            limits,
            parts,
            request(None)
        ),
        Evaluation::Allow(_)
    )
}

fn support_ids(evaluation: &Evaluation<'_>) -> Vec<(CardId, Option<CardTokenId>)> {
    match evaluation {
        Evaluation::Allow(supports) => supports
            .iter()
            .map(|support| (support.card.id.clone(), support.token.map(|token| token.id)))
            .collect(),
        Evaluation::Deny(refusal) => panic!("denied: {refusal:?}"),
    }
}

#[test]
fn agent_type_limits_require_type_wide_explicit_authority() {
    let w = world();
    let me = w.agent_pair(1);
    let part = Part {
        verb: verb(Class::Agent, "limit"),
        target: PartTarget::AgentType(w.agent(&w.agents[0].id).unwrap()),
        resource: ResourcePattern::Empty,
    };
    for (grant, expected) in [
        (
            "agent(/acme/customer-1/-/shop/prod/Support(*)) @ * : limit :".to_string(),
            true,
        ),
        (
            "agent(/acme/customer-1/-/shop/prod/Worker(*)) @ * : limit :".to_string(),
            false,
        ),
        (
            "agent(/acme/customer-1/-/shop/staging/Support(*)) @ * : limit :".to_string(),
            false,
        ),
        (format!("agent({}) @ * : limit :", w.id(0)), false),
        (
            "agent(/acme/customer-1/-/shop/prod/Support(*)) @ * : * : *".to_string(),
            false,
        ),
    ] {
        let card = w.card(1, &[&grant], &[]);
        assert_eq!(
            allows(
                &w,
                Some(&me),
                &[wallet(&card)],
                &[],
                std::slice::from_ref(&part)
            ),
            expected,
            "{grant}",
        );
    }
}

#[test]
fn a_type_limit_masks_an_installed_card_and_installing_never_removes_authority() {
    let w = world();
    let me = w.agent_pair(0);
    let id = w.id(0);
    let write = w.card(
        1,
        &[&format!("filesystem({id}) @ {id} : write : /data/**")],
        &[],
    );
    let read_only = w.card(
        2,
        &[&format!("filesystem({id}) @ {id} : read : /data/**")],
        &[&format!("filesystem({id}) @ {id} : write : /data/**")],
    );
    let parts = [w.files(0, "write", "/data/x")];
    let facts = Facts::of(&w);

    let installed = [wallet(&write), wallet(&read_only)];
    let evaluation = run(
        &w,
        &facts,
        Some(&me),
        &installed,
        &[],
        &parts,
        request(None),
    );
    assert_eq!(support_ids(&evaluation), vec![(write.id.clone(), None)]);

    let support = LimitTarget::AgentType {
        environment_id: EnvironmentId(Uuid::from_u128(100 + SHOP_PROD as u128)),
        agent_type: AgentTypeName("Support".into()),
    };
    let reads = Limit::new(
        support.clone(),
        vec![w.grant("filesystem(?agent) @ * : read : /data/**")],
        vec![],
    )
    .unwrap();
    let unchanged = write.clone();
    assert_eq!(
        run(
            &w,
            &facts,
            Some(&me),
            &installed,
            std::slice::from_ref(&reads),
            &parts,
            request(None)
        ),
        Evaluation::Deny(Refusal::NotCovered { part: 0 })
    );
    assert_eq!(write, unchanged);
    assert!(allows(
        &w,
        Some(&me),
        &installed,
        &[reads],
        &[w.files(0, "read", "/data/x")]
    ));
    let writes = Limit::new(
        support,
        vec![w.grant("filesystem(?agent) @ * : * : /data/**")],
        vec![],
    )
    .unwrap();
    assert!(allows(&w, Some(&me), &installed, &[writes], &parts));
}

#[test]
fn except_subtracts_from_its_own_card_only() {
    let w = world();
    let me = w.agent_pair(0);
    let id = w.id(0);
    let data = w.card(
        1,
        &[&format!("filesystem({id}) @ {id} : read : /data/**")],
        &[&format!(
            "filesystem({id}) @ {id} : read : /data/secret.txt"
        )],
    );
    let secret = w.card(
        2,
        &[&format!(
            "filesystem({id}) @ {id} : read : /data/secret.txt"
        )],
        &[],
    );
    let public = [w.files(0, "read", "/data/public.txt")];
    let hidden = [w.files(0, "read", "/data/secret.txt")];
    assert!(allows(&w, Some(&me), &[wallet(&data)], &[], &public));
    assert!(!allows(&w, Some(&me), &[wallet(&data)], &[], &hidden));
    let facts = Facts::of(&w);
    for path in ["/data/./secret.txt", "/data/x/../secret.txt"] {
        assert_eq!(
            run(
                &w,
                &facts,
                Some(&me),
                &[wallet(&data)],
                &[],
                &[w.files(0, "read", path)],
                request(None)
            ),
            Evaluation::Deny(Refusal::Error(EvaluationError::PartResource)),
            "{path}"
        );
    }
    let both = [wallet(&data), wallet(&secret)];
    let evaluation = run(&w, &facts, Some(&me), &both, &[], &hidden, request(None));
    assert_eq!(support_ids(&evaluation), vec![(secret.id.clone(), None)]);

    let shop = w.card(
        3,
        &["agent(/acme/customer-1/-/shop/prod) @ * : invoke : *"],
        &["agent(/acme/customer-1/-/shop/prod/Worker(*)) @ * : invoke : *"],
    );
    assert!(allows(&w, Some(&me), &[wallet(&shop)], &[], &[w.invoke(0)]));
    assert!(!allows(
        &w,
        Some(&me),
        &[wallet(&shop)],
        &[],
        &[w.invoke(1)]
    ));

    let read = [w.files(0, "read", "/data/x")];
    for (except, allowed) in [
        ("filesystem(/acme/ci/**) @ * : read : /data/**", true),
        (
            "filesystem(/acme/customer-1/team/**) @ * : read : /data/**",
            true,
        ),
        (
            "filesystem(/acme/customer-1/**) @ * : read : /data/**",
            false,
        ),
        ("filesystem(/acme/**) @ * : read : /data/**", false),
    ] {
        let card = w.card(
            4,
            &["filesystem(/acme/customer-1/**) @ * : read : /data/**"],
            &[except],
        );
        assert_eq!(
            allows(&w, Some(&me), &[wallet(&card)], &[], &read),
            allowed,
            "{except}"
        );
    }
    for (except, allowed) in [
        ("network(/acme/ci) @ * : connect : *", true),
        ("network(/acme/customer-1/**) @ * : connect : *", false),
    ] {
        let card = w.card(5, &["network(/acme/**) @ * : connect : *"], &[except]);
        assert_eq!(
            allows(
                &w,
                Some(&me),
                &[wallet(&card)],
                &[],
                &[connect("93.184.216.34", 443)]
            ),
            allowed,
            "{except}"
        );
    }
    let connect_for = |account: &str| Part {
        target: PartTarget::Account(account.parse().unwrap()),
        ..connect("93.184.216.34", 443)
    };
    let all_of_acme = "network(/acme/**) @ * : connect : *";
    let not_customer_1 = "network(/acme/customer-1) @ * : connect : *";
    let open = w.card(5, &[all_of_acme], &[]);
    let card = w.card(5, &[all_of_acme], &[not_customer_1]);
    let limit = Limit::new(
        LimitTarget::Account(AccountId(Uuid::from_u128(1))),
        vec![w.grant(all_of_acme)],
        vec![w.grant(not_customer_1)],
    )
    .unwrap();
    for (account, allowed) in [("/acme/customer-2", true), ("/acme/customer-1", false)] {
        let part = [connect_for(account)];
        assert_eq!(
            allows(&w, Some(&me), &[wallet(&card)], &[], &part),
            allowed,
            "card {account}"
        );
        assert_eq!(
            allows(
                &w,
                Some(&me),
                &[wallet(&open)],
                std::slice::from_ref(&limit),
                &part
            ),
            allowed,
            "limit {account}"
        );
    }
    let files = |target: PartTarget| {
        [Part {
            verb: verb(Class::Filesystem, "read"),
            target,
            resource: resource(Class::Filesystem, "/data/x"),
        }]
    };
    for (except, target) in [
        (
            "filesystem(/acme/customer-1/-/shop/prod/git) @ * : read : /data/**",
            w.agent_target(0),
        ),
        (
            "filesystem(/acme/customer-1/-/shop/prod/Support(*)) @ * : read : /data/**",
            w.git(),
        ),
    ] {
        let card = w.card(
            7,
            &["filesystem(/acme/customer-1/**) @ * : read : /data/**"],
            &[except],
        );
        assert!(
            allows(&w, Some(&me), &[wallet(&card)], &[], &files(target)),
            "{except}"
        );
    }

    let git = "tool(/acme/customer-1/-/shop/prod/git) @ *";
    let tool_wide = [Part {
        verb: verb(Class::Tool, "invoke"),
        target: w.git(),
        resource: ResourcePattern::Any,
    }];
    let open = w.card(8, &[&format!("{git} : invoke : *")], &[]);
    let no_push = w.card(
        9,
        &[&format!("{git} : invoke : *")],
        &[&format!("{git} : invoke : push")],
    );
    let limit = Limit::new(
        LimitTarget::Account(AccountId(Uuid::from_u128(1))),
        vec![w.grant(&format!("{git} : invoke : *"))],
        vec![w.grant(&format!("{git} : invoke : push"))],
    )
    .unwrap();
    assert!(allows(&w, Some(&me), &[wallet(&open)], &[], &tool_wide));
    assert!(!allows(&w, Some(&me), &[wallet(&no_push)], &[], &tool_wide));
    assert!(!allows(
        &w,
        Some(&me),
        &[wallet(&open)],
        &[limit],
        &tool_wide
    ));

    let prove = [Part {
        verb: verb(Class::Network, "prove-identity"),
        target: PartTarget::Account(customer()),
        resource: connect("93.184.216.34", 443).resource,
    }];
    let limit_agent = [Part {
        verb: verb(Class::Agent, "limit"),
        target: w.agent_target(0),
        resource: ResourcePattern::Empty,
    }];
    for (grant, except, parts) in [
        (
            "network(/acme/customer-1) @ * : prove-identity : *",
            "network(/acme/customer-1) @ * : * : *",
            &prove,
        ),
        (
            &format!("agent({id}) @ * : limit :") as &str,
            &format!("agent({id}) @ * : * : *") as &str,
            &limit_agent,
        ),
    ] {
        assert!(
            allows(
                &w,
                Some(&me),
                &[wallet(&w.card(10, &[grant], &[]))],
                &[],
                parts
            ),
            "{grant}"
        );
        assert!(
            !allows(
                &w,
                Some(&me),
                &[wallet(&w.card(11, &[grant], &[except]))],
                &[],
                parts
            ),
            "{except}"
        );
    }

    let card_id = CardId::Stored(Uuid::from_u128(900)).to_string();
    let inspect = [Part {
        verb: verb(Class::Card, "inspect"),
        target: PartTarget::Entity(EntityIdText(w.promise(0, 12))),
        resource: resource(Class::Card, &card_id),
    }];
    for (except, allowed) in [
        (
            "card(/acme/customer-1/-/billing/prod) @ * : inspect : *",
            true,
        ),
        (
            "card(/acme/customer-1/-/shop/prod) @ * : inspect : *",
            false,
        ),
    ] {
        let card = w.card(
            6,
            &["card(/acme/customer-1/**) @ * : inspect : *"],
            &[except],
        );
        assert_eq!(
            allows(&w, Some(&me), &[wallet(&card)], &[], &inspect),
            allowed,
            "{except}"
        );
    }
}

#[test]
fn an_exception_removes_every_request_that_it_may_overlap() {
    let w = world();
    let me = w.agent_pair(0);
    let id = w.id(0);
    let shop = "/acme/customer-1/-/shop/prod";
    let env = || PartTarget::Environment(w.place(SHOP_PROD));
    let oplog = format!("oplog({id}) @ *");
    let rows = [
        (
            format!("kv({shop}) @ *"),
            Class::Kv,
            "read",
            env(),
            "cache.secret",
            "cache.**",
            true,
        ),
        (
            format!("kv({shop}) @ *"),
            Class::Kv,
            "read",
            env(),
            "cache.secret",
            "cache.user-1",
            false,
        ),
        (
            format!("kv({shop}) @ *"),
            Class::Kv,
            "read",
            env(),
            "cache.secret",
            "other.**",
            false,
        ),
        (
            format!("blob({shop}) @ *"),
            Class::Blob,
            "read",
            env(),
            "media.secret",
            "media.**",
            true,
        ),
        (
            format!("blob({shop}) @ *"),
            Class::Blob,
            "read",
            env(),
            "media.secret",
            "other.**",
            false,
        ),
        (
            format!("secret({shop}) @ *"),
            Class::Secret,
            "reveal",
            env(),
            "db.password",
            "db.*",
            true,
        ),
        (
            format!("secret({shop}) @ *"),
            Class::Secret,
            "reveal",
            env(),
            "db.password",
            "api.key",
            false,
        ),
        (
            oplog.clone(),
            Class::Oplog,
            "read",
            w.agent_target(0),
            "start=0:end=100",
            "",
            true,
        ),
        (
            oplog.clone(),
            Class::Oplog,
            "read",
            w.agent_target(0),
            "start=0:end=100",
            "start=50:end=150",
            true,
        ),
        (
            oplog.clone(),
            Class::Oplog,
            "read",
            w.agent_target(0),
            "start=0:end=100",
            "start=100:end=200",
            true,
        ),
        (
            oplog.clone(),
            Class::Oplog,
            "read",
            w.agent_target(0),
            "start=0:end=100",
            "start=200:end=300",
            false,
        ),
        (
            format!("rdbms({shop}) @ *"),
            Class::Rdbms,
            "query",
            env(),
            "shop.public.secrets",
            "database(shop)",
            true,
        ),
        (
            format!("rdbms({shop}) @ *"),
            Class::Rdbms,
            "query",
            env(),
            "shop.public.secrets",
            "shop.public.*",
            true,
        ),
        (
            format!("rdbms({shop}) @ *"),
            Class::Rdbms,
            "query",
            env(),
            "shop.public.secrets",
            "shop.public.orders",
            false,
        ),
        (
            format!("rdbms({shop}) @ *"),
            Class::Rdbms,
            "query",
            env(),
            "shop.public.secrets",
            "database(billing)",
            false,
        ),
        (
            format!("environment.domain-registration({shop}) @ *"),
            Class::EnvironmentDomainRegistration,
            "create",
            env(),
            "*.example.com",
            "api.example.com",
            true,
        ),
        (
            format!("environment.domain-registration({shop}) @ *"),
            Class::EnvironmentDomainRegistration,
            "create",
            env(),
            "shop.example.com",
            "api.example.com",
            false,
        ),
    ];
    for (prefix, class, name, target, except, requested, removed) in rows {
        let part = [Part {
            verb: verb(class, name),
            target,
            resource: resource(class, requested),
        }];
        let open = w.card(20, &[&format!("{prefix} : {name} : *")], &[]);
        let card = w.card(
            21,
            &[&format!("{prefix} : {name} : *")],
            &[&format!("{prefix} : {name} : {except}")],
        );
        assert!(
            allows(&w, Some(&me), &[wallet(&open)], &[], &part),
            "{requested}"
        );
        assert_eq!(
            allows(&w, Some(&me), &[wallet(&card)], &[], &part),
            !removed,
            "{prefix} except {except}, request {requested}"
        );
    }

    let git = "tool(/acme/customer-1/-/shop/prod/git) @ *";
    let no_push = w.card(
        22,
        &[&format!("{git} : invoke : *")],
        &[&format!("{git} : invoke : push")],
    );
    let invoke = |resource| {
        [Part {
            verb: verb(Class::Tool, "invoke"),
            target: w.git(),
            resource,
        }]
    };
    assert!(!allows(
        &w,
        Some(&me),
        &[wallet(&no_push)],
        &[],
        &invoke(ResourcePattern::Tool(ToolResourcePattern::AnyInvocation))
    ));
    assert!(allows(
        &w,
        Some(&me),
        &[wallet(&no_push)],
        &[],
        &invoke(opaque_status())
    ));

    let account = "account(/acme/customer-1) @ *";
    let no_postpaid = w.card(
        23,
        &[&format!("{account} : * : *")],
        &[&format!("{account} : * : postpaid")],
    );
    for (name, requested, allowed) in [
        ("update", "", true),
        ("set-spend-mode", "prepaid", true),
        ("set-spend-mode", "postpaid", false),
    ] {
        let part = [Part {
            verb: verb(Class::Account, name),
            target: PartTarget::Account(customer()),
            resource: resource(Class::Account, requested),
        }];
        assert_eq!(
            allows(&w, Some(&me), &[wallet(&no_postpaid)], &[], &part),
            allowed,
            "{name} {requested}"
        );
    }
}

#[test]
fn an_exception_removes_only_for_the_principals_its_recipient_admits() {
    let w = world();
    let (id0, id1) = (w.id(0), w.id(1));
    let owner = "agent(/acme/customer-1/-/shop/prod)";
    let source = w.card(
        1,
        &[&format!("{owner} @ * : invoke : *")],
        &[&format!("{owner} @ {id0} : invoke : *")],
    );
    let mut child = w.card(2, &[&format!("{owner} @ {id1} : invoke : *")], &[]);
    child.ancestors = vec![source.id.clone()];
    assert!(matches!(
        source.contains(&child, &w),
        Err(ContainmentError::ExceptNotKept { .. })
    ));
    let parts = [w.invoke(0)];
    let (agent_0, agent_1) = (w.agent_pair(0), w.agent_pair(1));
    assert!(allows(&w, Some(&agent_1), &[wallet(&source)], &[], &parts));
    assert!(allows(&w, Some(&agent_1), &[wallet(&child)], &[], &parts));
    assert!(!allows(&w, Some(&agent_0), &[wallet(&source)], &[], &parts));

    let except_for = |recipient: &str| {
        w.card(
            3,
            &[&format!("{owner} @ * : invoke : *")],
            &[&format!("{owner} @ {recipient} : invoke : *")],
        )
    };
    for (recipient, allowed) in [
        ("/acme/customer-1/-/shop/prod/Worker(*)", true),
        ("/acme/customer-1/-/shop/prod/Support(*)", false),
        ("?env/Worker(*)", true),
        ("?env/Support(*)", false),
        ("?agent", false),
    ] {
        assert_eq!(
            allows(
                &w,
                Some(&agent_0),
                &[wallet(&except_for(recipient))],
                &[],
                &parts
            ),
            allowed,
            "{recipient}"
        );
    }
    for (id, allowed) in [(&id1, true), (&id0, false)] {
        let mut unrecorded = except_for(id);
        unrecorded.except[0].agent_fingerprints.clear();
        let child = unrecorded
            .narrow_for(&agent_0, CardId::Stored(Uuid::from_u128(5)), at(NOW), &w)
            .unwrap();
        for card in [&unrecorded, &child] {
            assert_eq!(
                allows(&w, Some(&agent_0), &[wallet(card)], &[], &parts),
                allowed,
                "{id} without a recorded lifetime"
            );
        }
    }
    assert!(!allows(&w, None, &[wallet(&except_for("*"))], &[], &parts));
    assert!(allows(&w, None, &[wallet(&except_for(&id0))], &[], &parts));

    let person: Pair = PERSON.parse().unwrap();
    let workers = except_for("?env/Worker(*)");
    let golem_only = workers
        .derive(
            Derivation {
                grants: vec![w.grant(&format!("{owner} @ * : invoke : *"))],
                except: vec![w.grant(&format!("{owner} @ (\"{GOLEM}\",*) : invoke : *"))],
                ..Derivation::default()
            },
            CardId::Stored(Uuid::from_u128(4)),
            at(NOW),
            &w,
        )
        .unwrap();
    for (principal, by_workers, by_golem_only) in [
        (&person, true, true),
        (&agent_0, true, false),
        (&agent_1, false, false),
    ] {
        for (card, allowed) in [(&workers, by_workers), (&golem_only, by_golem_only)] {
            assert_eq!(
                allows(&w, Some(principal), &[wallet(card)], &[], &parts),
                allowed,
                "{principal:?}"
            );
        }
    }
}

#[test]
fn an_exception_whose_owner_placeholder_has_no_value_removes_the_whole_class() {
    let w = world();
    let tool = w.tool_pair(SHOP_PROD, "git");
    let staging = [w.invoke(2)];
    let except = |owner: &str| {
        w.card(
            1,
            &["agent(/acme/**) @ * : invoke : *"],
            &[&format!("agent({owner}) @ * : invoke : *")],
        )
    };
    // A tool has no `?agent`, so this exception removes every agent for it. `?env` is the
    // tool's environment, and the agent lives in another one.
    assert!(!allows(
        &w,
        Some(&tool),
        &[wallet(&except("?agent"))],
        &[],
        &staging
    ));
    assert!(allows(
        &w,
        Some(&tool),
        &[wallet(&except("?env"))],
        &[],
        &staging
    ));
}

#[test]
fn a_limit_grant_whose_placeholder_has_no_value_allows_nothing() {
    let w = world();
    let account = w.account_pair(0);
    let id = w.id(0);
    let card = w.card(
        1,
        &[&format!(
            "filesystem({id}) @ /acme/customer-1 : read : /data/**"
        )],
        &[],
    );
    let parts = [w.files(0, "read", "/data/x")];
    let target = LimitTarget::Account(AccountId(Uuid::from_u128(1)));
    let limit = |grants: &[&str]| {
        Limit::new(
            target.clone(),
            grants.iter().map(|text| w.grant(text)).collect(),
            vec![],
        )
        .unwrap()
    };
    let candidates = [wallet(&card)];
    assert!(allows(&w, Some(&account), &candidates, &[], &parts));
    assert!(!allows(
        &w,
        Some(&account),
        &candidates,
        &[limit(&["filesystem(?agent) @ * : read : /data/**"])],
        &parts
    ));
    assert!(allows(
        &w,
        Some(&account),
        &candidates,
        &[limit(&[
            "filesystem(/acme/customer-1/**) @ * : read : /data/**"
        ])],
        &parts
    ));
    assert!(!allows(
        &w,
        Some(&account),
        &candidates,
        &[limit(&[])],
        &parts
    ));
}

#[test]
fn courtesy_cards_give_an_anonymous_caller_no_network_secret_or_identity_authority() {
    let w = world();
    let shop = w.place(SHOP_PROD);
    let courtesy = w.card(
        1,
        &[
            "agent(/acme/customer-1/-/shop/prod/Support(*)) @ * : invoke : *",
            "network(/acme/customer-1) @ * : * : *",
            "network(/acme/customer-1) @ * : prove-identity : *",
            "secret(/acme/customer-1/-/shop/prod) @ * : reveal : *",
            "principal-secret(/acme/customer-1/-/shop/prod) @ * : hold : *",
            "application(/acme/customer-1) @ * : assert-identity : *",
        ],
        &[],
    );
    let parts = [
        connect("93.184.216.34", 443),
        Part {
            verb: verb(Class::Network, "prove-identity"),
            target: PartTarget::Account(customer()),
            resource: connect("93.184.216.34", 443).resource,
        },
        Part {
            verb: verb(Class::Secret, "reveal"),
            target: PartTarget::Environment(shop.clone()),
            resource: resource(Class::Secret, "api.key"),
        },
        Part {
            verb: verb(Class::PrincipalSecret, "hold"),
            target: PartTarget::Environment(shop.clone()),
            resource: resource(Class::PrincipalSecret, "tokens.a"),
        },
        Part {
            verb: verb(Class::Application, "assert-identity"),
            target: PartTarget::Account(customer()),
            resource: resource(Class::Application, "shop"),
        },
    ];
    let as_courtesy = [Candidate {
        card: &courtesy,
        provenance: Provenance::Courtesy,
    }];
    assert!(allows(&w, None, &as_courtesy, &[], &[w.invoke(0)]));
    let account = w.account_pair(0);
    let token = token_for(&courtesy, 1);
    let as_token = [Candidate {
        card: &courtesy,
        provenance: Provenance::Token(&token),
    }];
    for part in &parts {
        let part = std::slice::from_ref(part);
        assert!(!allows(&w, None, &as_courtesy, &[], part), "{part:?}");
        assert!(
            allows(&w, Some(&account), &as_courtesy, &[], part),
            "{part:?}"
        );
        assert!(allows(&w, None, &as_token, &[], part), "{part:?}");
    }
}

#[test]
fn source_network_conditions_admit_only_the_range_and_give_no_execution_authority() {
    let w = world();
    let me = w.agent_pair(0);
    let mut card = w.card(
        1,
        &["agent(/acme/customer-1/-/shop/prod/Worker(*)) @ * : invoke : *"],
        &[],
    );
    card.conditions = vec![Condition::SourceNetworks(vec![network("10.1.0.0/16")])];
    let plain = w.card(
        2,
        &["agent(/acme/customer-1/-/shop/prod/Worker(*)) @ * : invoke : *"],
        &[],
    );
    let parts = [w.invoke(1)];
    let facts = Facts::of(&w);
    let decide = |card: &Card, mode| {
        matches!(
            run(&w, &facts, Some(&me), &[wallet(card)], &[], &parts, mode),
            Evaluation::Allow(_)
        )
    };
    assert!(decide(&card, request(Some("10.1.255.254"))));
    assert!(decide(&card, request(Some("::ffff:10.1.0.1"))));
    assert!(!decide(&card, request(Some("10.2.0.1"))));
    assert!(!decide(&card, request(None)));
    assert!(!decide(&card, Mode::Execution));
    assert!(decide(&plain, Mode::Execution));
    let mut mapped = card.clone();
    mapped.conditions = vec![Condition::SourceNetworks(vec![network(
        "::ffff:10.1.0.0/112",
    )])];
    assert!(decide(&mapped, request(Some("10.1.0.1"))));
    assert!(decide(&mapped, request(Some("::ffff:10.1.0.1"))));
    assert!(!decide(&mapped, request(Some("10.2.0.1"))));
    let mut ipv6 = card.clone();
    ipv6.conditions = vec![Condition::SourceNetworks(vec![network("::/0")])];
    assert!(decide(&ipv6, request(Some("2001:db8::1"))));
    assert!(!decide(&ipv6, request(Some("::ffff:192.0.2.1"))));
    assert!(!decide(&ipv6, request(Some("192.0.2.1"))));

    let mut token = token_for(&plain, 1);
    token.source_networks = vec![network("192.0.2.0/24")];
    let as_token = [Candidate {
        card: &plain,
        provenance: Provenance::Token(&token),
    }];
    let decide = |mode| {
        matches!(
            run(&w, &facts, None, &as_token, &[], &parts, mode),
            Evaluation::Allow(_)
        )
    };
    assert!(decide(request(Some("192.0.2.7"))));
    assert!(!decide(request(Some("192.0.3.7"))));
    assert!(!decide(Mode::Execution));
}

#[test]
fn an_unauthenticated_presenter_carries_no_presenter_limits() {
    let w = world();
    let agent = w.agent_pair(0);
    let mut card = w.card(
        1,
        &["agent(/acme/customer-1/-/shop/prod/Worker(*)) @ * : invoke : *"],
        &[],
    );
    card.token_permission = true;
    let mut token = token_for(&card, 1);
    token.maker = Some(agent.clone());
    let limit = Limit::new(
        LimitTarget::Agent {
            agent_id: w.agents[0].id,
            fingerprint: w.agents[0].fingerprint,
        },
        vec![],
        vec![],
    )
    .unwrap();
    let presented = [Candidate {
        card: &card,
        provenance: Provenance::Token(&token),
    }];
    let parts = [w.invoke(1)];
    let facts = Facts::of(&w);
    assert_eq!(
        support_ids(&run(
            &w,
            &facts,
            None,
            &presented,
            &[],
            &parts,
            request(None)
        )),
        vec![(card.id.clone(), Some(token.id))]
    );
    assert!(!allows(
        &w,
        Some(&agent),
        &presented,
        std::slice::from_ref(&limit),
        &parts
    ));
}

#[test]
fn installing_a_card_with_placeholders_gives_each_holder_its_own_child() {
    let w = world();
    let source = w.card(
        1,
        &["filesystem(?agent) @ /acme/customer-1/-/shop/*/Support(*) : read : /data/**"],
        &[],
    );
    let unchanged = source.clone();
    let first = source
        .narrow_for(
            &w.agent_pair(0),
            CardId::Stored(Uuid::from_u128(10)),
            at(NOW),
            &w,
        )
        .unwrap();
    let second = source
        .narrow_for(
            &w.agent_pair(2),
            CardId::Stored(Uuid::from_u128(11)),
            at(NOW),
            &w,
        )
        .unwrap();
    assert_eq!(source, unchanged);
    assert_ne!(first.grants, second.grants);
    assert_eq!(first.ancestors, vec![source.id.clone()]);
    assert_eq!(
        source
            .narrow_for(
                &w.agent_pair(1),
                CardId::Stored(Uuid::from_u128(12)),
                at(NOW),
                &w
            )
            .unwrap_err(),
        ContainmentError::NotAdmitted
    );
    let mut revoked = source.clone();
    revoked.revoked_at = Some(at(NOW - 1));
    let with_end = |end: u64| {
        let mut card = source.clone();
        card.bounds.push(Bound::Time(at(end)));
        card
    };
    for (card, live) in [
        (revoked, false),
        (with_end(NOW), false),
        (with_end(NOW + 1), true),
    ] {
        let child = card.narrow_for(
            &w.agent_pair(0),
            CardId::Stored(Uuid::from_u128(13)),
            at(NOW),
            &w,
        );
        if live {
            assert!(child.is_ok());
        } else {
            assert_eq!(child.unwrap_err(), ContainmentError::SourceEnded);
        }
    }

    let person = Pair::new("https://login.example", "alice");
    let private = w.card(
        2,
        &["filesystem(/acme/**) @ * : read : /data/**"],
        &["filesystem(?agent) @ * : read : /data/private/**"],
    );
    assert_eq!(
        private
            .narrow_for(&person, CardId::Stored(Uuid::from_u128(14)), at(NOW), &w)
            .unwrap_err(),
        ContainmentError::PlaceholderHasNoValue
    );
    let workers_only = w.card(
        3,
        &["filesystem(/acme/**) @ * : read : /data/**"],
        &["filesystem(?agent) @ /acme/customer-1/-/shop/*/Worker(*) : read : /data/private/**"],
    );
    for (n, removed) in [(0, false), (1, true)] {
        let holder = w.agent_pair(n);
        let child = workers_only
            .narrow_for(&holder, CardId::Stored(Uuid::from_u128(15)), at(NOW), &w)
            .unwrap();
        assert_eq!(child.except.len(), 1, "agent {n}");
        assert!(
            child
                .except
                .iter()
                .all(|except| !except.to_string().contains('?'))
        );
        let hidden = [w.files(n, "read", "/data/private/x")];
        for card in [&workers_only, &child] {
            assert_eq!(
                allows(&w, Some(&holder), &[wallet(card)], &[], &hidden),
                !removed,
                "agent {n}"
            );
        }
    }

    let id0 = w.id(0);
    let mut earlier_lifetime = w.card(
        4,
        &["agent(/acme/customer-1/-/shop/prod) @ * : invoke : *"],
        &[&format!("agent({id0}) @ * : invoke : *")],
    );
    earlier_lifetime.except[0]
        .agent_fingerprints
        .insert(w.agents[0].id, AgentFingerprint(Uuid::from_u128(999)));
    let holder = w.agent_pair(0);
    let child = earlier_lifetime
        .narrow_for(&holder, CardId::Stored(Uuid::from_u128(16)), at(NOW), &w)
        .unwrap();
    for (n, allowed) in [(0, false), (1, true)] {
        for card in [&earlier_lifetime, &child] {
            assert_eq!(
                allows(&w, Some(&holder), &[wallet(card)], &[], &[w.invoke(n)]),
                allowed,
                "agent {n}"
            );
        }
    }

    let own_private = [w.files(0, "read", "/data/private/x")];
    let mut earlier_recipient = w.card(
        5,
        &["filesystem(/acme/**) @ * : read : /data/**"],
        &[&format!(
            "filesystem(?agent) @ {id0} : read : /data/private/**"
        )],
    );
    earlier_recipient.except[0]
        .agent_fingerprints
        .insert(w.agents[0].id, AgentFingerprint(Uuid::from_u128(999)));
    assert!(allows(
        &w,
        Some(&holder),
        &[wallet(&earlier_recipient)],
        &[],
        &own_private
    ));
    assert_eq!(
        earlier_recipient
            .narrow_for(&holder, CardId::Stored(Uuid::from_u128(17)), at(NOW), &w)
            .unwrap_err(),
        ContainmentError::AgentLifetimeConflict
    );
    let git = w.tool_pair(SHOP_PROD, "git");
    assert!(allows(
        &w,
        Some(&git),
        &[wallet(&workers_only)],
        &[],
        &own_private
    ));
    assert_eq!(
        workers_only
            .narrow_for(&git, CardId::Stored(Uuid::from_u128(18)), at(NOW), &w)
            .unwrap_err(),
        ContainmentError::PlaceholderHasNoValue
    );
    let shop = "agent(/acme/customer-1/-/shop/prod)";
    let env_workers = w.card(
        7,
        &[&format!("{shop} @ * : invoke : *")],
        &[&format!("{shop} @ ?env/Worker(*) : invoke : *")],
    );
    for (n, allowed) in [(0, true), (1, false)] {
        let holder = w.agent_pair(n);
        let child = env_workers
            .narrow_for(&holder, CardId::Stored(Uuid::from_u128(20)), at(NOW), &w)
            .unwrap();
        assert_eq!(
            child.except[0].to_string(),
            format!("{shop} @ /acme/customer-1/-/shop/prod/Worker(*) : invoke : *"),
            "agent {n}"
        );
        for card in [&env_workers, &child] {
            assert_eq!(
                allows(&w, Some(&holder), &[wallet(card)], &[], &[w.invoke(0)]),
                allowed,
                "agent {n}"
            );
        }
    }
    assert_eq!(
        env_workers
            .narrow_for(&person, CardId::Stored(Uuid::from_u128(21)), at(NOW), &w)
            .unwrap_err(),
        ContainmentError::PlaceholderHasNoValue
    );
    let tool_self = w.card(
        6,
        &["filesystem(/acme/**) @ * : read : /data/**"],
        &["filesystem({ self }) @ * : read : /data/private/**"],
    );
    let child = tool_self
        .narrow_for(&git, CardId::Stored(Uuid::from_u128(19)), at(NOW), &w)
        .unwrap();
    assert!(!child.except[0].to_string().contains("{ self }"));
    let tool_private = [Part {
        verb: verb(Class::Filesystem, "read"),
        target: w.git(),
        resource: resource(Class::Filesystem, "/data/private/x"),
    }];
    for card in [&tool_self, &child] {
        assert!(!allows(&w, Some(&git), &[wallet(card)], &[], &tool_private));
    }

    let (me, other) = (w.agent_pair(0), w.agent_pair(2));
    let own = [w.files(0, "read", "/data/x")];
    let theirs = [w.files(2, "read", "/data/x")];
    assert!(allows(&w, Some(&me), &[wallet(&first)], &[], &own));
    assert!(!allows(&w, Some(&me), &[wallet(&first)], &[], &theirs));
    assert!(!allows(&w, Some(&other), &[wallet(&first)], &[], &theirs));
    assert!(allows(&w, Some(&other), &[wallet(&second)], &[], &theirs));
    assert!(allows(
        &w,
        Some(&me),
        &[Candidate {
            card: &source,
            provenance: Provenance::Initial,
        }],
        &[],
        &own
    ));
}

#[test]
fn a_recipient_narrows_to_the_exact_receiver_and_derivation_keeps_placeholders() {
    let w = world();
    let source = w.card(
        1,
        &["filesystem(?agent) @ /acme/customer-1/-/shop/*/Support(*) : read : /data/**"],
        &[],
    );
    let child = source
        .narrow_for(
            &w.agent_pair(0),
            CardId::Stored(Uuid::from_u128(10)),
            at(NOW),
            &w,
        )
        .unwrap();
    let id = w.id(0);
    assert_eq!(
        child.grants[0].to_string(),
        format!("filesystem({id}) @ {id} : read : /data/**")
    );
    assert!(child.grants[0].admits(&w.agent_pair(0), &w));
    assert!(!child.grants[0].admits(&w.agent_pair(2), &w));

    let derived = source
        .derive(
            Derivation {
                grants: vec![w.grant(
                    "filesystem(?agent) @ /acme/customer-1/-/shop/prod/Support(*) : read : /data/a/**",
                )],
                ..Derivation::default()
            },
            CardId::Stored(Uuid::from_u128(20)),
            at(NOW),
            &w,
        )
        .unwrap();
    assert_eq!(derived.grants[0].owner(), &OwnerPattern::HolderAgent);
}

fn opaque_status() -> ResourcePattern {
    ResourcePattern::Tool(ToolResourcePattern::Request(ToolInvocation {
        command_path: vec![ToolIdentifier("status".into())],
        flags: vec![CanonicalToolFlag {
            name: ToolIdentifier("cwd".into()),
            value: Some(ToolInvocationValue::Opaque),
        }],
        positionals: vec![],
    }))
}

#[test]
fn tools_and_agents_evaluate_the_same_way() {
    let w = world();
    let part = [Part {
        verb: verb(Class::Tool, "invoke"),
        target: PartTarget::Tool {
            environment: w.place(SHOP_PROD),
            tool_name: ToolName::try_from("git").unwrap(),
        },
        resource: opaque_status(),
    }];
    let outcome = |principal: &Pair, allow: &str, except: Option<&str>| {
        let tool = "tool(/acme/customer-1/-/shop/prod/git) @ *";
        let card = w.card(
            1,
            &[&format!("{tool} : invoke : {allow}")],
            &except
                .map(|except| format!("{tool} : invoke : {except}"))
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        );
        allows(&w, Some(principal), &[wallet(&card)], &[], &part)
    };
    for principal in [w.agent_pair(0), w.tool_pair(SHOP_PROD, "deploy")] {
        assert!(outcome(&principal, "status", None));
        assert!(!outcome(&principal, "status --cwd=/workspace/**", None));
        assert!(!outcome(
            &principal,
            "status",
            Some("status --cwd=/private/**")
        ));
        assert!(outcome(
            &principal,
            "status",
            Some("commit --cwd=/private/**")
        ));
    }
}

#[test]
fn a_recorded_fingerprint_reaches_only_its_own_lifetime() {
    let w = world();
    let me = w.agent_pair(1);
    let exact = w.card(1, &[&format!("agent({}) @ * : invoke : *", w.id(0))], &[]);
    let typed = w.card(
        2,
        &["agent(/acme/customer-1/-/shop/prod/Support(*)) @ * : invoke : *"],
        &[],
    );
    let successor = AgentFingerprint(Uuid::from_u128(999));
    let invoke = |fingerprint| {
        [Part {
            verb: verb(Class::Agent, "invoke"),
            target: PartTarget::Agent {
                agent_id: w.agents[0].id,
                fingerprint,
                place: w.agent(&w.agents[0].id).unwrap(),
            },
            resource: resource(Class::Agent, "answer"),
        }]
    };
    let current = Some(w.agents[0].fingerprint);
    assert!(allows(
        &w,
        Some(&me),
        &[wallet(&exact)],
        &[],
        &invoke(current)
    ));
    let facts = Facts::of(&w);
    assert_eq!(
        run(
            &w,
            &facts,
            Some(&me),
            &[wallet(&exact)],
            &[],
            &invoke(Some(successor)),
            request(None)
        ),
        Evaluation::Deny(Refusal::NotCovered { part: 0 })
    );
    assert!(!allows(
        &w,
        Some(&me),
        &[wallet(&exact)],
        &[],
        &invoke(None)
    ));
    for fingerprint in [current, Some(successor), None] {
        assert!(allows(
            &w,
            Some(&me),
            &[wallet(&typed)],
            &[],
            &invoke(fingerprint)
        ));
    }

    let mut bound = typed.clone();
    bound.bounds = vec![Bound::Agent {
        agent_id: w.agents[0].id,
        fingerprint: w.agents[0].fingerprint,
    }];
    let decide = |lifetime| {
        let facts = Facts {
            lifetimes: vec![(w.agents[0].id, lifetime)],
            ..Facts::of(&w)
        };
        matches!(
            run(
                &w,
                &facts,
                Some(&me),
                &[wallet(&bound)],
                &[],
                &invoke(Some(successor)),
                request(None)
            ),
            Evaluation::Allow(_)
        )
    };
    assert!(decide(current));
    assert!(!decide(None));
    assert!(!decide(Some(successor)));
}

#[test]
fn type_wide_owners_and_recipients_match_by_metadata() {
    let mut w = world();
    let chat = w.add_chat_agent();
    assert_eq!(w.agents[chat].id.type_tag(), w.agents[0].id.type_tag());
    let owner = w.card(
        1,
        &["agent(/acme/customer-1/-/shop/prod/Chat(*)) @ * : invoke : *"],
        &[],
    );
    let me = w.agent_pair(1);
    assert!(allows(
        &w,
        Some(&me),
        &[wallet(&owner)],
        &[],
        &[w.invoke(chat)]
    ));
    assert!(!allows(
        &w,
        Some(&me),
        &[wallet(&owner)],
        &[],
        &[w.invoke(0)]
    ));

    let recipient = w.card(
        2,
        &["agent(/acme/customer-1/-/shop/prod/Worker(*)) @ /acme/customer-1/-/shop/prod/Support(*) : invoke : *"],
        &[],
    );
    let parts = [w.invoke(1)];
    assert!(allows(
        &w,
        Some(&w.agent_pair(0)),
        &[wallet(&recipient)],
        &[],
        &parts
    ));
    assert!(!allows(
        &w,
        Some(&w.agent_pair(chat)),
        &[wallet(&recipient)],
        &[],
        &parts
    ));
}

#[test]
fn a_new_agent_matches_by_the_place_in_its_part() {
    let w = world();
    let account = w.account_pair(0);
    let card = w.card(
        1,
        &["agent(/acme/customer-1/-/shop/prod/Report(*)) @ /acme/customer-1 : create : *"],
        &[],
    );
    let new_agent = AgentId::from_parts(7, 77);
    assert!(w.agent(&new_agent).is_none());
    let create = |agent_type: &str| {
        [Part {
            verb: verb(Class::Agent, "create"),
            target: PartTarget::Agent {
                agent_id: new_agent,
                fingerprint: None,
                place: AgentPlace {
                    environment: w.place(SHOP_PROD),
                    agent_type: AgentTypeName(agent_type.into()),
                },
            },
            resource: resource(Class::Agent, "*"),
        }]
    };
    assert!(allows(
        &w,
        Some(&account),
        &[wallet(&card)],
        &[],
        &create("Report")
    ));
    assert!(!allows(
        &w,
        Some(&account),
        &[wallet(&card)],
        &[],
        &create("Support")
    ));
}

#[test]
fn an_authenticated_principal_that_the_directory_cannot_place_is_rejected() {
    let w = world();
    let card = w.card(
        1,
        &["agent(/acme/customer-1/-/shop/prod/Worker(*)) @ * : invoke : *"],
        &[],
    );
    let unknown = Pair::new(
        GOLEM,
        GolemSubject::Agent {
            agent_id: AgentId::from_parts(7, 88).as_uuid(),
            fingerprint: AgentFingerprint(Uuid::from_u128(288)),
        }
        .to_string(),
    );
    let malformed = Pair::new(GOLEM, "agent:not-an-agent");
    let parts = [w.invoke(1)];
    let facts = Facts::of(&w);
    for principal in [&unknown, &malformed] {
        assert_eq!(
            run(
                &w,
                &facts,
                Some(principal),
                &[wallet(&card)],
                &[],
                &parts,
                request(None)
            ),
            Evaluation::Deny(Refusal::Error(EvaluationError::UnplacedPrincipal)),
            "{principal}"
        );
    }
    let person: Pair = PERSON.parse().unwrap();
    assert!(allows(&w, Some(&person), &[wallet(&card)], &[], &parts));
    assert!(allows(&w, None, &[wallet(&card)], &[], &parts));
}

#[test]
fn own_cards_support_a_part_before_presented_tokens_and_courtesy_cards() {
    let w = world();
    let person: Pair = PERSON.parse().unwrap();
    let facts = Facts::of(&w);
    let support = "agent(/acme/customer-1/-/shop/prod/Support(*))";
    let worker = "agent(/acme/customer-1/-/shop/prod/Worker(*))";
    let own = w.card(1, &[&format!("{support} @ {PERSON} : invoke : *")], &[]);
    let shared = w.card(
        2,
        &[
            &format!("{support} @ * : invoke : *"),
            &format!("{worker} @ * : invoke : *"),
        ],
        &[],
    );
    let mut token = token_for(&shared, 1);
    token.session = Some(SessionRef("s1".into()));
    let courtesy = w.card(3, &[&format!("{support} @ * : invoke : *")], &[]);
    let presented = [
        Candidate {
            card: &shared,
            provenance: Provenance::Token(&token),
        },
        Candidate {
            card: &courtesy,
            provenance: Provenance::Courtesy,
        },
    ];
    let candidates = [presented[0], presented[1], wallet(&own)];
    let on_support = [w.invoke(0)];
    let on_both = [w.invoke(0), w.invoke(1)];
    let supports_of = |candidates: &[Candidate<'_>], parts: &[Part]| {
        support_ids(&run(
            &w,
            &facts,
            Some(&person),
            candidates,
            &[],
            parts,
            request(None),
        ))
    };

    assert_eq!(
        supports_of(&candidates, &on_support),
        vec![(own.id.clone(), None)]
    );
    assert_eq!(
        supports_of(&candidates, &on_both),
        vec![(own.id.clone(), None), (shared.id.clone(), Some(token.id))]
    );
    assert_eq!(
        supports_of(&presented, &on_support),
        vec![
            (shared.id.clone(), Some(token.id)),
            (courtesy.id.clone(), None)
        ]
    );

    // The creation card follows the supports: the own card alone admits it, and the
    // session-bound token is refused only where it is needed.
    let issue_on = |candidates: &[Candidate<'_>]| {
        let Evaluation::Allow(supports) = run(
            &w,
            &facts,
            Some(&person),
            candidates,
            &[],
            &on_support,
            request(None),
        ) else {
            panic!("denied")
        };
        CreationRecord::issue(
            CreationIssuance {
                entity: EntityRef::Promise(EntityIdText("promise-1".into())),
                issuance: 0,
                creator: Some(person.clone()),
                creating_instance: None,
                grants: vec![],
                except: vec![],
                bounds: vec![],
                conditions: vec![],
                expires_in: None,
            },
            &supports,
            at(NOW),
        )
        .map(|record| record.bounds)
    };
    assert_eq!(issue_on(&candidates), Ok(vec![]));
    assert_eq!(issue_on(&presented), Err(CreationError::SessionBoundToken));

    // Every presented card is still matched, so an error in its match denies, also where an
    // own card covers the part.
    let (named, other) = (
        CardId::Stored(Uuid::from_u128(600)),
        CardId::Stored(Uuid::from_u128(601)),
    );
    let revoke = |id: &CardId| format!("card(/acme/customer-1) @ * : revoke : {id}");
    let own_revoker = w.card(4, &[&revoke(&named)], &[]);
    let shared_revoker = w.card(5, &[&revoke(&other)], &[]);
    let revoker_token = token_for(&shared_revoker, 2);
    let candidates = [
        Candidate {
            card: &shared_revoker,
            provenance: Provenance::Token(&revoker_token),
        },
        wallet(&own_revoker),
    ];
    let revoke_named = [Part {
        verb: verb(Class::Card, "revoke"),
        target: PartTarget::Account(customer()),
        resource: ResourcePattern::Card(named.clone()),
    }];
    let revoke_with = |facts: &Facts| {
        run(
            &w,
            facts,
            Some(&person),
            &candidates,
            &[],
            &revoke_named,
            request(None),
        )
    };
    assert!(matches!(
        revoke_with(&facts),
        Evaluation::Deny(Refusal::Error(EvaluationError::Observation(_)))
    ));
    let known = Facts {
        card_ancestors: vec![(named.clone(), vec![other.clone()])],
        ..Facts::of(&w)
    };
    assert_eq!(
        support_ids(&revoke_with(&known)),
        vec![(own_revoker.id.clone(), None)]
    );
}

#[test]
fn supports_carry_the_full_ancestry_and_the_presenting_token() {
    let w = world();
    let person: Pair = PERSON.parse().unwrap();
    let mut own = w.card(
        1,
        &[&format!(
            "agent(/acme/customer-1/-/shop/prod/Support(*)) @ {PERSON} : invoke : *"
        )],
        &[],
    );
    own.ancestors = (100..105)
        .map(|n| CardId::Stored(Uuid::from_u128(n)))
        .collect();
    let mut shared = w.card(
        2,
        &["agent(/acme/customer-1/-/shop/prod/Worker(*)) @ * : invoke : *"],
        &[],
    );
    shared.ancestors = vec![CardId::Stored(Uuid::from_u128(200))];
    let token = token_for(&shared, 1);
    let candidates = [
        wallet(&own),
        Candidate {
            card: &shared,
            provenance: Provenance::Token(&token),
        },
    ];
    let parts = [w.invoke(1), w.invoke(0)];
    let facts = Facts::of(&w);
    let Evaluation::Allow(supports) = run(
        &w,
        &facts,
        Some(&person),
        &candidates,
        &[],
        &parts,
        request(None),
    ) else {
        panic!("denied")
    };
    assert_eq!(
        supports,
        vec![
            Support {
                card: &shared,
                token: Some(&token),
            },
            Support {
                card: &own,
                token: None,
            },
        ]
    );
    assert_eq!(supports[1].card.ancestors.len(), 5);

    let revoked = Facts {
        revoked: vec![CardId::Stored(Uuid::from_u128(103))],
        ..Facts::of(&w)
    };
    assert_eq!(
        run(
            &w,
            &revoked,
            Some(&person),
            &candidates,
            &[],
            &parts,
            request(None)
        ),
        Evaluation::Deny(Refusal::NotCovered { part: 1 })
    );
}

fn invocation_of(world: &World, n: usize, id: u128) -> InvocationRef {
    InvocationRef::Agent {
        agent_id: world.agents[n].id,
        fingerprint: world.agents[n].fingerprint,
        invocation_id: InvocationId(Uuid::from_u128(id)),
    }
}

fn tool_invocation(tool_name: &str, id: u128) -> InvocationRef {
    InvocationRef::Tool {
        environment_id: EnvironmentId(Uuid::from_u128(100 + SHOP_PROD as u128)),
        tool_name: ToolName::try_from(tool_name).unwrap(),
        invocation_id: InvocationId(Uuid::from_u128(id)),
    }
}

/// The child that attaching a card with `grants` installs in the wallet of `invocation`.
fn lent_child(world: &World, invocation: &InvocationRef, grants: &[&str]) -> Card {
    Card {
        id: CardId::Lent {
            invocation: invocation.clone(),
            ordinal: 0,
        },
        bounds: vec![Bound::Invocation(invocation.clone())],
        confinement: Some(invocation.clone()),
        ..world.card(0, grants, &[])
    }
}

fn confined(card: Card, invocation: &InvocationRef) -> Card {
    Card {
        confinement: Some(invocation.clone()),
        ..card
    }
}

fn run_in<'a>(
    world: &World,
    facts: &Facts,
    principal: &'a Pair,
    candidates: &'a [Candidate<'a>],
    invocation: &'a InvocationWallet,
    limits: &'a [Limit],
    parts: &'a [Part],
) -> Evaluation<'a> {
    evaluate(
        &Check {
            principal: Some(principal),
            candidates,
            invocation: Some(invocation),
            limits,
            parts,
            mode: Mode::Execution,
            now: at(NOW),
        },
        world,
        facts,
    )
}

#[test]
fn the_invocation_wallet_supports_only_what_the_principal_does_not_cover() {
    let w = world();
    let facts = Facts::of(&w);
    let me = w.agent_pair(0);
    let id = w.id(0);
    let i7 = invocation_of(&w, 0, 7);
    let own = w.card(
        1,
        &[&format!("filesystem({id}) @ {id} : read : /data/**")],
        &[],
    );
    let child = lent_child(
        &w,
        &i7,
        &[&format!("filesystem({id}) @ {id} : * : /data/**")],
    );
    let lent = InvocationWallet::new(i7, Some(child.clone()), vec![], vec![]).unwrap();
    let candidates = [wallet(&own)];
    let read = [w.files(0, "read", "/data/x")];
    let write = [w.files(0, "write", "/data/x")];

    assert_eq!(
        support_ids(&run_in(&w, &facts, &me, &candidates, &lent, &[], &read)),
        vec![(own.id.clone(), None)]
    );
    assert_eq!(
        support_ids(&run_in(&w, &facts, &me, &candidates, &lent, &[], &write)),
        vec![(child.id.clone(), None)]
    );
    assert_eq!(
        support_ids(&run_in(&w, &facts, &me, &[], &lent, &[], &read)),
        vec![(child.id.clone(), None)]
    );
    assert_eq!(
        run(
            &w,
            &facts,
            Some(&me),
            &candidates,
            &[],
            &write,
            Mode::Execution
        ),
        Evaluation::Deny(Refusal::NotCovered { part: 0 })
    );

    let deploy = w.tool_pair(SHOP_PROD, "deploy");
    let git = "tool(/acme/customer-1/-/shop/prod/git) @ *";
    let tool_own = w.card(3, &[&format!("{git} : invoke : status")], &[]);
    let installed = w.card(4, &[&format!("{git} : invoke : *")], &[]);
    let tool_lent = InvocationWallet::new(
        tool_invocation("deploy", 9),
        None,
        vec![installed.clone()],
        vec![],
    )
    .unwrap();
    let status = [Part {
        verb: verb(Class::Tool, "invoke"),
        target: w.git(),
        resource: opaque_status(),
    }];
    assert_eq!(
        support_ids(&run_in(
            &w,
            &facts,
            &deploy,
            &[wallet(&tool_own)],
            &tool_lent,
            &[],
            &status
        )),
        vec![(tool_own.id.clone(), None)]
    );
    assert_eq!(
        support_ids(&run_in(&w, &facts, &deploy, &[], &tool_lent, &[], &status)),
        vec![(installed.id.clone(), None)]
    );
}

#[test]
fn the_principal_comes_first_for_each_part_of_an_operation() {
    let w = world();
    let facts = Facts::of(&w);
    let me = w.agent_pair(0);
    let id = w.id(0);
    let i7 = invocation_of(&w, 0, 7);
    let reads = format!("filesystem({id}) @ {id} : read : /data/**");
    let own = w.card(1, &[&reads], &[]);
    let issued = confined(w.card(2, &[&reads], &[]), &i7);
    let child = lent_child(
        &w,
        &i7,
        &[&format!("filesystem({id}) @ {id} : * : /data/**")],
    );
    let lent =
        InvocationWallet::new(i7, Some(child.clone()), vec![], vec![issued.clone()]).unwrap();
    let parts = [
        w.files(0, "read", "/data/x"),
        w.files(0, "write", "/data/x"),
    ];

    assert_eq!(
        support_ids(&run_in(
            &w,
            &facts,
            &me,
            &[wallet(&own)],
            &lent,
            &[],
            &parts
        )),
        vec![(own.id.clone(), None), (child.id.clone(), None)]
    );
    assert_eq!(
        support_ids(&run_in(&w, &facts, &me, &[], &lent, &[], &parts)),
        vec![(child.id.clone(), None), (issued.id.clone(), None)]
    );
}

#[test]
fn a_confined_card_gives_authority_only_from_its_own_invocation_wallet() {
    let w = world();
    let facts = Facts::of(&w);
    let me = w.agent_pair(0);
    let id = w.id(0);
    let i7 = invocation_of(&w, 0, 7);
    let i8 = invocation_of(&w, 0, 8);
    let child = lent_child(
        &w,
        &i7,
        &[&format!("filesystem({id}) @ {id} : write : /data/**")],
    );
    let lent7 = InvocationWallet::new(i7, Some(child.clone()), vec![], vec![]).unwrap();
    let lent8 = InvocationWallet::new(i8, None, vec![], vec![]).unwrap();
    let write = [w.files(0, "write", "/data/x")];
    let denied = Evaluation::Deny(Refusal::NotCovered { part: 0 });

    assert_eq!(
        support_ids(&run_in(&w, &facts, &me, &[], &lent7, &[], &write)),
        vec![(child.id.clone(), None)]
    );
    assert_eq!(run_in(&w, &facts, &me, &[], &lent8, &[], &write), denied);
    assert_eq!(
        run_in(&w, &facts, &me, &[wallet(&child)], &lent8, &[], &write),
        denied
    );
    assert_eq!(
        run(
            &w,
            &facts,
            Some(&me),
            &[wallet(&child)],
            &[],
            &write,
            Mode::Execution
        ),
        denied
    );
}

#[test]
fn the_principal_limits_cap_the_invocation_wallet() {
    let w = world();
    let facts = Facts::of(&w);
    let me = w.agent_pair(0);
    let id = w.id(0);
    let i7 = invocation_of(&w, 0, 7);
    let child = lent_child(
        &w,
        &i7,
        &[&format!("filesystem({id}) @ {id} : * : /data/**")],
    );
    let lent = InvocationWallet::new(i7, Some(child.clone()), vec![], vec![]).unwrap();
    let reads = Limit::new(
        LimitTarget::AgentType {
            environment_id: EnvironmentId(Uuid::from_u128(100 + SHOP_PROD as u128)),
            agent_type: AgentTypeName("Support".into()),
        },
        vec![w.grant("filesystem(?agent) @ * : read : /data/**")],
        vec![],
    )
    .unwrap();
    let limits = [reads];

    assert_eq!(
        run_in(
            &w,
            &facts,
            &me,
            &[],
            &lent,
            &limits,
            &[w.files(0, "write", "/data/x")]
        ),
        Evaluation::Deny(Refusal::NotCovered { part: 0 })
    );
    assert_eq!(
        support_ids(&run_in(
            &w,
            &facts,
            &me,
            &[],
            &lent,
            &limits,
            &[w.files(0, "read", "/data/x")]
        )),
        vec![(child.id.clone(), None)]
    );
}

#[test]
fn the_invocation_wallet_is_observed_only_for_a_part_that_needs_it() {
    let w = world();
    let me = w.agent_pair(0);
    let id = w.id(0);
    let i7 = invocation_of(&w, 0, 7);
    let own = w.card(
        1,
        &[&format!("filesystem({id}) @ {id} : read : /data/**")],
        &[],
    );
    let child = lent_child(
        &w,
        &i7,
        &[&format!("filesystem({id}) @ {id} : * : /data/**")],
    );
    let lent = InvocationWallet::new(i7, Some(child.clone()), vec![], vec![]).unwrap();
    let facts = Facts {
        failing_cards: vec![child.id.clone()],
        ..Facts::of(&w)
    };
    let candidates = [wallet(&own)];

    assert_eq!(
        support_ids(&run_in(
            &w,
            &facts,
            &me,
            &candidates,
            &lent,
            &[],
            &[w.files(0, "read", "/data/x"), w.files(0, "read", "/data/y")]
        )),
        vec![(own.id.clone(), None)]
    );
    assert!(!facts.failed.get());
    assert_eq!(
        run_in(
            &w,
            &facts,
            &me,
            &candidates,
            &lent,
            &[],
            &[
                w.files(0, "read", "/data/x"),
                w.files(0, "write", "/data/x")
            ]
        ),
        Evaluation::Deny(Refusal::Error(EvaluationError::Observation(
            ObservationError("unavailable".into())
        )))
    );
}

#[test]
fn an_invocation_wallet_holds_only_the_cards_of_its_invocation() {
    let w = world();
    let id = w.id(0);
    let grant = format!("filesystem({id}) @ {id} : read : /data/**");
    let card = w.card(1, &[&grant], &[]);
    let i7 = invocation_of(&w, 0, 7);
    let i8 = invocation_of(&w, 0, 8);
    let t9 = tool_invocation("deploy", 9);
    let child = lent_child(&w, &i7, &[&grant]);
    let new = InvocationWallet::new;

    assert!(
        new(
            i7.clone(),
            Some(child.clone()),
            vec![],
            vec![confined(card.clone(), &i7)]
        )
        .is_ok()
    );
    assert!(new(t9.clone(), None, vec![card.clone()], vec![card.clone()]).is_ok());

    for wrong in [
        confined(card.clone(), &i7),
        Card {
            confinement: None,
            ..child.clone()
        },
        confined(child.clone(), &i8),
        Card {
            bounds: vec![],
            ..child.clone()
        },
        Card {
            bounds: vec![Bound::Invocation(i8.clone())],
            ..child.clone()
        },
        Card {
            id: CardId::Lent {
                invocation: i8.clone(),
                ordinal: 0,
            },
            ..child.clone()
        },
    ] {
        assert_eq!(
            new(i7.clone(), Some(wrong), vec![], vec![]),
            Err(InvocationWalletError::Child)
        );
    }
    let ending_at = |time: &str| Card {
        bounds: vec![
            Bound::Invocation(i7.clone()),
            Bound::Time(time.parse().unwrap()),
        ],
        ..child.clone()
    };
    assert_eq!(
        new(
            i7.clone(),
            Some(ending_at("2090-01-02T03:04:05.006789Z")),
            vec![],
            vec![]
        ),
        Err(InvocationWalletError::ChildTimeBound)
    );
    assert!(
        new(
            i7.clone(),
            Some(ending_at("2090-01-02T03:04:05.006Z")),
            vec![],
            vec![]
        )
        .is_ok()
    );
    assert_eq!(
        new(i7.clone(), None, vec![confined(card.clone(), &i7)], vec![]),
        Err(InvocationWalletError::AgentInstall)
    );
    assert_eq!(
        new(i7.clone(), None, vec![], vec![card.clone()]),
        Err(InvocationWalletError::AgentIssue)
    );
    assert_eq!(
        new(i7.clone(), None, vec![], vec![confined(card.clone(), &i8)]),
        Err(InvocationWalletError::ConfinedElsewhere)
    );
    assert_eq!(
        new(t9.clone(), None, vec![confined(card.clone(), &i7)], vec![]),
        Err(InvocationWalletError::ConfinedElsewhere)
    );
}

/// Containment relies on this rule: a network exception removes a child grant with the same host
/// and ports, because the grant allows no lookup of that host. When the evaluator accepts a
/// lookup, `removes_piece` must again ask the exception to block every port of the host.
#[test]
fn a_part_that_names_an_address_lookup_is_refused() {
    let w = world();
    let me = w.agent_pair(0);
    let facts = Facts::of(&w);
    for name in ["connect", "prove-identity"] {
        for grant in ["db.example.com", "db.example.com:443", "*"] {
            let card = w.card(
                1,
                &[&format!("network(/acme/customer-1) @ * : {name} : {grant}")],
                &[],
            );
            let lookup = Part {
                verb: verb(Class::Network, name),
                resource: ResourcePattern::Network(NetworkResourcePattern::lookup(
                    "db.example.com",
                )),
                ..connect("93.184.216.34", 443)
            };
            assert_eq!(
                run(
                    &w,
                    &facts,
                    Some(&me),
                    &[wallet(&card)],
                    &[],
                    &[lookup],
                    request(None)
                ),
                Evaluation::Deny(Refusal::Error(EvaluationError::PartResource)),
                "{name} {grant}"
            );
        }
    }
}

#[test]
fn wildcard_connects_reach_only_public_addresses() {
    let w = world();
    let me = w.agent_pair(0);
    let reaches = |grant: &str, ip: &str, port| {
        let card = w.card(
            1,
            &[&format!("network(/acme/customer-1) @ * : {grant}")],
            &[],
        );
        allows(&w, Some(&me), &[wallet(&card)], &[], &[connect(ip, port)])
    };
    for grant in ["connect : *:443", "connect : *", "* : *"] {
        assert!(reaches(grant, "93.184.216.34", 443), "{grant}");
        assert!(reaches(grant, "2606:4700::1111", 443), "{grant}");
        for internal in [
            "127.0.0.1",
            "10.0.0.1",
            "169.254.169.254",
            "0.0.0.0",
            "100.64.0.1",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "fe80::1",
            "fd00::1",
        ] {
            assert!(!reaches(grant, internal, 443), "{grant} {internal}");
        }
    }
    assert!(!reaches("connect : *:443", "93.184.216.34", 80));
    assert!(reaches("connect : 10.0.0.1:443", "10.0.0.1", 443));
    assert!(!reaches("connect : 10.0.0.1:443", "10.0.0.2", 443));
    assert!(reaches("connect : [fd00::1]:443", "fd00::1", 443));
    assert!(reaches("connect : 10.0.0.1:5432", "::ffff:10.0.0.1", 5432));
    assert!(!reaches("connect : 10.0.0.1:5432", "::ffff:10.0.0.1", 5433));

    let facts = Facts::of(&w);
    let decide = |card: &Card, part: Part| match run(
        &w,
        &facts,
        Some(&me),
        &[wallet(card)],
        &[],
        &[part],
        request(None),
    ) {
        Evaluation::Allow(_) => Ok(()),
        Evaluation::Deny(refusal) => Err(refusal),
    };
    let refused = Err(Refusal::Error(EvaluationError::PartResource));
    for name in ["connect", "prove-identity"] {
        let card = w.card(
            1,
            &[&format!("network(/acme/customer-1) @ * : {name} : *:443")],
            &[&format!(
                "network(/acme/customer-1) @ * : {name} : 10.0.0.1:443"
            )],
        );
        let part = |resource: ResourcePattern| Part {
            verb: verb(Class::Network, name),
            resource,
            ..connect("93.184.216.34", 443)
        };
        assert_eq!(
            decide(&card, part(connect("93.184.216.34", 443).resource)),
            Ok(())
        );
        for internal in ["169.254.169.254", "10.0.0.1", "::ffff:10.0.0.1"] {
            assert_eq!(
                decide(&card, part(connect(internal, 443).resource)),
                Err(Refusal::NotCovered { part: 0 }),
                "{name} {internal}"
            );
        }
        let host_ports = ["127.0.0.1", "169.254.169.254", "93.184.216.34", "localhost"]
            .map(|host| resource(Class::Network, &format!("{host}:443")));
        let named = ["localhost", "127.1", "2130706433", "::FFFF:10.0.0.1"].map(|host| {
            ResourcePattern::Network(NetworkResourcePattern::SocketAddress {
                host: host.into(),
                port: 443,
                this_host: false,
                hostnames: vec![],
            })
        });
        for resource in host_ports.into_iter().chain(named) {
            assert_eq!(
                decide(&card, part(resource.clone())),
                refused,
                "{name} {resource:?}"
            );
        }
    }

    let owner = "account.domain-registration(/acme/customer-1) @ *";
    let domains = w.card(
        2,
        &[&format!("{owner} : create : *")],
        &[&format!("{owner} : create : example.com")],
    );
    let register = |domain: &str| Part {
        verb: verb(Class::AccountDomainRegistration, "create"),
        target: PartTarget::Account(customer()),
        resource: ResourcePattern::Text(domain.into()),
    };
    assert_eq!(decide(&domains, register("example.org")), Ok(()));
    assert_eq!(
        decide(&domains, register("example.com")),
        Err(Refusal::NotCovered { part: 0 })
    );
    for domain in ["Example.COM", "example.com."] {
        assert_eq!(decide(&domains, register(domain)), refused, "{domain}");
    }

    let shop = "/acme/customer-1/-/shop/prod";
    for (class, name) in [
        (Class::EnvironmentDomainRegistration, "create"),
        (Class::Domain, "publish"),
    ] {
        let owner = format!("{}({shop}) @ *", class.name());
        let hosts = w.card(
            3,
            &[&format!("{owner} : {name} : *")],
            &[&format!("{owner} : {name} : api.example.com")],
        );
        let host = |text: &str| Part {
            verb: verb(class, name),
            target: PartTarget::Environment(w.place(SHOP_PROD)),
            resource: ResourcePattern::Text(text.into()),
        };
        for text in [
            "localhost:9006",
            "shop.localhost:9006",
            "api.example.com:8443",
            "localhost",
            "127.0.0.1",
        ] {
            assert_eq!(decide(&hosts, host(text)), Ok(()), "{name} {text}");
        }
        assert_eq!(
            decide(&hosts, host("api.example.com")),
            Err(Refusal::NotCovered { part: 0 })
        );
        for text in ["API.Example.com", "api.example.com.", "localhost:09006"] {
            assert_eq!(decide(&hosts, host(text)), refused, "{name} {text}");
        }
    }

    let card = w.card(
        4,
        &["network(/acme/customer-1) @ * : connect : *:443"],
        &["network(/acme/customer-1) @ * : connect : internal.example.com:443"],
    );
    let linked = |name: &str| Part {
        resource: ResourcePattern::Network(NetworkResourcePattern::socket_address(
            "93.184.216.34".parse().unwrap(),
            443,
            false,
            vec![name.into()],
        )),
        ..connect("93.184.216.34", 443)
    };
    assert_eq!(decide(&card, linked("other.example.com")), Ok(()));
    assert_eq!(
        decide(&card, linked("internal.example.com")),
        Err(Refusal::NotCovered { part: 0 })
    );
    for name in ["internal.example.com.", "Internal.example.com"] {
        assert_eq!(decide(&card, linked(name)), refused, "{name}");
    }
}

#[test]
fn parts_carry_the_resource_kind_of_their_class() {
    let w = world();
    let me = w.agent_pair(0);
    let facts = Facts::of(&w);
    let env = || PartTarget::Environment(w.place(SHOP_PROD));
    let text = |value: &str| ResourcePattern::Text(value.into());
    let cases = [
        (
            Class::Kv,
            "read",
            env(),
            resource(Class::Kv, "cache.key"),
            text("cache.key"),
        ),
        (
            Class::Blob,
            "read",
            env(),
            resource(Class::Blob, "media.a"),
            resource(Class::Kv, "media.a"),
        ),
        (
            Class::Secret,
            "reveal",
            env(),
            resource(Class::Secret, "api.key"),
            resource(Class::Kv, "api.key"),
        ),
        (
            Class::Rdbms,
            "query",
            env(),
            resource(Class::Rdbms, "database(shop)"),
            text("shop"),
        ),
        (
            Class::Oplog,
            "read",
            w.agent_target(0),
            resource(Class::Oplog, "start=0:end=9"),
            text("0"),
        ),
        (
            Class::Filesystem,
            "read",
            w.agent_target(0),
            resource(Class::Filesystem, "/data/x"),
            text("/data/x"),
        ),
        (
            Class::Tool,
            "invoke",
            w.git(),
            opaque_status(),
            text("status"),
        ),
        (
            Class::Card,
            "inspect",
            PartTarget::Entity(EntityIdText(w.promise(0, 12))),
            resource(
                Class::Card,
                &CardId::Stored(Uuid::from_u128(900)).to_string(),
            ),
            text("card"),
        ),
        (
            Class::Agent,
            "invoke",
            w.agent_target(0),
            text("answer"),
            resource(Class::Filesystem, "/data/x"),
        ),
    ];
    for (class, name, target, fits, other) in cases {
        let decide = |resource: ResourcePattern| {
            let part = [Part {
                verb: verb(class, name),
                target: target.clone(),
                resource,
            }];
            match run(&w, &facts, Some(&me), &[], &[], &part, request(None)) {
                Evaluation::Allow(_) => None,
                Evaluation::Deny(refusal) => Some(refusal),
            }
        };
        assert_eq!(
            decide(fits),
            Some(Refusal::NotCovered { part: 0 }),
            "{name}"
        );
        assert_eq!(
            decide(other),
            Some(Refusal::Error(EvaluationError::PartResource)),
            "{name}"
        );
    }
}

#[test]
fn ended_and_revoked_cards_and_tokens_give_nothing() {
    let w = world();
    let me = w.agent_pair(0);
    let parts = [w.invoke(1)];
    let grant = "agent(/acme/customer-1/-/shop/prod/Worker(*)) @ * : invoke : *";
    let mut ending = w.card(1, &[grant], &[]);
    ending.bounds = vec![Bound::Time(at(NOW + 1))];
    assert!(allows(&w, Some(&me), &[wallet(&ending)], &[], &parts));
    ending.bounds = vec![Bound::Time(at(NOW))];
    assert!(!allows(&w, Some(&me), &[wallet(&ending)], &[], &parts));
    let mut revoked = w.card(2, &[grant], &[]);
    revoked.revoked_at = Some(at(NOW - 1));
    assert!(!allows(&w, Some(&me), &[wallet(&revoked)], &[], &parts));
    let folded = w.card(5, &[grant], &[]);
    let tombstoned = Facts {
        revoked: vec![folded.id.clone()],
        ..Facts::of(&w)
    };
    assert_eq!(
        run(
            &w,
            &tombstoned,
            Some(&me),
            &[wallet(&folded)],
            &[],
            &parts,
            request(None)
        ),
        Evaluation::Deny(Refusal::NotCovered { part: 0 })
    );

    let card = w.card(3, &[grant], &[]);
    let presented = |token: &Token, facts: &Facts| {
        matches!(
            run(
                &w,
                facts,
                None,
                &[Candidate {
                    card: &card,
                    provenance: Provenance::Token(token),
                }],
                &[],
                &parts,
                request(None)
            ),
            Evaluation::Allow(_)
        )
    };
    let facts = Facts::of(&w);
    let mut token = token_for(&card, 1);
    token.expires_at = Some(at(NOW + 1));
    assert!(presented(&token, &facts));
    token.expires_at = Some(at(NOW));
    assert!(!presented(&token, &facts));
    let mut token = token_for(&card, 2);
    token.revoked_at = Some(at(NOW - 1));
    assert!(!presented(&token, &facts));
    let mut token = token_for(&card, 3);
    token.session = Some(SessionRef("s1".into()));
    assert!(presented(&token, &facts));
    let ended = Facts {
        invalid_sessions: vec![SessionRef("s1".into())],
        ..Facts::of(&w)
    };
    assert!(!presented(&token, &ended));
    let other = w.card(4, &[grant], &[]);
    let mismatched = token_for(&other, 4);
    assert_eq!(
        run(
            &w,
            &facts,
            None,
            &[Candidate {
                card: &card,
                provenance: Provenance::Token(&mismatched),
            }],
            &[],
            &parts,
            request(None)
        ),
        Evaluation::Deny(Refusal::Error(EvaluationError::TokenCard))
    );
}

fn invocation(w: &World, n: usize, id: u128) -> InvocationRef {
    InvocationRef::Agent {
        agent_id: w.agents[n].id,
        fingerprint: w.agents[n].fingerprint,
        invocation_id: crate::base_model::InvocationId(Uuid::from_u128(id)),
    }
}

#[test]
fn an_instance_bound_ends_at_deletion_or_final_outcome_only() {
    let w = world();
    let grant = "agent(/acme/customer-1/-/shop/prod/Worker(*)) @ * : invoke : *";
    let bound = |bounds: Vec<Bound>| Card {
        bounds,
        ..w.card(1, &[grant], &[])
    };
    let usable = |card: &Card, facts: &Facts| usable_here(card, None, at(NOW), facts).unwrap();
    let live = Facts::of(&w);

    let on_agent = bound(vec![Bound::Agent {
        agent_id: w.agents[1].id,
        fingerprint: w.agents[1].fingerprint,
    }]);
    let deleted = Facts {
        lifetimes: vec![(w.agents[1].id, None)],
        ..Facts::of(&w)
    };
    let recreated = Facts {
        lifetimes: vec![(w.agents[1].id, Some(AgentFingerprint(Uuid::from_u128(999))))],
        ..Facts::of(&w)
    };
    assert_eq!(usable(&on_agent, &live), Usability::Usable);
    assert_eq!(usable(&on_agent, &deleted), Usability::Ended);
    assert_eq!(usable(&on_agent, &recreated), Usability::Ended);

    let (mine, other) = (invocation(&w, 0, 11), invocation(&w, 0, 12));
    let on_invocation = bound(vec![Bound::Invocation(mine.clone())]);
    let ended = |invocation: &InvocationRef| Facts {
        ended_invocations: vec![invocation.clone()],
        ..Facts::of(&w)
    };
    // A running, suspended or crashed invocation, or one asked to cancel, has no final outcome.
    assert_eq!(usable(&on_invocation, &live), Usability::Usable);
    assert_eq!(usable(&on_invocation, &ended(&other)), Usability::Usable);
    assert_eq!(usable(&on_invocation, &ended(&mine)), Usability::Ended);

    assert_eq!(
        usable(&bound(vec![Bound::SelfBound]), &live),
        Usability::Ended
    );
    assert_eq!(
        usable(&bound(vec![Bound::Time(at(NOW + 1))]), &live),
        Usability::Usable
    );
    assert_eq!(
        usable(&bound(vec![Bound::Time(at(NOW))]), &live),
        Usability::Ended
    );

    let me = w.agent_pair(0);
    let parts = [w.invoke(1)];
    for (card, facts, allowed) in [
        (&on_agent, &live, true),
        (&on_agent, &recreated, false),
        (&on_invocation, &live, true),
        (&on_invocation, &ended(&mine), false),
    ] {
        assert_eq!(
            matches!(
                run(
                    &w,
                    facts,
                    Some(&me),
                    &[wallet(card)],
                    &[],
                    &parts,
                    request(None)
                ),
                Evaluation::Allow(_)
            ),
            allowed
        );
    }
}

#[test]
fn a_confined_card_works_only_for_its_invocation_until_its_final_outcome() {
    let w = world();
    let (lender, callee) = (invocation(&w, 0, 11), invocation(&w, 1, 12));
    let id = |n: u128| CardId::Stored(Uuid::from_u128(n));
    let held = Card {
        token_permission: true,
        ..w.card(
            1,
            &["agent(/acme/customer-1/-/shop/prod/Worker(*)) @ * : invoke : *"],
            &[],
        )
    };
    let lent = held
        .attach(&w.agent_pair(0), lender.clone(), id(2), at(NOW), &w)
        .unwrap();
    let passed_on = lent
        .attach(&w.agent_pair(1), callee.clone(), id(3), at(NOW), &w)
        .unwrap();
    let derived = lent
        .derive(
            Derivation {
                grants: lent.grants.clone(),
                token_permission: true,
                ..Derivation::default()
            },
            id(4),
            at(NOW),
            &w,
        )
        .unwrap();
    let live = Facts::of(&w);
    let ended = |invocation: &InvocationRef| Facts {
        ended_invocations: vec![invocation.clone()],
        ..Facts::of(&w)
    };
    let usable = |card: &Card, attributed: Option<&InvocationRef>, facts: &Facts| {
        usable_here(card, attributed, at(NOW), facts).unwrap()
    };

    let confined_only = Card {
        bounds: vec![],
        ..lent.clone()
    };
    for card in [&lent, &derived, &confined_only] {
        assert_eq!(usable(card, Some(&lender), &live), Usability::Usable);
        assert_eq!(
            usable(card, Some(&callee), &live),
            Usability::ConfinedElsewhere
        );
        assert_eq!(usable(card, None, &live), Usability::ConfinedElsewhere);
        assert_eq!(
            usable(card, Some(&lender), &ended(&lender)),
            Usability::Ended
        );
        assert_eq!(
            usable(card, Some(&lender), &ended(&callee)),
            Usability::Usable
        );
    }
    assert_eq!(usable(&passed_on, Some(&callee), &live), Usability::Usable);
    assert_eq!(
        usable(&passed_on, Some(&lender), &live),
        Usability::ConfinedElsewhere
    );
    assert_eq!(
        usable(&passed_on, Some(&callee), &ended(&lender)),
        Usability::Ended
    );
    assert_eq!(
        usable(&passed_on, Some(&callee), &ended(&callee)),
        Usability::Ended
    );

    // No candidate of the evaluator comes with an attributed invocation, so a confined card
    // gives running code nothing, but a token made from it gives every presenter its authority
    // until the card ends.
    let me = w.agent_pair(0);
    let parts = [w.invoke(1)];
    assert!(!matches!(
        run(
            &w,
            &live,
            Some(&me),
            &[wallet(&derived)],
            &[],
            &parts,
            Mode::Execution
        ),
        Evaluation::Allow(_)
    ));
    let token = token_for(&derived, 1);
    let presented = |presenter: Option<&Pair>, facts: &Facts| {
        matches!(
            run(
                &w,
                facts,
                presenter,
                &[Candidate {
                    card: &derived,
                    provenance: Provenance::Token(&token),
                }],
                &[],
                &parts,
                request(None)
            ),
            Evaluation::Allow(_)
        )
    };
    let account = w.account_pair(0);
    for presenter in [None, Some(&account)] {
        assert!(presented(presenter, &live));
        assert!(!presented(presenter, &ended(&lender)));
    }

    // Inspecting the ended card and revoking it under one's own authority are not uses of it.
    let facts = Facts {
        card_ancestors: vec![(derived.id.clone(), derived.ancestors.clone())],
        ..ended(&lender)
    };
    for name in ["inspect", "revoke"] {
        let own = w.card(
            9,
            &[&format!(
                "card(/acme/customer-1) @ * : {name} : {}",
                derived.id
            )],
            &[],
        );
        let parts = [Part {
            verb: verb(Class::Card, name),
            target: PartTarget::Account(customer()),
            resource: ResourcePattern::Card(derived.id.clone()),
        }];
        assert!(
            matches!(
                run(
                    &w,
                    &facts,
                    Some(&account),
                    &[wallet(&own)],
                    &[],
                    &parts,
                    request(None)
                ),
                Evaluation::Allow(_)
            ),
            "{name}"
        );
    }
}

#[test]
fn revoke_reaches_the_named_card_and_its_descendants() {
    let w = world();
    let me = w.account_pair(0);
    let id = |n: u128| CardId::Stored(Uuid::from_u128(n));
    let (named, child, grandchild, other) = (id(500), id(501), id(502), id(503));
    let facts = Facts {
        card_ancestors: vec![
            (child.clone(), vec![named.clone()]),
            (grandchild.clone(), vec![named.clone(), child.clone()]),
            (other.clone(), vec![]),
        ],
        ..Facts::of(&w)
    };
    let decide = |grant: &str, name: &str, target: &CardId| {
        let card = w.card(
            1,
            &[&format!("card(/acme/customer-1) @ * : {name} : {grant}")],
            &[],
        );
        let parts = [Part {
            verb: verb(Class::Card, name),
            target: PartTarget::Account(customer()),
            resource: ResourcePattern::Card(target.clone()),
        }];
        match run(
            &w,
            &facts,
            Some(&me),
            &[wallet(&card)],
            &[],
            &parts,
            request(None),
        ) {
            Evaluation::Allow(_) => Ok(()),
            Evaluation::Deny(refusal) => Err(refusal),
        }
    };
    let allowed = |outcome: Result<(), Refusal>| outcome.is_ok();
    let named_text = named.to_string();
    for target in [&named, &child, &grandchild] {
        assert!(allowed(decide(&named_text, "revoke", target)), "{target}");
    }
    assert!(!allowed(decide(&named_text, "revoke", &other)));
    assert!(!allowed(decide(&child.to_string(), "revoke", &named)));
    assert!(allowed(decide(&named_text, "inspect", &named)));
    assert!(!allowed(decide(&named_text, "inspect", &child)));
    assert!(matches!(
        decide(&named_text, "revoke", &id(504)),
        Err(Refusal::Error(EvaluationError::Observation(_)))
    ));
}

#[test]
fn each_target_kind_becomes_an_exact_owner_that_its_grant_covers() {
    let w = world();
    let me = w.account_pair(0);
    let invocation = Uuid::from_u128(0x1_0000_0000_0000_4000_8000_0000_0001).to_string();
    let promise = w.promise(0, 12);
    let card_id = CardId::Stored(Uuid::from_u128(900)).to_string();
    let entity = |id: &str| PartTarget::Entity(EntityIdText(id.into()));
    let cases = [
        (
            "account(/) @ * : view-installation :".to_string(),
            Class::Account,
            "view-installation",
            PartTarget::Account(AccountPath::root()),
            "",
        ),
        (
            "secret(/acme/customer-1/-/shop/prod) @ * : reveal : *".to_string(),
            Class::Secret,
            "reveal",
            PartTarget::Environment(w.place(SHOP_PROD)),
            "api.key",
        ),
        (
            format!("agent({}) @ * : invoke : *", w.id(1)),
            Class::Agent,
            "invoke",
            w.agent_target(1),
            "answer",
        ),
        (
            "tool(/acme/customer-1/-/shop/prod/git) @ * : invoke : *".to_string(),
            Class::Tool,
            "invoke",
            PartTarget::Tool {
                environment: w.place(SHOP_PROD),
                tool_name: ToolName::try_from("git").unwrap(),
            },
            "status",
        ),
        (
            format!("invocation({invocation}) @ * : read :"),
            Class::Invocation,
            "read",
            entity(&invocation),
            "",
        ),
        (
            format!("promise({promise}) @ * : send :"),
            Class::Promise,
            "send",
            entity(&promise),
            "",
        ),
        (
            "webhook(wh-1) @ * : send :".to_string(),
            Class::Webhook,
            "send",
            entity("wh-1"),
            "",
        ),
        (
            "artifact(art-1) @ * : read :".to_string(),
            Class::Artifact,
            "read",
            entity("art-1"),
            "",
        ),
        (
            "package(pkg-1) @ * : read :".to_string(),
            Class::Package,
            "read",
            entity("pkg-1"),
            "",
        ),
        (
            format!("card({card_id}) @ * : inspect : {card_id}"),
            Class::Card,
            "inspect",
            entity(&card_id),
            card_id.as_str(),
        ),
    ];
    for (grant, class, name, target, requested) in cases {
        let card = w.card(1, &[&grant], &[]);
        let part = [Part {
            verb: verb(class, name),
            target,
            resource: resource(class, requested),
        }];
        let facts = Facts::of(&w);
        assert!(
            matches!(
                run(
                    &w,
                    &facts,
                    Some(&me),
                    &[wallet(&card)],
                    &[],
                    &part,
                    request(None)
                ),
                Evaluation::Allow(_)
            ),
            "{grant}"
        );
    }
}

#[test]
fn agent_and_entity_parts_are_checked_first() {
    let w = world();
    let me = w.agent_pair(0);
    let facts = Facts::of(&w);
    let tool = Part {
        verb: verb(Class::Tool, "invoke"),
        target: w.git(),
        resource: opaque_status(),
    };
    let invocation = Part {
        verb: verb(Class::Invocation, "read"),
        target: PartTarget::Entity(EntityIdText(Uuid::from_u128(4242).to_string())),
        resource: ResourcePattern::Empty,
    };
    for (parts, first) in [
        (vec![tool.clone(), w.invoke(1)], 1),
        (vec![tool, invocation.clone()], 1),
        (vec![invocation, w.invoke(1)], 0),
    ] {
        assert_eq!(
            run(&w, &facts, Some(&me), &[], &[], &parts, request(None)),
            Evaluation::Deny(Refusal::NotCovered { part: first })
        );
    }
}

/// A tool grant and a tool request that the matcher refuses to compare.
fn too_complex_tool() -> (String, ResourcePattern) {
    let names: Vec<ToolIdentifier> = (0..129).map(|n| ToolIdentifier(format!("f{n}"))).collect();
    let pattern = CanonicalToolPattern {
        command_path: vec![ToolIdentifier("status".into())],
        flags: names
            .iter()
            .map(|name| CanonicalToolFlag {
                name: name.clone(),
                value: Some(ToolValuePattern::Literal(ToolValueLiteral("x".into()))),
            })
            .collect(),
        positionals: vec![],
    };
    let request = ToolInvocation {
        command_path: vec![ToolIdentifier("status".into())],
        flags: names
            .iter()
            .map(|name| CanonicalToolFlag {
                name: name.clone(),
                value: Some(ToolInvocationValue::Literal("x".into())),
            })
            .collect(),
        positionals: vec![],
    };
    let grant = Grant::new(
        Class::Tool,
        "/acme/customer-1/-/shop/prod/git".parse().unwrap(),
        Recipient::Any,
        Some(verb(Class::Tool, "invoke")),
        ResourcePattern::Tool(ToolResourcePattern::Invocation(pattern)),
    )
    .unwrap();
    (
        grant.to_string(),
        ResourcePattern::Tool(ToolResourcePattern::Request(request)),
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn evaluation_never_allows_on_an_internal_error(
        chosen in proptest::collection::vec(any::<bool>(), 4),
        failing in proptest::collection::vec(any::<bool>(), 4),
        failing_agents in any::<bool>(),
        failing_sessions in any::<bool>(),
        tool_error in any::<bool>(),
        tool_first in any::<bool>(),
    ) {
        let w = world();
        let me = w.agent_pair(0);
        let (complex, request_resource) = too_complex_tool();
        let tool_part = Part {
            verb: verb(Class::Tool, "invoke"),
            target: PartTarget::Tool {
                environment: w.place(SHOP_PROD),
                tool_name: ToolName::try_from("git").unwrap(),
            },
            resource: request_resource,
        };
        let covering = "tool(/acme/customer-1/-/shop/prod/git) @ * : invoke : *";
        let cards: Vec<Card> = (0..4u128)
            .map(|n| {
                let mut card = w.card(n + 1, &["agent(/acme/customer-1/-/shop/prod/Worker(*)) @ * : invoke : *", covering], &[]);
                card.ancestors = vec![CardId::Stored(Uuid::from_u128(100 + n))];
                if n % 2 == 1 {
                    card.bounds = vec![Bound::Agent {
                        agent_id: w.agents[1].id,
                        fingerprint: w.agents[1].fingerprint,
                    }];
                }
                card
            })
            .collect();
        let tokens: Vec<Token> = cards
            .iter()
            .enumerate()
            .map(|(n, card)| {
                let mut token = token_for(card, n as u128);
                token.session = Some(SessionRef(format!("s{n}")));
                token
            })
            .collect();
        let complex_card = w.card(9, &[&complex], &[]);
        let mut candidates: Vec<Candidate<'_>> = cards
            .iter()
            .zip(&tokens)
            .enumerate()
            .filter(|(n, _)| chosen[*n])
            .map(|(n, (card, token))| Candidate {
                card,
                provenance: if n >= 2 { Provenance::Token(token) } else { Provenance::Wallet },
            })
            .collect();
        if tool_error {
            let at = if tool_first { 0 } else { candidates.len() };
            candidates.insert(at, wallet(&complex_card));
        }
        let facts = Facts {
            failing_cards: (0..4u128)
                .filter(|n| failing[*n as usize])
                .map(|n| CardId::Stored(Uuid::from_u128(100 + n)))
                .collect(),
            failing_agents,
            failing_sessions,
            ..Facts::of(&w)
        };
        let parts = [w.invoke(1), tool_part];
        let evaluation = run(&w, &facts, Some(&me), &candidates, &[], &parts, request(None));
        if facts.failed.get() || tool_error {
            prop_assert!(!matches!(evaluation, Evaluation::Allow(_)), "{evaluation:?}");
        } else {
            prop_assert_eq!(
                matches!(evaluation, Evaluation::Allow(_)),
                chosen.iter().any(|chosen| *chosen)
            );
        }
    }
}

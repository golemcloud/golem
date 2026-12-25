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
use crate::base_model::account::AccountId;
use crate::base_model::account_path::AccountPath;
use crate::base_model::agent::AgentTypeName;
use crate::base_model::application::ApplicationName;
use crate::base_model::authority::{Class, EntityIdText};
use crate::base_model::caller::{GolemSubject, Pair};
use crate::base_model::environment::{EnvironmentId, EnvironmentName};
use crate::base_model::tool::ToolName;
use crate::base_model::{AgentFingerprint, AgentId, OplogIndex, PromiseId, Timestamp};
use proptest::prelude::*;
use std::time::Duration;
use test_r::test;
use uuid::Uuid;

pub(super) const GOLEM: &str = "https://golem.example";
pub(super) const PERSON: &str = r#"("https://login.acme.example","alice")"#;
pub(super) const DAY: u64 = 86_400_000;
pub(super) const NOW: u64 = 1_000 * DAY;

pub(super) struct Agent {
    pub(super) id: AgentId,
    pub(super) fingerprint: AgentFingerprint,
    pub(super) environment: EnvironmentId,
    pub(super) agent_type: &'static str,
}

pub(super) struct World {
    pub(super) accounts: Vec<(AccountId, &'static str)>,
    pub(super) environments: Vec<(EnvironmentId, &'static str, &'static str, &'static str)>,
    pub(super) agents: Vec<Agent>,
    pub(super) entities: Vec<(Class, String, EntityOwner)>,
}

impl Directory for World {
    fn golem_issuer(&self) -> &str {
        GOLEM
    }

    fn account_path(&self, account_id: &AccountId) -> Option<AccountPath> {
        self.accounts
            .iter()
            .find(|(id, _)| id == account_id)
            .map(|(_, path)| path.parse().unwrap())
    }

    fn environment(&self, environment_id: &EnvironmentId) -> Option<EnvironmentPlace> {
        self.environments
            .iter()
            .find(|(id, ..)| id == environment_id)
            .map(|(_, account, application, environment)| EnvironmentPlace {
                account: account.parse().unwrap(),
                application: ApplicationName(application.to_string()),
                environment: EnvironmentName(environment.to_string()),
            })
    }

    fn agent(&self, agent_id: &AgentId) -> Option<AgentPlace> {
        let agent = self.agents.iter().find(|agent| agent.id == *agent_id)?;
        Some(AgentPlace {
            environment: self.environment(&agent.environment)?,
            agent_type: AgentTypeName(agent.agent_type.to_string()),
        })
    }

    fn entity_owner(&self, class: Class, entity: &EntityIdText) -> Option<EntityOwner> {
        self.entities
            .iter()
            .find(|(c, id, _)| *c == class && *id == entity.0)
            .map(|(_, _, owner)| owner.clone())
    }
}

pub(super) const SHOP_PROD: usize = 0;
const SHOP_STAGING: usize = 1;
const BILLING_PROD: usize = 2;
const TEAM_SHOP_PROD: usize = 3;

/// Agents: 0 is a Support agent and 1 a Worker in shop/prod, 2 a Support agent in a later
/// shop/staging, 3 a Worker in billing/prod, 4 a Support agent of a child account's shop/prod.
pub(super) fn world() -> World {
    let environment = |n: usize| EnvironmentId(Uuid::from_u128(100 + n as u128));
    let agent = |n: u128, environment: usize, agent_type| Agent {
        id: AgentId::from_parts(7, n),
        fingerprint: AgentFingerprint(Uuid::from_u128(200 + n)),
        environment: EnvironmentId(Uuid::from_u128(100 + environment as u128)),
        agent_type,
    };
    let place = |account: &str, application: &str, environment: &str| EnvironmentPlace {
        account: account.parse().unwrap(),
        application: ApplicationName(application.into()),
        environment: EnvironmentName(environment.into()),
    };
    let mut world = World {
        accounts: vec![
            (AccountId(Uuid::from_u128(1)), "/acme/customer-1"),
            (AccountId(Uuid::from_u128(2)), "/acme/ci"),
        ],
        environments: vec![
            (environment(SHOP_PROD), "/acme/customer-1", "shop", "prod"),
            (
                environment(SHOP_STAGING),
                "/acme/customer-1",
                "shop",
                "staging",
            ),
            (
                environment(BILLING_PROD),
                "/acme/customer-1",
                "billing",
                "prod",
            ),
            (
                environment(TEAM_SHOP_PROD),
                "/acme/customer-1/team",
                "shop",
                "prod",
            ),
        ],
        agents: vec![
            agent(1, SHOP_PROD, "Support"),
            agent(2, SHOP_PROD, "Worker"),
            agent(3, SHOP_STAGING, "Support"),
            agent(4, BILLING_PROD, "Worker"),
            agent(5, TEAM_SHOP_PROD, "Support"),
        ],
        entities: vec![],
    };
    world.entities = vec![
        (
            Class::Card,
            world.promise(0, 12),
            EntityOwner::Environment(place("/acme/customer-1", "shop", "prod")),
        ),
        (
            Class::Card,
            world.promise(3, 45),
            EntityOwner::Environment(place("/acme/customer-1", "billing", "prod")),
        ),
    ];
    world
}

impl World {
    pub(super) fn id(&self, n: usize) -> String {
        self.agents[n].id.to_string()
    }

    /// The canonical ID of the promise that agent `n` created at oplog index `index`.
    pub(super) fn promise(&self, n: usize, index: u64) -> String {
        PromiseId {
            agent_id: self.agents[n].id,
            fingerprint: self.agents[n].fingerprint,
            oplog_idx: OplogIndex::from_u64(index),
        }
        .to_string()
    }

    pub(super) fn agent_pair(&self, n: usize) -> Pair {
        let agent = &self.agents[n];
        Pair::new(
            GOLEM,
            GolemSubject::Agent {
                agent_id: agent.id.as_uuid(),
                fingerprint: agent.fingerprint,
            }
            .to_string(),
        )
    }

    pub(super) fn account_pair(&self, n: usize) -> Pair {
        Pair::new(
            GOLEM,
            GolemSubject::Account {
                account_id: self.accounts[n].0,
            }
            .to_string(),
        )
    }

    pub(super) fn tool_pair(&self, environment: usize, tool_name: &str) -> Pair {
        Pair::new(
            GOLEM,
            GolemSubject::Tool {
                environment_id: self.environments[environment].0,
                tool_name: ToolName::try_from(tool_name).unwrap(),
            }
            .to_string(),
        )
    }

    /// Parses a grant and records the current fingerprint of every agent that it names.
    pub(super) fn grant(&self, text: &str) -> Grant {
        let mut grant: Grant = text.parse().unwrap_or_else(|e| panic!("{text}: {e}"));
        for agent in &self.agents {
            if text.contains(&agent.id.to_string()) {
                grant.agent_fingerprints.insert(agent.id, agent.fingerprint);
            }
        }
        grant
    }

    fn contains(&self, parent: &str, child: &str) -> bool {
        self.grant(parent).contains(&self.grant(child), self)
    }

    pub(super) fn card(&self, n: u128, grants: &[&str], except: &[&str]) -> Card {
        Card {
            id: CardId::Stored(Uuid::from_u128(n)),
            ancestors: vec![],
            grants: grants.iter().map(|text| self.grant(text)).collect(),
            except: except.iter().map(|text| self.grant(text)).collect(),
            conditions: vec![],
            bounds: vec![],
            token_permission: false,
            confinement: None,
            revoked_at: None,
        }
    }

    fn derivation(&self, grants: &[&str], except: &[&str]) -> Derivation {
        Derivation {
            grants: grants.iter().map(|text| self.grant(text)).collect(),
            except: except.iter().map(|text| self.grant(text)).collect(),
            ..Derivation::default()
        }
    }
}

pub(super) fn at(millis: u64) -> Timestamp {
    Timestamp::from(millis)
}

fn ends(card: &Card) -> Vec<Timestamp> {
    card.bounds
        .iter()
        .filter_map(|bound| match bound {
            Bound::Time(end) => Some(*end),
            _ => None,
        })
        .collect()
}

pub(super) fn network(text: &str) -> SourceNetwork {
    text.parse().unwrap()
}

#[test]
fn grants_narrow_and_never_widen() {
    let w = world();
    let source = "filesystem(?agent) @ ?agent : read : /data/**";
    assert!(w.contains(source, source));
    assert!(w.contains(
        source,
        "filesystem(?agent) @ ?agent : read : /data/foo/bar/**"
    ));
    assert!(!w.contains(
        "filesystem(?agent) @ ?agent : read : /data/foo/bar/**",
        source
    ));
    assert!(!w.contains(source, "filesystem(?agent) @ ?agent : write : /data/**"));
    assert!(!w.contains(source, "filesystem(?agent) @ ?agent : * : /data/**"));
    assert!(w.contains(
        "filesystem(?agent) @ ?agent : * : /data/**",
        "filesystem(?agent) @ ?agent : write : /data/x"
    ));
    let star = "agent(?env/Support(*)) @ * : * : *";
    assert!(w.contains(star, "agent(?env/Support(*)) @ * : invoke : answer"));
    assert!(!w.contains(star, "agent(?env/Support(*)) @ * : limit :"));
    assert!(!w.contains(
        "environment.domain-registration(/acme/**) @ * : create : shop.example.com",
        "account.domain-registration(/acme) @ * : create : shop.example.com"
    ));
    assert!(w.contains(
        "filesystem(/acme/customer-1/**) @ * : read : /data/**",
        "filesystem(/acme/customer-1/-/shop/prod/Support(*)) @ * : read : /data/**"
    ));
    assert!(!w.contains(
        "filesystem(/acme/customer-1/-/shop/prod/Support(*)) @ * : read : /data/**",
        "filesystem(/acme/customer-1/-/shop/prod) @ * : read : /data/**"
    ));
    let connect = |host: &str| format!("network(/acme) @ * : connect : {host}");
    assert!(w.contains(&connect("*"), &connect("*.example.com:443")));
    assert!(w.contains(&connect("10.0.0.1"), &connect("10.0.0.1:443")));
    for wildcard in ["*", "*:443", "*.0.0.1:443"] {
        assert!(!w.contains(&connect(wildcard), &connect("10.0.0.1:443")));
    }
    assert!(!w.contains(&connect("*"), &connect("db.example.com")));
    for ports in ["443", "1-65535"] {
        let source = connect(&format!("*:{ports}"));
        assert!(w.contains(&source, &source));
        assert!(!w.contains(&source, &connect("*.example.com:443")));
    }
    assert!(w.contains(&connect("*"), &connect("*:443")));
    assert!(!w.contains("network(/acme) @ * : * : *", &connect("10.0.0.1:443")));
}

#[test]
fn exact_agents_keep_their_fingerprint() {
    let w = world();
    let text = format!("filesystem({}) @ * : read : /data/**", w.id(0));
    let current = w.grant(&text);
    let mut later = current.clone();
    later
        .agent_fingerprints
        .insert(w.agents[0].id, AgentFingerprint(Uuid::from_u128(999)));
    let mut unknown = current.clone();
    unknown.agent_fingerprints.clear();
    assert!(current.contains(&current, &w));
    assert!(!current.contains(&later, &w));
    assert!(!later.contains(&current, &w));
    assert!(!unknown.contains(&unknown, &w));
    let only = w.id(0);
    let for_one = w.grant(&format!("filesystem({only}) @ {only} : read : /data/**"));
    assert!(current.contains(&for_one, &w));
    assert!(!unknown.contains(&for_one, &w));
    let environment = w.grant("filesystem(/acme/customer-1/-/shop/prod) @ * : read : /data/**");
    assert!(environment.contains(&current, &w));
    assert!(environment.contains(&later, &w));
    let support = w.grant("filesystem(/acme/customer-1/-/shop/*/Support(*)) @ * : read : *");
    assert!(support.contains(&later, &w));
    let other = w.grant(&format!("filesystem({}) @ * : read : /data/**", w.id(1)));
    assert!(!support.contains(&other, &w));
}

#[test]
fn recipients_keep_their_meaning() {
    let w = world();
    let covers = |parent: &str, child: &str| {
        w.contains(
            &format!("agent(?env/Support(*)) @ {parent} : invoke : *"),
            &format!("agent(?env/Support(*)) @ {child} : invoke : *"),
        )
    };
    assert!(covers("?env", "?env/Support(*)"));
    assert!(covers("?env", "?env"));
    assert!(!covers("?env/Support(*)", "?env"));
    assert!(!covers("/acme/**", "?env/Support(*)"));
    assert!(!covers("/acme/**", "?env"));
    assert!(!covers("/acme/**", "/acme/customer-1/-/shop/prod"));
    assert!(covers("/acme/**", "/acme/customer-1"));
    assert!(!covers("/acme/customer-1", "/acme/**"));
    let shop = "/acme/customer-1/-/shop/*";
    assert!(covers(shop, "/acme/customer-1/-/shop/prod"));
    assert!(covers(shop, "/acme/customer-1/-/shop/staging/Support(*)"));
    assert!(covers(
        shop,
        &format!("/acme/customer-1/-/shop/prod/{}", "pdf")
    ));
    assert!(covers(shop, &w.id(0)));
    assert!(!covers(shop, &w.id(3)));
    assert!(!covers(shop, "/acme/customer-1"));
    assert!(!covers(shop, "/acme/customer-1/-/billing/prod"));
    assert!(!covers(shop, "/acme/customer-1/team/-/shop/prod"));
    assert!(!covers(shop, "*"));
    assert!(!covers("/**", "*"));
    assert!(!covers("(*,*)", "*"));
    assert!(covers("*", "*"));
    assert!(covers("*", PERSON));
    assert!(covers("*", "?agent"));
    assert!(covers(&format!("[{PERSON}, {shop}]"), &w.id(0)));
    assert!(!covers(
        &format!("[{PERSON}, {shop}]"),
        &format!("[{}, /acme/ci]", w.id(0))
    ));
}

#[test]
fn environment_patterns_admit_later_environments_and_nothing_else() {
    let w = world();
    let grant = w.grant(
        "agent(/acme/customer-1/-/shop/prod/Support(*)) @ /acme/customer-1/-/shop/* : invoke : answer",
    );
    assert!(grant.admits(&w.agent_pair(0), &w));
    assert!(grant.admits(&w.agent_pair(1), &w));
    assert!(grant.admits(&w.agent_pair(2), &w));
    assert!(!grant.admits(&w.agent_pair(3), &w));
    assert!(!grant.admits(&w.agent_pair(4), &w));
    assert!(!grant.admits(&w.account_pair(0), &w));
    assert!(!grant.admits(&Pair::new("https://login.acme.example", "alice"), &w));
    assert!(grant.admits(&w.tool_pair(SHOP_PROD, "pdf"), &w));
    assert!(grant.admits(&w.tool_pair(SHOP_STAGING, "pdf"), &w));
    assert!(!grant.admits(&w.tool_pair(BILLING_PROD, "pdf"), &w));
    assert!(!grant.admits(&w.tool_pair(TEAM_SHOP_PROD, "pdf"), &w));

    let applications = w.grant(
        "agent(/acme/customer-1/-/shop/prod/Support(*)) @ /acme/customer-1/-/*/* : invoke : answer",
    );
    assert!(applications.admits(&w.agent_pair(3), &w));
    assert!(applications.admits(&w.tool_pair(BILLING_PROD, "pdf"), &w));
    assert!(!applications.admits(&w.agent_pair(4), &w));
    assert!(!applications.admits(&w.tool_pair(TEAM_SHOP_PROD, "pdf"), &w));
    assert!(!applications.admits(&w.account_pair(0), &w));
    assert!(applications.contains(&grant, &w));
    assert!(!grant.contains(&applications, &w));

    let pdf = w.grant(
        "agent(/acme/customer-1/-/shop/prod/Support(*)) @ /acme/customer-1/-/shop/prod/pdf : invoke : answer",
    );
    assert!(pdf.admits(&w.tool_pair(SHOP_PROD, "pdf"), &w));
    assert!(!pdf.admits(&w.tool_pair(SHOP_PROD, "csv"), &w));
    assert!(!pdf.admits(&w.tool_pair(SHOP_STAGING, "pdf"), &w));
    assert!(grant.contains(&pdf, &w));

    let account = w.grant(
        "agent(/acme/customer-1/-/shop/prod/Support(*)) @ /acme/customer-1 : invoke : answer",
    );
    assert!(account.admits(&w.account_pair(0), &w));
    assert!(!account.admits(&w.agent_pair(0), &w));
    assert!(!grant.contains(&account, &w));
    assert!(!applications.contains(&account, &w));
    let source = Card {
        grants: vec![grant],
        ..w.card(1, &[], &[])
    };
    let derived = source.derive(
        Derivation {
            grants: vec![account],
            ..Derivation::default()
        },
        CardId::Stored(Uuid::from_u128(2)),
        at(NOW),
        &w,
    );
    assert!(matches!(
        derived,
        Err(ContainmentError::GrantNotContained(_))
    ));
}

#[test]
fn pairs_and_exact_selectors_cover_each_other() {
    let w = world();
    let pair = |p: &Pair| format!("({:?},{:?})", p.issuer, p.subject);
    let covers = |parent: &str, child: &str| {
        w.contains(
            &format!("agent(?env/Support(*)) @ {parent} : invoke : *"),
            &format!("agent(?env/Support(*)) @ {child} : invoke : *"),
        )
    };
    let agent = pair(&w.agent_pair(0));
    assert!(covers(&agent, &w.id(0)));
    assert!(covers(&w.id(0), &agent));
    assert!(!covers(&agent, &w.id(1)));
    let account = pair(&w.account_pair(0));
    assert!(covers(&account, "/acme/customer-1"));
    assert!(covers("/acme/customer-1", &account));
    assert!(covers("/acme/**", &account));
    assert!(!covers(&account, "/acme/ci"));
    assert!(covers(&format!("({GOLEM:?},*)"), "/acme/**"));
    assert!(covers(&format!("({GOLEM:?},*)"), &w.id(0)));
    assert!(!covers(&format!("({GOLEM:?},*)"), PERSON));
    assert!(!covers(&format!("({GOLEM:?},*)"), "*"));
    assert!(covers(r#"("https://login.acme.example",*)"#, PERSON));
    assert!(!covers(PERSON, r#"("https://login.acme.example","bob")"#));
    assert!(!covers(PERSON, &w.id(0)));
    let mut stale = w.grant(&format!(
        "agent(?env/Support(*)) @ {} : invoke : *",
        w.id(0)
    ));
    stale
        .agent_fingerprints
        .insert(w.agents[0].id, AgentFingerprint(Uuid::from_u128(999)));
    let by_pair = w.grant(&format!("agent(?env/Support(*)) @ {agent} : invoke : *"));
    assert!(!by_pair.contains(&stale, &w));
    assert!(!stale.contains(&by_pair, &w));
}

#[test]
fn placeholders_are_kept_or_resolved_for_one_principal() {
    let w = world();
    let source = "filesystem(?agent) @ * : read : /data/**";
    let s = w.id(0);
    let k = w.id(1);
    assert!(w.contains(
        source,
        "filesystem(?agent) @ ?env/Worker(*) : read : /data/a/**"
    ));
    assert!(w.contains(source, &format!("filesystem({s}) @ {s} : read : /data/**")));
    assert!(!w.contains(source, &format!("filesystem({s}) @ {k} : read : /data/**")));
    assert!(!w.contains(
        source,
        &format!("filesystem({s}) @ [{s}, {k}] : read : /data/**")
    ));
    assert!(!w.contains(source, &format!("filesystem({s}) @ * : read : /data/**")));
    assert!(!w.contains(
        source,
        &format!("filesystem({s}) @ /acme/customer-1 : read : /data/**")
    ));
    let workers = "filesystem(?agent) @ /acme/customer-1/-/shop/prod/Worker(*) : read : /data/**";
    assert!(w.contains(workers, &format!("filesystem({k}) @ {k} : read : /data/**")));
    assert!(!w.contains(workers, &format!("filesystem({s}) @ {s} : read : /data/**")));
    assert!(!w.contains(
        &format!("filesystem({s}) @ {s} : read : /data/**"),
        "filesystem(?agent) @ * : read : /data/**"
    ));
    assert!(w.contains(
        &format!("filesystem({s}) @ {s} : read : /data/**"),
        &format!("filesystem(?agent) @ {s} : read : /data/**")
    ));
    assert!(w.contains(
        "principal-secret(?env) @ * : hold : *",
        &format!("principal-secret({k}) @ {s} : hold : tokens.*")
    ));
    assert!(!w.contains(
        "principal-secret(?env) @ * : hold : *",
        &format!("principal-secret({}) @ {s} : hold : tokens.*", w.id(2))
    ));

    let grant = w.grant(source);
    let narrowed = grant.narrow_for(&w.agent_pair(0), &w).unwrap();
    assert_eq!(
        narrowed.to_string(),
        format!("filesystem({s}) @ {s} : read : /data/**")
    );
    assert!(grant.contains(&narrowed, &w));
    for (text, pair, owner) in [
        (source, w.agent_pair(0), s.clone()),
        (
            "filesystem(?env) @ * : read : /data/**",
            w.agent_pair(1),
            "/acme/customer-1/-/shop/prod".to_string(),
        ),
        (
            "principal-secret({ self }) @ * : hold : tokens.*",
            w.tool_pair(SHOP_STAGING, "pdf"),
            "/acme/customer-1/-/shop/staging/pdf".to_string(),
        ),
    ] {
        let narrowed = w.grant(text).narrow_for(&pair, &w).unwrap();
        assert_eq!(narrowed.owner().to_string(), owner);
        let json = serde_json::to_string(&narrowed).unwrap();
        assert_eq!(serde_json::from_str::<Grant>(&json).unwrap(), narrowed);
        let bytes = desert_rust::serialize_to_byte_vec(&narrowed).unwrap();
        assert_eq!(desert_rust::deserialize::<Grant>(&bytes).unwrap(), narrowed);
    }
    assert!(matches!(
        grant.narrow_for(&w.account_pair(0), &w),
        Err(ContainmentError::PlaceholderHasNoValue)
    ));
    assert!(matches!(
        w.grant(workers).narrow_for(&w.agent_pair(0), &w),
        Err(ContainmentError::NotAdmitted)
    ));
    let person = w
        .grant("filesystem(/acme/customer-1/**) @ * : read : *")
        .narrow_for(&Pair::new("https://login.acme.example", "alice"), &w)
        .unwrap();
    assert_eq!(
        person.recipient().to_string(),
        PERSON,
        "a person keeps the exact pair"
    );

    let mut earlier = w.grant(&format!("oplog({}) @ * : read : *", w.id(0)));
    earlier
        .agent_fingerprints
        .insert(w.agents[0].id, AgentFingerprint(Uuid::from_u128(999)));
    assert!(matches!(
        earlier.narrow_for(&w.agent_pair(0), &w),
        Err(ContainmentError::AgentLifetimeConflict)
    ));
    assert!(earlier.narrow_for(&w.agent_pair(1), &w).is_ok());

    let mut rooted = world();
    let root = AccountId(Uuid::from_u128(9));
    rooted.accounts.push((root, "/"));
    let root = Pair::new(
        GOLEM,
        GolemSubject::Account { account_id: root }.to_string(),
    );
    let every = rooted.grant("account(?account) @ * : * :");
    assert!(matches!(
        every.narrow_for(&root, &rooted),
        Err(ContainmentError::NarrowingWidens)
    ));
    let narrowed = every.narrow_for(&rooted.account_pair(0), &rooted).unwrap();
    assert_eq!(
        narrowed.to_string(),
        "account(/acme/customer-1) @ /acme/customer-1 : * :"
    );
}

#[test]
fn possession_is_not_admission() {
    let w = world();
    let workers = "filesystem(?agent) @ /acme/customer-1/-/shop/prod/Worker(*) : read : /data/**";
    let source = w.card(1, &[workers], &[]);
    let derived = source
        .derive(
            w.derivation(
                &["filesystem(?agent) @ /acme/customer-1/-/shop/prod/Worker(*) : read : /data/a/**"],
                &[],
            ),
            CardId::Stored(Uuid::from_u128(2)),
            at(NOW),
            &w,
        )
        .unwrap();
    for card in [&source, &derived] {
        assert!(!card.grants[0].admits(&w.agent_pair(0), &w));
        assert!(card.grants[0].admits(&w.agent_pair(1), &w));
    }
}

#[test]
fn exceptions_apply_before_containment() {
    let w = world();
    let read = |path: &str| format!("filesystem(?agent) @ * : read : {path}");
    let excluded = read("/data/secret/**");
    let source = w.card(1, &[&read("/data/**")], &[&excluded]);
    let check = |grants: &[&str], except: &[&str]| {
        source.contains(
            &Card {
                ancestors: vec![source.id.clone()],
                ..w.card(2, grants, except)
            },
            &w,
        )
    };
    assert!(check(&[&read("/data/public/**")], &[]).is_ok());
    assert!(matches!(
        check(&[&read("/data/**")], &[]),
        Err(ContainmentError::ExceptNotKept { .. })
    ));
    assert!(check(&[&read("/data/secret/x/**")], &[]).is_err());
    assert!(check(&[&read("/data/**")], &[&excluded]).is_ok());
    assert!(check(&[&read("/data/**")], &[&read("/data/**")]).is_ok());
    assert!(check(&[&read("/data/**")], &[&read("/data/secret/x/**")]).is_err());
    let k = w.id(1);
    assert!(
        check(
            &[&format!("filesystem({k}) @ {k} : read : /data/**")],
            &[&format!("filesystem({k}) @ {k} : read : /data/secret/**")]
        )
        .is_ok()
    );
    assert!(
        check(
            &[&format!("filesystem({k}) @ {k} : read : /data/**")],
            &[&format!("filesystem({k}) @ {k} : read : /data/secret/x/**")]
        )
        .is_err()
    );

    let a = w.id(0);
    let env = "/acme/customer-1/-/shop/prod";
    let secret = format!("filesystem({a}) @ * : read : /secret/**");
    let source = w.card(
        1,
        &[&format!("filesystem({env}) @ * : read : /**")],
        &[&secret],
    );
    let earlier = AgentFingerprint(Uuid::from_u128(999));
    let at_earlier = |text: String| {
        let mut grant: Grant = text.parse().unwrap();
        grant.agent_fingerprints.insert(w.agents[0].id, earlier);
        grant
    };
    let child = |except: Vec<Grant>| Card {
        ancestors: vec![source.id.clone()],
        grants: vec![at_earlier(format!("filesystem({env}) @ {a} : read : /**"))],
        except,
        ..w.card(2, &[], &[])
    };
    assert!(matches!(
        source.contains(
            &child(vec![at_earlier(format!(
                "filesystem({a}) @ {a} : read : /secret/**"
            ))]),
            &w
        ),
        Err(ContainmentError::ExceptNotKept { .. })
    ));
    assert!(source.contains(&child(vec![w.grant(&secret)]), &w).is_ok());

    let k = w.id(1);
    let check = |except_recipient: &str| {
        let source = w.card(
            1,
            &["filesystem(?env) @ * : read : /data/**"],
            &[&format!(
                "filesystem(?env) @ {except_recipient} : read : /data/secret/**"
            )],
        );
        source.contains(
            &Card {
                ancestors: vec![source.id.clone()],
                ..w.card(
                    2,
                    &[&format!("filesystem(?env) @ {k} : read : /data/**")],
                    &[],
                )
            },
            &w,
        )
    };
    // The exception names agent 0, and the child serves agent 1 only.
    assert!(check(&a).is_ok());
    assert!(matches!(
        check("?env"),
        Err(ContainmentError::ExceptNotKept { .. })
    ));
    assert!(matches!(
        check(&k),
        Err(ContainmentError::ExceptNotKept { .. })
    ));

    let shop = "/acme/customer-1/-/shop/prod";
    let staging = w.id(2);
    let check = |owner: &str, recipient: &str, child_grant: &str, kept: Grant| {
        let source = w.card(
            1,
            &[&format!("filesystem({owner}) @ * : read : /data/**")],
            &[&format!(
                "filesystem({owner}) @ {recipient} : read : /data/secret/**"
            )],
        );
        source.contains(
            &Card {
                ancestors: vec![source.id.clone()],
                except: vec![kept],
                ..w.card(2, &[child_grant], &[])
            },
            &w,
        )
    };
    let only_k = format!("filesystem({k}) @ {k} : read : /data/**");
    let secret = |owner: &str, recipient: &str| {
        w.grant(&format!(
            "filesystem({owner}) @ {recipient} : read : /data/secret/**"
        ))
    };
    // A name never proves that an exception does not apply, so these children must keep it.
    let named = "/acme/customer-1/-/shop/staging";
    assert!(check("?agent", named, &only_k, secret(&k, named)).is_ok());
    assert!(
        check(
            "?env",
            named,
            &format!("filesystem({shop}) @ {k} : read : /data/**"),
            secret(shop, named)
        )
        .is_ok()
    );
    let mut earlier = secret(&k, named);
    earlier
        .agent_fingerprints
        .insert(w.agents[1].id, AgentFingerprint(Uuid::from_u128(999)));
    for kept in [secret(&staging, named), secret(&k, &k), earlier] {
        assert!(matches!(
            check("?agent", named, &only_k, kept),
            Err(ContainmentError::ExceptNotKept { .. })
        ));
    }
    assert!(matches!(
        check(
            "?agent",
            &a,
            &format!("filesystem(?agent) @ [{k}, {staging}] : read : /data/**"),
            secret(&k, &a)
        ),
        Err(ContainmentError::ExceptNotKept { .. })
    ));
    for (recipient, resolved) in [("?env", shop.to_string()), ("?agent", k.clone())] {
        let kept = secret(&k, &resolved);
        assert!(kept.admits(&w.agent_pair(1), &w));
        assert!(check("?agent", recipient, &only_k, kept).is_ok());
        for kept in [
            secret(&k, recipient),
            secret(&k, "/acme/customer-1/-/shop/staging"),
        ] {
            assert!(matches!(
                check("?agent", recipient, &only_k, kept),
                Err(ContainmentError::ExceptNotKept { .. })
            ));
        }
    }
    assert!(matches!(
        check(
            shop,
            "?env",
            &format!("filesystem({shop}) @ {PERSON} : read : /data/**"),
            secret(shop, shop)
        ),
        Err(ContainmentError::ExceptNotKept { .. })
    ));

    let unrecorded: Grant = format!("filesystem({k}) @ * : read : /data/secret/**")
        .parse()
        .unwrap();
    let source = Card {
        except: vec![unrecorded.clone()],
        ..w.card(1, &["filesystem(?env) @ * : read : /data/**"], &[])
    };
    let check = |child_grant: &str, except: Vec<Grant>| {
        source.contains(
            &Card {
                ancestors: vec![source.id.clone()],
                except,
                ..w.card(2, &[child_grant], &[])
            },
            &w,
        )
    };
    let for_a = format!("filesystem({shop}) @ {a} : read : /data/**");
    let mut filled_in = unrecorded.clone();
    filled_in
        .agent_fingerprints
        .insert(w.agents[0].id, w.agents[0].fingerprint);
    assert!(
        check(
            "filesystem(?env) @ * : read : /data/**",
            vec![unrecorded.clone()]
        )
        .is_ok()
    );
    assert!(check(&for_a, vec![filled_in]).is_ok());
    for except in [vec![], vec![secret(&k, "*")]] {
        assert!(matches!(
            check("filesystem(?env) @ * : read : /data/**", except),
            Err(ContainmentError::ExceptNotKept { .. })
        ));
    }

    let account = |n: u128| {
        Pair::new(
            GOLEM,
            GolemSubject::Account {
                account_id: AccountId(Uuid::from_u128(n)),
            }
            .to_string(),
        )
    };
    for n in [1, 77] {
        let source = w.card(
            1,
            &["account(/acme/**) @ * : view :"],
            &[&format!("account(/acme/**) @ {} : view :", account(n))],
        );
        let child = Card {
            ancestors: vec![source.id.clone()],
            ..w.card(2, &["account(/acme/**) @ /acme/customer-1 : view :"], &[])
        };
        assert!(matches!(
            source.contains(&child, &w),
            Err(ContainmentError::ExceptNotKept { .. })
        ));
    }

    let source = w.card(
        1,
        &["filesystem(?agent) @ * : read : *"],
        &[&format!(
            "filesystem(?agent) @ * : read : /{}x",
            "**/".repeat(40)
        )],
    );
    let child = Card {
        ancestors: vec![source.id.clone()],
        ..w.card(
            2,
            &[&format!(
                "filesystem(?agent) @ * : read : /{}y",
                "a/".repeat(40)
            )],
            &[],
        )
    };
    let started = std::time::Instant::now();
    assert!(source.contains(&child, &w).is_ok());
    assert!(started.elapsed() < Duration::from_secs(5));
    for n in [16, 40] {
        let child = Card {
            ancestors: vec![source.id.clone()],
            ..w.card(
                2,
                &[&format!(
                    "filesystem(?agent) @ * : read : /{}y",
                    "a/".repeat(n)
                )],
                &[&format!(
                    "filesystem(?agent) @ * : read : /{}x",
                    "**/".repeat(n)
                )],
            )
        };
        let started = std::time::Instant::now();
        assert!(source.contains(&child, &w).is_ok());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    let fs = |verb: &str, path: &str| format!("filesystem(?agent) @ * : {verb} : {path}");
    let viewing = ["read", "list", "stat"].map(|verb| fs(verb, "/data/**"));
    let source = w.card(1, &viewing.each_ref().map(String::as_str), &[]);
    let check = |except: &[String]| {
        let except: Vec<&str> = except.iter().map(String::as_str).collect();
        source.contains(
            &Card {
                ancestors: vec![source.id.clone()],
                ..w.card(2, &[&fs("*", "/data/**")], &except)
            },
            &w,
        )
    };
    let without =
        |verbs: &[&str]| -> Vec<String> { verbs.iter().map(|verb| fs(verb, "/data/**")).collect() };
    assert!(check(&without(&["write", "delete", "mount"])).is_ok());
    assert!(matches!(
        check(&without(&["write", "mount"])),
        Err(ContainmentError::GrantNotContained(piece))
            if piece.to_string() == fs("delete", "/data/**")
    ));
    let mut partial = without(&["write", "mount"]);
    partial.push(fs("delete", "/data/tmp/**"));
    assert!(check(&partial).is_err());
    let every =
        ["read", "write", "list", "stat", "delete", "mount"].map(|verb| fs(verb, "/data/**"));
    let named = w.card(3, &every.each_ref().map(String::as_str), &[]);
    assert!(
        named
            .contains(
                &Card {
                    ancestors: vec![named.id.clone()],
                    ..w.card(4, &[&fs("*", "/data/**")], &[])
                },
                &w
            )
            .is_ok()
    );
    assert!(
        named
            .contains(
                &Card {
                    ancestors: vec![named.id.clone()],
                    ..w.card(4, &[&fs("*", "/**")], &[])
                },
                &w
            )
            .is_err()
    );

    let tool = "tool(/acme/customer-1/-/shop/prod/git)";
    let source = w.card(
        1,
        &[&format!("{tool} @ * : invoke : push")],
        &[&format!("{tool} @ * : invoke : push --force")],
    );
    let check = |grants: &[String], except: &[String]| {
        let grants: Vec<&str> = grants.iter().map(String::as_str).collect();
        let except: Vec<&str> = except.iter().map(String::as_str).collect();
        source.contains(
            &Card {
                ancestors: vec![source.id.clone()],
                ..w.card(2, &grants, &except)
            },
            &w,
        )
    };
    let push_origin = format!("{tool} @ * : invoke : push origin");
    let force = format!("{tool} @ * : invoke : push --force");
    assert!(
        check(
            std::slice::from_ref(&push_origin),
            std::slice::from_ref(&force)
        )
        .is_ok()
    );
    assert!(check(std::slice::from_ref(&push_origin), &[]).is_err());
    assert!(
        check(
            &[format!("{tool} @ * : invoke : *")],
            std::slice::from_ref(&force)
        )
        .is_err()
    );
    let unrestricted = w.card(3, &[&format!("{tool} @ * : invoke : push")], &[]);
    assert!(
        unrestricted
            .contains(
                &Card {
                    ancestors: vec![unrestricted.id.clone()],
                    ..w.card(4, &[&push_origin], &[])
                },
                &w
            )
            .is_ok()
    );

    let x = CardId::Stored(Uuid::from_u128(500));
    let y = CardId::Stored(Uuid::from_u128(501));
    let except_x = format!("card(?env) @ * : revoke : {x}");
    let source = w.card(5, &["card(?env) @ * : revoke : *"], &[&except_x]);
    let revoke_y = format!("card(?env) @ * : revoke : {y}");
    let child = |except: &[&str]| Card {
        ancestors: vec![source.id.clone()],
        ..w.card(6, &[&revoke_y], except)
    };
    assert!(matches!(
        source.contains(&child(&[]), &w),
        Err(ContainmentError::ExceptNotKept { .. })
    ));
    assert!(source.contains(&child(&[&except_x]), &w).is_ok());
}

fn derive(
    w: &World,
    source: &Card,
    grants: &[&str],
    except: &[&str],
) -> Result<(), ContainmentError> {
    source.contains(
        &Card {
            ancestors: vec![source.id.clone()],
            ..w.card(2, grants, except)
        },
        w,
    )
}

#[test]
fn an_exception_that_never_admits_the_one_principal_of_the_child_needs_no_copy() {
    let w = world();
    let shop = "/acme/customer-1/-/shop/prod";
    let (a, k, staging) = (w.id(0), w.id(1), w.id(2));
    let pair = |pair: &Pair| {
        PrincipalPattern::Pair(PairPattern {
            issuer: PairPart::Text(pair.issuer.clone()),
            subject: PairPart::Text(pair.subject.clone()),
        })
        .to_string()
    };
    // The source removes `/data/secret/**` for `except`. The child allows `/data/**` to
    // `holder` only, and it has no exception of its own.
    let source = |except: &str| {
        w.card(
            1,
            &[&format!("filesystem({shop}) @ * : read : /data/**")],
            &[&format!(
                "filesystem({shop}) @ {except} : read : /data/secret/**"
            )],
        )
    };
    let derive_from = |source: &Card, holder: &str| {
        source.contains(
            &Card {
                ancestors: vec![source.id.clone()],
                ..w.card(
                    2,
                    &[&format!("filesystem({shop}) @ {holder} : read : /data/**")],
                    &[],
                )
            },
            &w,
        )
    };
    let no_copy = |except: &str, holder: &str| derive_from(&source(except), holder).is_ok();
    let copy = |except: &str, holder: &str| {
        matches!(
            derive_from(&source(except), holder),
            Err(ContainmentError::ExceptNotKept { .. })
        )
    };

    // An agent ID and a pair of another issuer never change, so they prove it.
    let acme_person = r#"("https://login.acme.example",*)"#;
    for except in [
        a.clone(),
        staging.clone(),
        format!("[{a}, {staging}]"),
        PERSON.to_string(),
        acme_person.to_string(),
    ] {
        assert!(no_copy(&except, &k), "{except}");
    }

    // A pair of the Golem issuer never proves it, also when the directory does not know the
    // agent, and also for another agent.
    let unknown = Pair::new(
        GOLEM,
        GolemSubject::Agent {
            agent_id: AgentId::from_parts(7, 88).as_uuid(),
            fingerprint: AgentFingerprint(Uuid::from_u128(288)),
        }
        .to_string(),
    );
    for except in [
        pair(&unknown),
        pair(&w.agent_pair(0)),
        format!("({GOLEM:?},*)"),
    ] {
        assert!(copy(&except, &k), "{except}");
    }

    // A name never proves it: an account, an environment, a tool and an agent type, none of
    // which admits agent 1 today.
    for except in [
        "/acme/ci".to_string(),
        "/acme/customer-1/-/shop/staging".to_string(),
        format!("{shop}/git"),
        format!("{shop}/Support(*)"),
    ] {
        assert!(copy(&except, &k), "{except}");
    }

    // A person of another issuer.
    for except in [
        PERSON,
        acme_person,
        r#"(*,"alice")"#,
        "*",
        &format!("({GOLEM:?},*)"),
    ] {
        assert!(copy(except, PERSON), "{except}");
    }
    for except in [
        r#"("https://login.acme.example","bob")"#,
        r#"("https://login.other.example","alice")"#,
        r#"("https://login.other.example",*)"#,
        &a,
    ] {
        assert!(no_copy(except, PERSON), "{except}");
    }

    // The same agent ID at another lifetime is not a proof: a keyed agent can be created
    // again with the same ID.
    let mut earlier = source(&k);
    earlier.except[0]
        .agent_fingerprints
        .insert(w.agents[1].id, AgentFingerprint(Uuid::from_u128(999)));
    assert!(matches!(
        derive_from(&earlier, &k),
        Err(ContainmentError::ExceptNotKept { .. })
    ));

    // Every pattern of the exception's recipient must be apart from the principal.
    assert!(copy(&format!("[{a}, /acme/customer-1/-/shop/staging]"), &k));
    assert!(copy(&format!("[{a}, {k}]"), &k));

    // The proof is for a child with one principal only. A list, or a pair with a wildcard, can
    // name more.
    assert!(copy(&a, &format!("[{k}, {staging}]")));
    let other_alice = r#"("https://login.other.example","alice")"#;
    assert!(copy(other_alice, r#"(*,"alice")"#));
    let other_bob = r#"("https://login.other.example","bob")"#;
    assert!(copy(other_bob, r#"("https://login.other.example",*)"#));

    // The child can name its agent as a pair of the Golem issuer. A Golem pair of an account
    // or a tool proves nothing.
    assert!(no_copy(&a, &pair(&w.agent_pair(1))));
    assert!(copy(&k, &pair(&w.agent_pair(1))));
    assert!(copy(&a, &pair(&w.account_pair(0))));
    assert!(copy(&a, &pair(&w.tool_pair(SHOP_PROD, "git"))));
}

#[test]
fn an_exception_with_the_wildcard_verb_removes_the_verbs_that_a_grant_must_name() {
    let w = world();
    let a = w.id(0);
    let support = "agent(/acme/customer-1/-/shop/prod/Support(*)) @ * : limit :".to_string();
    // The source grant, the source exception with the wildcard verb, and the child grant.
    let mut cases = vec![
        (
            support.clone(),
            format!("agent({a}) @ * : * : *"),
            format!("agent({a}) @ * : limit :"),
        ),
        (
            "account(/) @ * : view-installation :".to_string(),
            "account(?account) @ * : * :".to_string(),
            "account(/) @ * : view-installation :".to_string(),
        ),
        (
            "artifact(art-1) @ * : read :".to_string(),
            "artifact(?env) @ * : * : *".to_string(),
            "artifact(art-1) @ * : read :".to_string(),
        ),
        (
            "package(/acme) @ * : publish :".to_string(),
            "package(pkg-1) @ * : * :".to_string(),
            "package(/acme) @ * : publish :".to_string(),
        ),
    ];
    for (class, owner, verb, resource) in [
        ("tool", "/acme/customer-1/-/shop/prod/git", "limit", ""),
        ("tool", "/acme/customer-1/-/shop/prod/git", "view", ""),
        ("account", "/acme/**", "limit", ""),
        ("network", "/acme/customer-1", "prove-identity", " *"),
        ("secret", "?env", "view", " *"),
        ("secret", "?env", "create", " *"),
        ("secret", "?env", "update", " *"),
        ("secret", "?env", "delete", " *"),
        ("principal-secret", "?env", "update", " *"),
    ] {
        let grant = format!("{class}({owner}) @ * : {verb} :{resource}");
        let wildcard = if class == "account" { "" } else { " *" };
        cases.push((
            grant.clone(),
            format!("{class}({owner}) @ * : * :{wildcard}"),
            grant,
        ));
    }
    for (grant, except, child) in &cases {
        let source = w.card(1, &[grant], &[except]);
        assert!(
            matches!(
                derive(&w, &source, &[child], &[]),
                Err(ContainmentError::ExceptNotKept { .. })
            ),
            "{child} without {except}"
        );
        assert!(
            derive(&w, &source, &[child], &[except]).is_ok(),
            "{child} with {except}"
        );
    }

    // A child exception with the wildcard verb removes a piece whose verb a grant must name, so
    // the piece needs no source grant.
    let source = w.card(
        1,
        &["agent(/acme/customer-1/-/shop/prod/Support(*)) @ * : invoke : *"],
        &[],
    );
    let limit = format!("agent({a}) @ * : limit :");
    assert!(
        derive(
            &w,
            &source,
            &[&limit],
            &[&format!("agent({a}) @ * : * : *")]
        )
        .is_ok()
    );
    assert!(matches!(
        derive(&w, &source, &[&limit], &[]),
        Err(ContainmentError::GrantNotContained(_))
    ));
}

#[test]
fn an_owner_placeholder_keeps_an_exception_only_for_the_same_principals() {
    let w = world();
    let any_environment = "?account/-/*/*";
    let invoke = |owner: &str| format!("agent({owner}) @ * : invoke : *");
    let read = |owner: &str| format!("filesystem({owner}) @ * : read : /data/secret/**");
    let agents = invoke("/acme/**");
    let files = "filesystem(/acme/**) @ * : read : /data/**".to_string();
    // The source grant, the source exception, the child exception, and whether the child
    // exception keeps the source exception.
    let cases = [
        (&agents, invoke("?agent"), invoke("?env"), false),
        (&agents, invoke("?env"), invoke(any_environment), false),
        (&agents, invoke("?agent"), invoke(any_environment), false),
        (&files, read("{ self }"), read(any_environment), false),
        (&files, read("{ self }"), read("?env"), false),
        (&agents, invoke("?env"), invoke("?app/*"), true),
        (
            &agents,
            invoke("?env"),
            "agent(?env) @ * : * : *".to_string(),
            true,
        ),
        (
            &agents,
            invoke("?agent"),
            "agent(?agent) @ * : * : *".to_string(),
            true,
        ),
        (
            &files,
            read("{ self }"),
            "filesystem({ self }) @ * : * : /data/**".to_string(),
            true,
        ),
    ];
    for (grant, except, kept, accepted) in &cases {
        let source = w.card(1, &[grant], &[except]);
        let result = derive(&w, &source, &[grant], &[kept]);
        if *accepted {
            assert!(result.is_ok(), "{kept} keeps {except}: {result:?}");
        } else {
            assert!(
                matches!(result, Err(ContainmentError::ExceptNotKept { .. })),
                "{kept} does not keep {except}: {result:?}"
            );
        }
    }
}

#[test]
fn network_exceptions_compare_with_the_rules_that_remove() {
    let w = world();
    let connect = |host: &str| format!("network(/acme) @ * : connect : {host}");
    let check = |source_except: &str, child_grant: &str, child_except: &str| {
        let source = w.card(
            1,
            &[&connect("*"), "network(/acme) @ * : prove-identity : *"],
            &[source_except],
        );
        derive(&w, &source, &[child_grant], &[child_except])
    };
    let not_kept = |result: Result<(), ContainmentError>| {
        matches!(result, Err(ContainmentError::ExceptNotKept { .. }))
    };
    let all = connect("*");
    assert!(check(&connect("10.0.0.1"), &all, &connect("*.0.0.1")).is_ok());
    assert!(not_kept(check(
        &connect("10.0.0.1"),
        &all,
        &connect("10.0.0.2")
    )));
    for source_except in [connect("*"), connect("10.0.0.2")] {
        assert!(not_kept(check(&source_except, &all, &connect("*.0.0.1"))));
    }
    assert!(not_kept(check(
        &connect("10.0.0.1"),
        &all,
        &connect("10.0.0.1:443")
    )));
    // A pattern without ports also names port 0, which the range `1-65535` leaves out.
    assert!(not_kept(check(
        &connect("10.0.0.1"),
        &all,
        &connect("10.0.0.1:1-65535")
    )));
    assert!(check(&connect("10.0.0.1:443"), &all, &connect("10.0.0.1:1-65535")).is_ok());
    // An exception blocks every port from its lowest to its highest port. So the range `0-65535`
    // names every port, as a pattern without ports does, and the range `443-443` names port 443.
    for (source_except, child_except) in [
        ("db.example.com", "db.example.com:0-65535"),
        ("db.example.com:0-65535", "db.example.com"),
        ("*", "*:0-65535"),
        ("*:0-65535", "*"),
        ("db.example.com:443-443", "db.example.com:443"),
        ("db.example.com:443", "db.example.com:443-443"),
        ("*:443-443", "*:443"),
        ("*:443", "*:443-443"),
    ] {
        assert!(
            check(&connect(source_except), &all, &connect(child_except)).is_ok(),
            "{source_except} {child_except}"
        );
    }
    for (source_except, child_except) in [
        ("db.example.com:443-443", "db.example.com:444"),
        ("db.example.com:443", "db.example.com:444-444"),
    ] {
        assert!(
            not_kept(check(&connect(source_except), &all, &connect(child_except))),
            "{source_except} {child_except}"
        );
    }

    let database = "network(/acme) @ * : * : db.example.com";
    assert!(
        check(
            database,
            &connect("*.example.com"),
            &connect("db.example.com")
        )
        .is_ok()
    );
    assert!(not_kept(check(
        database,
        "network(/acme) @ * : prove-identity : *.example.com",
        &connect("db.example.com")
    )));
}

#[test]
fn a_network_exception_with_the_same_host_and_ports_removes_the_grant() {
    let w = world();
    let connect = |host: &str| format!("network(/acme) @ * : connect : {host}");
    let source = w.card(1, &[], &[]);
    let grant = connect("db.example.com:443");
    // The evaluator refuses a part that names an address lookup, so the child allows nothing.
    assert!(derive(&w, &source, &[&grant], &[&grant]).is_ok());
    assert!(matches!(
        derive(&w, &source, &[&grant], &[&connect("db.example.com:80")]),
        Err(ContainmentError::GrantNotContained(_))
    ));
    // The range `443-443` names port 443 only, as the port `443` does.
    let range = connect("db.example.com:443-443");
    assert!(derive(&w, &source, &[&range], &[&grant]).is_ok());
    assert!(derive(&w, &source, &[&grant], &[&range]).is_ok());
    assert!(matches!(
        derive(&w, &source, &[&range], &[&connect("db.example.com:444")]),
        Err(ContainmentError::GrantNotContained(_))
    ));
}

#[test]
fn an_exception_for_the_calling_agent_keeps_the_lifetimes_that_it_names() {
    let mut w = world();
    let invocation = Uuid::from_u128(0x1_0000_0000_0000_4000_8000_0000_0001).to_string();
    w.entities.push((
        Class::Invocation,
        invocation.clone(),
        EntityOwner::Agent {
            agent_id: w.agents[0].id,
            fingerprint: w.agents[0].fingerprint,
        },
    ));
    let a = w.id(0);
    let k = w.id(1);
    let grant = "invocation(/acme/**) @ * : cancel : *";
    let cancel = |owner: &str| format!("invocation({owner}) @ ?agent : cancel : *");
    let source = w.card(1, &[grant], &[&cancel(&invocation)]);
    // The child exception records the current lifetime of agent 0, so it does not remove the
    // calls of a later lifetime that the source exception removes.
    assert!(matches!(
        derive(&w, &source, &[grant], &[&cancel(&a)]),
        Err(ContainmentError::ExceptNotKept { .. })
    ));
    assert!(derive(&w, &source, &[grant], &[&cancel(&invocation)]).is_ok());

    let read = |recipient: &str| format!("filesystem(?env) @ {recipient} : read : /data/secret/**");
    let files = "filesystem(?env) @ * : read : /data/**";
    let source = w.card(1, &[files], &[&read(&a)]);
    assert!(derive(&w, &source, &[files], &[&read(&format!("[{a}, {k}]"))]).is_ok());
}

#[test]
fn lifetimes_flow_down_and_never_restart() {
    let w = world();
    let grant = "filesystem(?agent) @ ?agent : read : /data/**";
    let source = Card {
        bounds: vec![Bound::Time(at(NOW + 60 * DAY))],
        ..w.card(1, &[grant], &[])
    };
    let derive = |card: &Card, expires_in: Option<u64>, now: u64, id: u128| {
        card.derive(
            Derivation {
                expires_in: expires_in.map(|days| Duration::from_millis(days * DAY)),
                ..w.derivation(&[grant], &[])
            },
            CardId::Stored(Uuid::from_u128(id)),
            at(now),
            &w,
        )
    };
    let shorter = derive(&source, Some(30), NOW, 2).unwrap();
    assert_eq!(ends(&shorter), [at(NOW + 60 * DAY), at(NOW + 30 * DAY)]);
    let longer = derive(&source, Some(90), NOW, 3).unwrap();
    assert_eq!(ends(&longer).into_iter().min(), Some(at(NOW + 60 * DAY)));

    let later = derive(&shorter, None, NOW + 10 * DAY, 4).unwrap();
    assert_eq!(ends(&later).into_iter().min(), Some(at(NOW + 30 * DAY)));
    let renewed = derive(&shorter, Some(30), NOW + 10 * DAY, 5).unwrap();
    assert_eq!(ends(&renewed).into_iter().min(), Some(at(NOW + 30 * DAY)));
    assert!(matches!(
        derive(&shorter, None, NOW + 30 * DAY, 6),
        Err(ContainmentError::SourceEnded)
    ));

    let with = |bounds: Vec<Bound>| Card {
        bounds,
        ancestors: vec![source.id.clone()],
        ..w.card(7, &[grant], &[])
    };
    assert!(
        source
            .contains(&with(vec![Bound::Time(at(NOW + 30 * DAY))]), &w)
            .is_ok()
    );
    assert!(matches!(
        source.contains(&with(vec![Bound::Time(at(NOW + 90 * DAY))]), &w),
        Err(ContainmentError::BoundNotKept)
    ));
    assert!(matches!(
        source.contains(&with(vec![]), &w),
        Err(ContainmentError::BoundNotKept)
    ));
    let revoked = Card {
        revoked_at: Some(at(NOW - DAY)),
        ..source.clone()
    };
    assert!(matches!(
        derive(&revoked, None, NOW, 8),
        Err(ContainmentError::SourceEnded)
    ));

    let instant = |text: &str| text.parse::<Timestamp>().unwrap();
    let whole = w
        .card(9, &[grant], &[])
        .derive(
            Derivation {
                bounds: vec![
                    Bound::Time(instant("2030-01-02T05:06:07.008999Z")),
                    Bound::Time(instant("1969-12-31T23:59:59.999500Z")),
                ],
                expires_in: Some(Duration::from_secs(3_600)),
                ..w.derivation(&[grant], &[])
            },
            CardId::Stored(Uuid::from_u128(10)),
            instant("2030-01-02T02:04:05.006789Z"),
            &w,
        )
        .unwrap();
    assert_eq!(
        ends(&whole),
        [
            instant("2030-01-02T05:06:07.008Z"),
            instant("1970-01-01T00:00:00Z"),
            instant("2030-01-02T03:04:05.006Z"),
        ]
    );
    let bytes = desert_rust::serialize_to_byte_vec(&whole).unwrap();
    assert_eq!(desert_rust::deserialize::<Card>(&bytes).unwrap(), whole);
}

#[test]
fn restrictions_flow_down() {
    let w = world();
    let grant = "filesystem(?agent) @ ?agent : read : /data/**";
    let agent_bound = Bound::Agent {
        agent_id: w.agents[0].id,
        fingerprint: w.agents[0].fingerprint,
    };
    let confinement = InvocationRef::Agent {
        agent_id: w.agents[0].id,
        fingerprint: w.agents[0].fingerprint,
        invocation_id: crate::base_model::InvocationId(Uuid::from_u128(9)),
    };
    let source = Card {
        conditions: vec![Condition::SourceNetworks(vec![network("10.0.0.0/8")])],
        bounds: vec![agent_bound.clone()],
        token_permission: true,
        confinement: Some(confinement.clone()),
        ..w.card(1, &[grant], &[])
    };
    let derived = source
        .derive(
            Derivation {
                conditions: vec![Condition::SourceNetworks(vec![network("10.1.0.0/16")])],
                ..w.derivation(&[grant], &[])
            },
            CardId::Stored(Uuid::from_u128(2)),
            at(NOW),
            &w,
        )
        .unwrap();
    assert!(matches!(
        source.derive(
            Derivation {
                conditions: vec![Condition::SourceNetworks(vec![])],
                ..w.derivation(&[grant], &[])
            },
            CardId::Stored(Uuid::from_u128(2)),
            at(NOW),
            &w,
        ),
        Err(ContainmentError::EmptySourceNetworks)
    ));
    assert_eq!(derived.conditions.len(), 2);
    assert_eq!(derived.bounds, std::slice::from_ref(&agent_bound));
    assert_eq!(derived.confinement, Some(confinement));
    assert!(!derived.token_permission);
    assert!(source.contains(&derived, &w).is_ok());

    let child = |conditions: Vec<Condition>, token_permission: bool| Card {
        conditions,
        token_permission,
        ..derived.clone()
    };
    assert!(
        source
            .contains(
                &child(
                    vec![Condition::SourceNetworks(vec![network("10.1.0.0/16")])],
                    true
                ),
                &w
            )
            .is_ok()
    );
    assert!(matches!(
        source.contains(&child(vec![], false), &w),
        Err(ContainmentError::ConditionNotKept)
    ));
    assert!(matches!(
        source.contains(&child(vec![Condition::SourceNetworks(vec![])], false), &w),
        Err(ContainmentError::ConditionNotKept)
    ));
    assert!(matches!(
        source.contains(
            &child(
                vec![Condition::SourceNetworks(vec![network("0.0.0.0/0")])],
                false
            ),
            &w
        ),
        Err(ContainmentError::ConditionNotKept)
    ));
    assert!(matches!(
        source.contains(
            &Card {
                bounds: vec![],
                ..derived.clone()
            },
            &w
        ),
        Err(ContainmentError::BoundNotKept)
    ));
    assert!(matches!(
        source.contains(
            &Card {
                bounds: vec![Bound::Agent {
                    agent_id: w.agents[0].id,
                    fingerprint: AgentFingerprint(Uuid::from_u128(999)),
                }],
                ..derived.clone()
            },
            &w
        ),
        Err(ContainmentError::BoundNotKept)
    ));
    assert!(matches!(
        source.contains(
            &Card {
                confinement: None,
                ..derived.clone()
            },
            &w
        ),
        Err(ContainmentError::ConfinementChanged)
    ));
    let plain = Card {
        token_permission: false,
        ..source.clone()
    };
    assert!(matches!(
        plain.derive(
            Derivation {
                token_permission: true,
                ..w.derivation(&[grant], &[])
            },
            CardId::Stored(Uuid::from_u128(3)),
            at(NOW),
            &w
        ),
        Err(ContainmentError::TokenPermissionNotHeld)
    ));
}

#[test]
fn attaching_gives_a_child_confined_to_the_callee_invocation() {
    let w = world();
    let invocation = |n: usize, id: u128| InvocationRef::Agent {
        agent_id: w.agents[n].id,
        fingerprint: w.agents[n].fingerprint,
        invocation_id: crate::base_model::InvocationId(Uuid::from_u128(id)),
    };
    let (lender, callee) = (invocation(0, 11), invocation(1, 12));
    let id = |n: u128| CardId::Stored(Uuid::from_u128(n));
    let grant = "agent(/acme/customer-1/-/shop/prod/Worker(*)) @ * : invoke : *";
    let held = Card {
        token_permission: true,
        ..w.card(1, &[grant], &[])
    };

    let lent = held
        .attach(&w.agent_pair(0), lender.clone(), id(2), at(NOW), &w)
        .unwrap();
    assert_eq!(lent.grants, held.grants);
    assert_eq!(lent.bounds, vec![Bound::Invocation(lender.clone())]);
    assert_eq!(lent.confinement, Some(lender.clone()));
    assert_eq!(lent.ancestors, vec![held.id.clone()]);
    assert!(lent.token_permission);

    let passed_on = lent
        .attach(&w.agent_pair(1), callee.clone(), id(3), at(NOW), &w)
        .unwrap();
    let both = vec![
        Bound::Invocation(lender.clone()),
        Bound::Invocation(callee.clone()),
    ];
    assert_eq!(passed_on.bounds, both);
    assert_eq!(passed_on.confinement, Some(callee.clone()));
    assert_eq!(passed_on.ancestors, vec![held.id.clone(), lent.id.clone()]);
    let unbound = Card {
        bounds: vec![],
        ..lent.clone()
    };
    assert_eq!(
        unbound
            .attach(&w.agent_pair(1), callee.clone(), id(4), at(NOW), &w)
            .unwrap()
            .bounds,
        both
    );

    let derived = passed_on
        .derive(w.derivation(&[grant], &[]), id(5), at(NOW), &w)
        .unwrap();
    assert_eq!(derived.confinement, Some(callee.clone()));
    assert_eq!(derived.bounds, both);
    assert!(matches!(
        passed_on.contains(
            &Card {
                confinement: Some(lender.clone()),
                ..derived.clone()
            },
            &w
        ),
        Err(ContainmentError::ConfinementChanged)
    ));

    let placeholder = w.card(
        6,
        &["filesystem(?agent) @ /acme/customer-1/-/shop/prod/Worker(*) : read : /data/**"],
        &[],
    );
    let narrowed = placeholder
        .attach(&w.agent_pair(1), callee.clone(), id(7), at(NOW), &w)
        .unwrap();
    assert_eq!(
        narrowed
            .grants
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        vec![
            w.grant(&format!("filesystem({0}) @ {0} : read : /data/**", w.id(1)))
                .to_string()
        ]
    );
    assert_eq!(narrowed.confinement, Some(callee.clone()));

    let literal = Pair::new("example", "literal?env");
    let quoted = w.card(
        13,
        &[
            "agent(/acme/customer-1/-/shop/prod/Worker(*)) @ (\"example\",\"literal?env\") : invoke : *",
            "agent(/acme/customer-1/-/shop/prod/Worker(*)) @ /acme/customer-1/-/shop/prod/Support(*) : invoke : *",
        ],
        &[],
    );
    let copied = quoted
        .attach(&literal, callee.clone(), id(14), at(NOW), &w)
        .unwrap();
    assert_eq!(copied.grants, quoted.grants);

    let tool_self = w.card(
        11,
        &["principal-secret({ self }) @ * : hold : upstream.*"],
        &[],
    );
    let for_tool = tool_self
        .attach(&w.tool_pair(0, "pdf"), callee.clone(), id(12), at(NOW), &w)
        .unwrap();
    assert!(
        for_tool
            .grants
            .iter()
            .all(|grant| matches!(grant.owner(), OwnerPattern::Tool { .. })),
        "{:?}",
        for_tool.grants
    );

    let support_only = w.card(
        8,
        &["agent(/acme/customer-1/-/shop/prod/Worker(*)) @ /acme/customer-1/-/shop/prod/Support(*) : invoke : *"],
        &[],
    );
    assert!(matches!(
        support_only.attach(&w.agent_pair(1), callee.clone(), id(9), at(NOW), &w),
        Err(ContainmentError::NotAdmitted)
    ));
    let revoked = Card {
        revoked_at: Some(at(NOW - 1)),
        ..held.clone()
    };
    let expired = Card {
        bounds: vec![Bound::Time(at(NOW))],
        ..held.clone()
    };
    for ended in [revoked, expired] {
        assert!(matches!(
            ended.attach(&w.agent_pair(1), callee.clone(), id(10), at(NOW), &w),
            Err(ContainmentError::SourceEnded)
        ));
    }
}

#[test]
fn ancestry_is_complete_at_any_length() {
    let w = world();
    let grant = "filesystem(?agent) @ ?agent : read : /data/**";
    let first = w.card(0, &[grant], &[]);
    let mut card = first.clone();
    for n in 1..=1000 {
        card = card
            .derive(
                w.derivation(&[grant], &[]),
                CardId::Stored(Uuid::from_u128(n)),
                at(NOW),
                &w,
            )
            .unwrap();
    }
    let expected: Vec<CardId> = (0..1000)
        .map(|n| CardId::Stored(Uuid::from_u128(n)))
        .collect();
    assert_eq!(card.ancestors, expected);
    assert!(card.ancestors.contains(&first.id));

    let parent = Card {
        ancestors: expected[..999].to_vec(),
        ..w.card(999, &[grant], &[])
    };
    let truncated = Card {
        ancestors: expected[900..].to_vec(),
        ..card.clone()
    };
    assert!(parent.contains(&card, &w).is_ok());
    assert!(matches!(
        parent.contains(&truncated, &w),
        Err(ContainmentError::AncestorNotKept)
    ));
}

#[test]
fn secret_classes_stay_separate() {
    let w = world();
    let k = w.id(1);
    let s = w.id(0);
    for verb in ["hold", "reveal"] {
        for resource in ["tokens.*", "upstream.*"] {
            let principal = format!("principal-secret({k}) @ {s} : {verb} : {resource}");
            assert!(w.contains("principal-secret(?env) @ * : * : *", &principal));
            assert!(w.contains(
                "principal-secret(/acme/customer-1/-/shop/prod) @ * : * : *",
                &format!("principal-secret({k}) @ * : {verb} : {resource}")
            ));
            assert!(!w.contains("secret(?env) @ * : * : *", &principal));
            assert!(!w.contains(
                "principal-secret(?env) @ * : * : *",
                &format!("secret(?env) @ {s} : {verb} : stripe-key")
            ));
        }
    }
    assert!(!w.contains(
        "principal-secret(/acme/customer-1/-/shop/prod) @ * : * : *",
        &format!("principal-secret({}) @ * : hold : tokens.*", w.id(2))
    ));
    assert!(!w.contains(
        "principal-secret(?env) @ * : * : *",
        &format!("principal-secret({k}) @ {s} : update : tokens.*")
    ));
}

#[test]
fn entity_owners_follow_their_owner() {
    let w = world();
    let s = w.id(0);
    let shop = w.promise(0, 12);
    let billing = w.promise(3, 45);
    let unknown = w.promise(1, 78);
    let install =
        |owner: &str, recipient: &str| format!("card({owner}) @ {recipient} : install : *");
    assert!(w.contains(&install("?env", "*"), &install(&shop, &s)));
    assert!(!w.contains(&install("?env", "*"), &install(&billing, &s)));
    assert!(!w.contains(&install("?env", "*"), &install(&unknown, &s)));
    assert!(w.contains(
        &install("/acme/customer-1/-/shop/prod", "*"),
        &install(&shop, "*")
    ));
    assert!(w.contains(&install("/acme/**", "*"), &install(&billing, "*")));
    assert!(!w.contains(&install("/acme/ci", "*"), &install(&shop, "*")));
    assert!(w.contains(&install(&shop, "*"), &install(&shop, &s)));
    assert!(!w.contains(&install(&shop, "*"), &install(&billing, &s)));
    assert!(!w.contains(&install(&shop, "*"), &install("?env", &s)));
}

/// The generated cases use the filesystem class over five agents. The oracle below decides
/// each concrete operation from the grant text alone, without the code under test.
mod generated {
    use super::*;
    use test_r::test;

    const OWNERS: &[&str] = &[
        "?agent",
        "?env",
        "@0",
        "@1",
        "/acme/customer-1/-/shop/prod",
        "/acme/customer-1/-/shop/*",
        "/acme/customer-1/-/shop/prod/Worker(*)",
        "/acme/customer-1/**",
    ];
    const RECIPIENTS: &[&str] = &[
        "*",
        "@0",
        "@1",
        "@3",
        "/acme/customer-1/-/shop/prod",
        "/acme/customer-1/-/shop/*",
        "/acme/customer-1/-/shop/prod/Worker(*)",
        "/acme/**",
        "person",
        "golem",
        "[@0, person]",
        "@0~",
        "?agent",
        "?env",
    ];
    /// The recorded fingerprint of agent 0 in a grant whose recipient is `@0~`: an earlier
    /// lifetime of agent 0. Such a grant also reads its owner `@0` at that lifetime.
    const EARLIER: AgentFingerprint = AgentFingerprint(Uuid::from_u128(999));
    /// The oracle's index of agent 0 at the earlier lifetime.
    const AGENT_0_EARLIER: usize = 5;
    const VERBS: &[&str] = &["read", "write", "list", "stat", "delete", "mount", "*"];
    const STAR: usize = VERBS.len() - 1;
    const PATHS: &[&str] = &[
        "/**",
        "/data/**",
        "/data/a/**",
        "/data/a/b/**",
        "/data/b/**",
        "/data/a/x",
    ];
    const NETWORKS: &[&str] = &["10.0.0.0/8", "10.1.0.0/16", "192.168.0.0/16", "0.0.0.0/0"];

    #[derive(Debug, Clone, Copy, PartialEq)]
    struct GrantSpec {
        owner: usize,
        recipient: usize,
        verb: usize,
        path: usize,
    }

    #[derive(Debug, Clone, PartialEq)]
    struct CardSpec {
        grants: Vec<GrantSpec>,
        except: Vec<GrantSpec>,
        network: Option<usize>,
        end_days: Option<u64>,
        token: bool,
    }

    #[derive(Debug, Clone, Copy)]
    enum Who {
        Agent(usize),
        Person,
        Account,
    }

    const PRINCIPALS: &[Who] = &[
        Who::Agent(0),
        Who::Agent(1),
        Who::Agent(2),
        Who::Agent(3),
        Who::Agent(4),
        Who::Agent(AGENT_0_EARLIER),
        Who::Person,
        Who::Account,
    ];
    const OP_PATHS: &[&str] = &[
        "/data/a/b/c",
        "/data/a/x",
        "/data/a/y",
        "/data/a",
        "/data/b/z",
        "/data/c",
        "/etc/p",
    ];
    const OP_IPS: &[&str] = &["10.1.2.3", "10.2.0.1", "192.168.1.1"];
    const OP_DAYS: &[u64] = &[1, 20, 45, 100];

    fn expand(w: &World, text: &str) -> String {
        text.replace("@0~", &w.id(0))
            .replace("@0", &w.id(0))
            .replace("@1", &w.id(1))
            .replace("@3", &w.id(3))
            .replace("person", PERSON)
            .replace("golem", &format!("({GOLEM:?},*)"))
    }

    fn grant_text(w: &World, g: &GrantSpec) -> String {
        expand(
            w,
            &format!(
                "filesystem({}) @ {} : {} : {}",
                OWNERS[g.owner], RECIPIENTS[g.recipient], VERBS[g.verb], PATHS[g.path]
            ),
        )
    }

    fn grant(w: &World, g: &GrantSpec) -> Grant {
        let mut grant = w.grant(&grant_text(w, g));
        if earlier(g) {
            grant.agent_fingerprints.insert(w.agents[0].id, EARLIER);
        }
        grant
    }

    fn earlier(g: &GrantSpec) -> bool {
        RECIPIENTS[g.recipient] == "@0~"
    }

    fn card(w: &World, n: u128, spec: &CardSpec, ancestors: Vec<CardId>) -> Card {
        Card {
            id: CardId::Stored(Uuid::from_u128(n)),
            ancestors,
            grants: spec.grants.iter().map(|g| grant(w, g)).collect(),
            except: spec.except.iter().map(|g| grant(w, g)).collect(),
            conditions: spec
                .network
                .map(|n| Condition::SourceNetworks(vec![network(NETWORKS[n])]))
                .into_iter()
                .collect(),
            bounds: spec
                .end_days
                .map(|days| Bound::Time(at(NOW + days * DAY)))
                .into_iter()
                .collect(),
            token_permission: spec.token,
            confinement: None,
            revoked_at: None,
        }
    }

    /// (account path, application, environment, agent type) of each test agent.
    const AGENTS: &[(&str, &str, &str, &str)] = &[
        ("/acme/customer-1", "shop", "prod", "Support"),
        ("/acme/customer-1", "shop", "prod", "Worker"),
        ("/acme/customer-1", "shop", "staging", "Support"),
        ("/acme/customer-1", "billing", "prod", "Worker"),
        ("/acme/customer-1/team", "shop", "prod", "Support"),
        ("/acme/customer-1", "shop", "prod", "Support"),
    ];

    /// Whether `selector` selects `agent`, in a grant that records agent 0 at the earlier
    /// lifetime when `earlier` is true.
    fn selects(selector: &str, agent: usize, earlier: bool) -> bool {
        let (account, application, environment, agent_type) = AGENTS[agent];
        match selector {
            "@0" => agent == if earlier { AGENT_0_EARLIER } else { 0 },
            "@0~" => agent == AGENT_0_EARLIER,
            "@1" => agent == 1,
            "@3" => agent == 3,
            "/acme/customer-1/-/shop/prod" => {
                account == "/acme/customer-1" && application == "shop" && environment == "prod"
            }
            "/acme/customer-1/-/shop/*" => account == "/acme/customer-1" && application == "shop",
            "/acme/customer-1/-/shop/prod/Worker(*)" => {
                selects("/acme/customer-1/-/shop/prod", agent, earlier) && agent_type == "Worker"
            }
            _ => false,
        }
    }

    fn admits(recipient: &str, who: Who, earlier: bool) -> bool {
        match (recipient, who) {
            ("*", _) => true,
            ("person", Who::Person) => true,
            ("golem", Who::Agent(_) | Who::Account) => true,
            ("/acme/**", Who::Account) => true,
            ("[@0, person]", who) => admits("@0", who, earlier) || admits("person", who, earlier),
            // A recipient placeholder takes the value of the requesting principal, so it admits
            // every principal for which it has a value.
            ("?agent" | "?env", Who::Agent(_)) => true,
            ("?agent" | "?env", _) => false,
            (selector, Who::Agent(agent)) => selects(selector, agent, earlier),
            _ => false,
        }
    }

    fn owns(owner: &str, who: Who, agent: usize, earlier: bool) -> bool {
        let place = |n: usize| (AGENTS[n].0, AGENTS[n].1, AGENTS[n].2);
        match (owner, who) {
            ("?agent", Who::Agent(holder)) => holder == agent,
            ("?env", Who::Agent(holder)) => place(holder) == place(agent),
            ("?agent" | "?env", _) => false,
            ("/acme/customer-1/**", _) => {
                AGENTS[agent].0 == "/acme/customer-1"
                    || AGENTS[agent].0.starts_with("/acme/customer-1/")
            }
            (selector, _) => selects(selector, agent, earlier),
        }
    }

    fn path_matches(pattern: &str, path: &str) -> bool {
        fn go(pattern: &[&str], path: &[&str]) -> bool {
            match (pattern.first(), path.first()) {
                (None, None) => true,
                (Some(&"**"), _) => {
                    go(&pattern[1..], path) || (!path.is_empty() && go(pattern, &path[1..]))
                }
                (Some(p), Some(s)) => p == s && go(&pattern[1..], &path[1..]),
                _ => false,
            }
        }
        let pattern: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
        let path: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        go(&pattern, &path)
    }

    fn grant_allows(g: &GrantSpec, op: &Op) -> bool {
        (VERBS[g.verb] == "*" || VERBS[g.verb] == op.verb)
            && path_matches(PATHS[g.path], op.path)
            && admits(RECIPIENTS[g.recipient], op.who, earlier(g))
            && owns(OWNERS[g.owner], op.who, op.agent, earlier(g))
    }

    struct Op {
        who: Who,
        agent: usize,
        verb: &'static str,
        path: &'static str,
        ip: &'static str,
        day: u64,
    }

    fn allows(spec: &CardSpec, op: &Op) -> bool {
        let ip: std::net::IpAddr = op.ip.parse().unwrap();
        spec.grants.iter().any(|g| grant_allows(g, op))
            && !spec.except.iter().any(|g| grant_allows(g, op))
            && spec
                .network
                .is_none_or(|n| NETWORKS[n].parse::<ipnet::IpNet>().unwrap().contains(&ip))
            && spec.end_days.is_none_or(|end| op.day < end)
    }

    fn ops() -> impl Iterator<Item = Op> {
        PRINCIPALS.iter().flat_map(|who| {
            (0..AGENTS.len()).flat_map(move |agent| {
                VERBS[..STAR].iter().flat_map(move |verb| {
                    OP_PATHS.iter().flat_map(move |path| {
                        OP_IPS.iter().flat_map(move |ip| {
                            OP_DAYS.iter().map(move |day| Op {
                                who: *who,
                                agent,
                                verb,
                                path,
                                ip,
                                day: *day,
                            })
                        })
                    })
                })
            })
        })
    }

    fn grant_spec() -> impl Strategy<Value = GrantSpec> {
        (
            0..OWNERS.len(),
            0..RECIPIENTS.len(),
            0..VERBS.len(),
            0..PATHS.len(),
        )
            .prop_map(|(owner, recipient, verb, path)| GrantSpec {
                owner,
                recipient,
                verb,
                path,
            })
    }

    fn card_spec() -> impl Strategy<Value = CardSpec> {
        (
            prop::collection::vec(grant_spec(), 1..3),
            prop::collection::vec(grant_spec(), 0..2),
            prop::option::of(0..NETWORKS.len()),
            prop::option::of(prop::sample::select(vec![30u64, 60])),
            any::<bool>(),
        )
            .prop_map(|(grants, except, network, end_days, token)| CardSpec {
                grants,
                except,
                network,
                end_days,
                token,
            })
    }

    fn keep_or<T: Clone + std::fmt::Debug + 'static>(
        value: T,
        other: BoxedStrategy<T>,
    ) -> BoxedStrategy<T> {
        prop_oneof![3 => Just(value), 1 => other].boxed()
    }

    /// Each field keeps its source value or takes any value, so the derived cards include
    /// copies, narrowings and widenings.
    fn mutate(source: CardSpec) -> BoxedStrategy<CardSpec> {
        let grants: Vec<BoxedStrategy<GrantSpec>> = source
            .grants
            .iter()
            .map(|g| {
                (
                    keep_or(g.owner, (0..OWNERS.len()).boxed()),
                    keep_or(g.recipient, (0..RECIPIENTS.len()).boxed()),
                    keep_or(g.verb, (0..VERBS.len()).boxed()),
                    keep_or(g.path, (0..PATHS.len()).boxed()),
                )
                    .prop_map(|(owner, recipient, verb, path)| GrantSpec {
                        owner,
                        recipient,
                        verb,
                        path,
                    })
                    .boxed()
            })
            .collect();
        (
            grants,
            keep_or(
                source.except.clone(),
                prop::collection::vec(grant_spec(), 0..2).boxed(),
            ),
            keep_or(source.network, prop::option::of(0..NETWORKS.len()).boxed()),
            keep_or(
                source.end_days,
                prop::option::of(prop::sample::select(vec![30u64, 60, 90])).boxed(),
            ),
            keep_or(source.token, any::<bool>().boxed()),
        )
            .prop_map(|(grants, except, network, end_days, token)| CardSpec {
                grants,
                except,
                network,
                end_days,
                token,
            })
            .boxed()
    }

    /// The path patterns inside `path`, by the oracle's meaning of the text.
    fn narrower_paths(path: usize) -> Vec<usize> {
        (0..PATHS.len())
            .filter(|&p| {
                OP_PATHS
                    .iter()
                    .all(|op| !path_matches(PATHS[p], op) || path_matches(PATHS[path], op))
            })
            .collect()
    }

    fn narrowing(source: CardSpec) -> BoxedStrategy<CardSpec> {
        let grants: Vec<BoxedStrategy<(GrantSpec, Vec<GrantSpec>)>> = source
            .grants
            .iter()
            .map(|g| {
                let verbs = if VERBS[g.verb] == "*" {
                    (0..VERBS.len()).collect()
                } else {
                    vec![g.verb]
                };
                let recipients = if RECIPIENTS[g.recipient] == "*" {
                    // `@0~` would move the owner `@0` to another lifetime.
                    (0..RECIPIENTS.len())
                        .filter(|&r| OWNERS[g.owner] != "@0" || RECIPIENTS[r] != "@0~")
                        .collect()
                } else {
                    vec![g.recipient]
                };
                (
                    Just(g.owner),
                    prop::sample::select(recipients),
                    prop::sample::select(verbs),
                    prop::sample::select(narrower_paths(g.path)),
                    any::<bool>(),
                )
                    .prop_map(|(owner, recipient, verb, path, split)| {
                        let grant = GrantSpec {
                            owner,
                            recipient,
                            verb,
                            path,
                        };
                        if split && verb != STAR {
                            // `*` with an exception for every other verb allows only `verb`.
                            let except = (0..STAR)
                                .filter(|&other| other != verb)
                                .map(|verb| GrantSpec { verb, ..grant })
                                .collect();
                            (
                                GrantSpec {
                                    verb: STAR,
                                    ..grant
                                },
                                except,
                            )
                        } else {
                            (grant, Vec::new())
                        }
                    })
                    .boxed()
            })
            .collect();
        let ends = match source.end_days {
            Some(60) => vec![Some(30), Some(60)],
            other => vec![other],
        };
        let tokens = if source.token {
            vec![false, true]
        } else {
            vec![false]
        };
        (
            grants,
            Just(source.except.clone()),
            Just(source.network),
            prop::sample::select(ends),
            prop::sample::select(tokens),
        )
            .prop_map(|(pieces, mut except, network, end_days, token)| {
                let mut grants = Vec::new();
                for (grant, verb_except) in pieces {
                    grants.push(grant);
                    except.extend(verb_except);
                }
                CardSpec {
                    grants,
                    except,
                    network,
                    end_days,
                    token,
                }
            })
            .boxed()
    }

    /// A source that excepts something of agent 0 at its current lifetime, and a child that
    /// gives each source grant and exception to one principal, the shape that `narrow_for`
    /// gives a held card. For agent 0 at the earlier lifetime, the child's copy of the
    /// exception names the earlier lifetime and does not keep the source exception. For
    /// agent 0 or 1, the child can instead keep each exception's recipient and resolve the
    /// placeholders of its owner and recipient for the agent.
    fn for_one_principal() -> BoxedStrategy<(CardSpec, CardSpec)> {
        let position = |list: &[&str], text: &str| list.iter().position(|x| *x == text).unwrap();
        (
            card_spec(),
            grant_spec(),
            prop_oneof![2 => Just("@0~"), 1 => Just("@0"), 1 => Just("@1")],
            any::<bool>(),
            prop_oneof![3 => Just(0_u8), 1 => any::<u8>()],
        )
            .prop_map(move |(mut source, except, holder, resolve, dropped)| {
                source.except.push(GrantSpec {
                    owner: position(OWNERS, "@0"),
                    ..except
                });
                let recipient = position(RECIPIENTS, holder);
                let only = |g: &GrantSpec| GrantSpec { recipient, ..*g };
                let resolved = |g: &GrantSpec| GrantSpec {
                    owner: match OWNERS[g.owner] {
                        "?agent" => position(OWNERS, holder),
                        "?env" => position(OWNERS, "/acme/customer-1/-/shop/prod"),
                        _ => g.owner,
                    },
                    recipient: match RECIPIENTS[g.recipient] {
                        "?agent" => position(RECIPIENTS, holder),
                        "?env" => position(RECIPIENTS, "/acme/customer-1/-/shop/prod"),
                        _ => g.recipient,
                    },
                    ..*g
                };
                // Bit i of `dropped` leaves the child without a copy of exception i, as for an
                // exception that never applies to the holder.
                let kept = source
                    .except
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| dropped & (1 << (i % 8)) == 0)
                    .map(|(_, g)| g);
                let child = CardSpec {
                    grants: source.grants.iter().map(only).collect(),
                    except: if resolve && holder != "@0~" {
                        kept.map(resolved).collect()
                    } else {
                        kept.map(only).collect()
                    },
                    ..source.clone()
                };
                (source, child)
            })
            .boxed()
    }

    fn denied_by_source(source: &CardSpec, child: &CardSpec) -> Option<Op> {
        ops().find(|op| allows(child, op) && !allows(source, op))
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(400))]

        #[test]
        fn accepted_derivations_never_allow_what_the_source_denies(
            (source, child) in prop_oneof![
                card_spec().prop_flat_map(|s| (Just(s.clone()), mutate(s))),
                for_one_principal(),
            ]
        ) {
            let w = world();
            let parent = card(&w, 1, &source, vec![]);
            let derived = card(&w, 2, &child, vec![parent.id.clone()]);
            if parent.contains(&derived, &w).is_ok() {
                let widened = denied_by_source(&source, &child);
                prop_assert!(
                    widened.is_none(),
                    "accepted {:?} from {:?}",
                    derived.grants.iter().map(ToString::to_string).collect::<Vec<_>>(),
                    parent.grants.iter().map(ToString::to_string).collect::<Vec<_>>()
                );
            }
        }

        #[test]
        fn narrowings_are_accepted(
            (source, child) in card_spec().prop_flat_map(|s| (Just(s.clone()), narrowing(s)))
        ) {
            let w = world();
            let parent = card(&w, 1, &source, vec![]);
            let derived = card(&w, 2, &child, vec![parent.id.clone()]);
            prop_assert!(denied_by_source(&source, &child).is_none());
            let result = parent.contains(&derived, &w);
            prop_assert!(
                result.is_ok(),
                "{:?}: rejected {:?} - {:?} from {:?} - {:?}",
                result,
                derived.grants.iter().map(ToString::to_string).collect::<Vec<_>>(),
                derived.except.iter().map(ToString::to_string).collect::<Vec<_>>(),
                parent.grants.iter().map(ToString::to_string).collect::<Vec<_>>(),
                parent.except.iter().map(ToString::to_string).collect::<Vec<_>>()
            );
        }
    }
}

/// Exceptions against the evaluator. A child exception that keeps a source exception removes
/// every operation that the source exception removes, and a child exception that skips a piece
/// removes every operation that the piece allows. The oracle is the evaluator's own matching:
/// [`Grant::may_remove`] with `resource_may_match` for an exception, [`Grant::reaches`] with
/// `resource_allows` for a grant.
mod exceptions_against_the_evaluator {
    use super::super::containment::{removes_all, removes_piece};
    use super::super::evaluation::{
        in_checked_form, request_grant, resource_allows, resource_may_match,
    };
    use super::*;
    use crate::base_model::authority::{SessionRef, Verb};
    use crate::base_model::card::{
        CanonicalToolFlag, NetworkResourcePattern, ToolInvocation, ToolInvocationValue,
        ToolResourcePattern, ToolValuePattern,
    };
    use prop::sample::Index;
    use test_r::test;

    /// The fewest generated cases that each property test must compare: two different
    /// exceptions, or a piece and another exception, with a request that the source side matches.
    const COMPARED: usize = 200;

    /// Another lifetime of agent 0: a caller, a target, and a lifetime that a grant records.
    const OTHER: AgentFingerprint = AgentFingerprint(Uuid::from_u128(998));

    /// No matching here reads an observation.
    struct Unobserved;

    fn unobserved<T>() -> Result<T, ObservationError> {
        Err(ObservationError("not observed".into()))
    }

    impl Observations for Unobserved {
        fn revoked(&self, _: &CardId) -> Result<bool, ObservationError> {
            unobserved()
        }
        fn agent_fingerprint(
            &self,
            _: &AgentId,
        ) -> Result<Option<AgentFingerprint>, ObservationError> {
            unobserved()
        }
        fn invocation_ended(&self, _: &InvocationRef) -> Result<bool, ObservationError> {
            unobserved()
        }
        fn session_valid(&self, _: &SessionRef) -> Result<bool, ObservationError> {
            unobserved()
        }
        fn ancestors(&self, _: &CardId) -> Result<Vec<CardId>, ObservationError> {
            unobserved()
        }
    }

    fn invocation_of_agent_0() -> String {
        Uuid::from_u128(0x1_0000_0000_0000_4000_8000_0000_0001).to_string()
    }

    /// The test world, with an invocation of agent 0.
    fn world_with_invocation() -> World {
        let mut w = world();
        w.entities.push((
            Class::Invocation,
            invocation_of_agent_0(),
            EntityOwner::Agent {
                agent_id: w.agents[0].id,
                fingerprint: w.agents[0].fingerprint,
            },
        ));
        w
    }

    fn agent_at(w: &World, n: usize, fingerprint: AgentFingerprint) -> Pair {
        Pair::new(
            GOLEM,
            GolemSubject::Agent {
                agent_id: w.agents[n].id.as_uuid(),
                fingerprint,
            }
            .to_string(),
        )
    }

    /// Agents, agent 0 at another lifetime, tools, an account, a person, and an anonymous
    /// caller.
    fn callers(w: &World) -> Vec<Option<Pair>> {
        vec![
            Some(w.agent_pair(0)),
            Some(agent_at(w, 0, OTHER)),
            Some(w.agent_pair(1)),
            Some(w.agent_pair(2)),
            Some(w.agent_pair(4)),
            Some(w.tool_pair(SHOP_PROD, "git")),
            Some(w.tool_pair(SHOP_STAGING, "pdf")),
            Some(w.account_pair(0)),
            Some(PERSON.parse().unwrap()),
            None,
        ]
    }

    /// The recipient of the evaluator's request for `caller`.
    fn recipient_of(caller: Option<&Pair>) -> Recipient {
        match caller {
            Some(pair) => Recipient::Set(vec![PrincipalPattern::Pair(PairPattern {
                issuer: PairPart::Text(pair.issuer.clone()),
                subject: PairPart::Text(pair.subject.clone()),
            })]),
            None => Recipient::Any,
        }
    }

    fn place(w: &World, environment: usize) -> EnvironmentPlace {
        w.environment(&w.environments[environment].0).unwrap()
    }

    fn agent_target(w: &World, n: usize, fingerprint: AgentFingerprint) -> PartTarget {
        PartTarget::Agent {
            agent_id: w.agents[n].id,
            fingerprint: Some(fingerprint),
            place: w.agent(&w.agents[n].id).unwrap(),
        }
    }

    fn tool_target(w: &World, environment: usize, tool_name: &str) -> PartTarget {
        PartTarget::Tool {
            environment: place(w, environment),
            tool_name: ToolName::try_from(tool_name).unwrap(),
        }
    }

    fn socket(ip: &str, port: u16, this_host: bool, hostnames: &[&str]) -> ResourcePattern {
        ResourcePattern::Network(NetworkResourcePattern::socket_address(
            ip.parse().unwrap(),
            port,
            this_host,
            hostnames.iter().map(|name| name.to_string()).collect(),
        ))
    }

    /// Public, private, this host, an IPv6 address that embeds an IPv4 address, linked host
    /// names, port 0, and lookups. The evaluator refuses a lookup part, so `checked` leaves the
    /// lookups out until the evaluator accepts them.
    fn network_requests() -> Vec<ResourcePattern> {
        let lookup = |host: &str| ResourcePattern::Network(NetworkResourcePattern::lookup(host));
        vec![
            socket("8.8.8.8", 443, false, &[]),
            socket("8.8.8.8", 443, true, &[]),
            socket("10.0.0.1", 443, false, &[]),
            socket("10.0.0.1", 80, false, &[]),
            socket("10.0.0.1", 0, false, &[]),
            socket("64:ff9b::a00:1", 443, false, &[]),
            socket("192.168.1.1", 443, false, &["db.example.com"]),
            socket("1.1.1.1", 8443, false, &["db.example.com"]),
            lookup("db.example.com"),
            lookup("api.example.com"),
            lookup("example.com"),
        ]
    }

    const NETWORK_PATTERNS: &[&str] = &[
        "*",
        "*:443",
        "*:1-65535",
        "*:0-65535",
        "10.0.0.1",
        "10.0.0.1:443",
        "10.0.0.1:80-443",
        "10.0.0.1:1-65535",
        "*.0.0.1",
        "10.*.*.*",
        "*.*.*.*",
        "8.8.8.8",
        "[64:ff9b::a00:1]",
        "db.example.com",
        "db.example.com:443",
        "db.example.com:443-443",
        "db.example.com:0-65535",
        "*.example.com",
        "*.example.com:443",
        "192.168.1.1",
    ];

    /// The classes of the generated grants, with owners of every placeholder kind, names, IDs
    /// and an invocation of an agent, and with verbs that the wildcard of a grant leaves out.
    struct Kind {
        class: Class,
        owners: &'static [&'static str],
        verbs: &'static [&'static str],
        resources: &'static [&'static str],
    }

    const KINDS: &[Kind] = &[
        Kind {
            class: Class::Agent,
            owners: &[
                "?agent",
                "?env",
                "?app/*",
                "?account/-/*/*",
                "@0",
                "@1",
                "/acme/customer-1/-/shop/prod",
                "/acme/customer-1/**",
                "?env/Support(*)",
                "/acme/customer-1/-/shop/prod/Worker(*)",
            ],
            verbs: &["invoke", "limit", "view"],
            resources: &["*"],
        },
        Kind {
            class: Class::Invocation,
            owners: &[
                "?agent",
                "?env",
                "?account/-/*/*",
                "@0",
                "<invocation>",
                "/acme/customer-1/**",
                "/acme/customer-1/-/shop/prod",
                "?env/pdf",
            ],
            verbs: &["read", "cancel", "send"],
            resources: &["*"],
        },
        Kind {
            class: Class::PrincipalSecret,
            owners: &[
                "?agent",
                "?env",
                "?app/*",
                "?account/-/*/*",
                "{ self }",
                "@0",
                "/acme/customer-1/-/shop/prod",
                "/acme/customer-1/**",
                "?env/pdf",
                "?env/Support(*)",
            ],
            verbs: &["hold", "reveal", "update"],
            resources: &["*", "tokens.*", "tokens.**", "tokens.a", "other.a"],
        },
        Kind {
            class: Class::Network,
            owners: &["/acme/customer-1", "/acme/ci", "/acme/**", "?account"],
            verbs: &["connect", "prove-identity"],
            resources: NETWORK_PATTERNS,
        },
    ];

    const RECIPIENTS: &[&str] = &[
        "*",
        "@0",
        "@1",
        "[@0, @1]",
        "?agent",
        "?env",
        "/acme/customer-1/-/shop/prod",
        "person",
        "golem",
        "[@0, person]",
        "?env/pdf",
    ];

    /// The targets and resources of the requests of a class.
    fn requests(w: &World, class: Class) -> Vec<(PartTarget, ResourcePattern)> {
        let agents = || {
            vec![
                agent_target(w, 0, w.agents[0].fingerprint),
                agent_target(w, 0, OTHER),
                agent_target(w, 1, w.agents[1].fingerprint),
                agent_target(w, 2, w.agents[2].fingerprint),
                agent_target(w, 4, w.agents[4].fingerprint),
            ]
        };
        let with = |targets: Vec<PartTarget>,
                    resources: Vec<ResourcePattern>|
         -> Vec<(PartTarget, ResourcePattern)> {
            targets
                .into_iter()
                .flat_map(|target| {
                    resources
                        .iter()
                        .map(move |resource| (target.clone(), resource.clone()))
                })
                .collect()
        };
        match class {
            Class::Agent => with(agents(), vec![ResourcePattern::Text("answer".into())]),
            Class::Invocation => {
                let mut targets = agents();
                targets.push(PartTarget::Entity(EntityIdText(invocation_of_agent_0())));
                targets.push(tool_target(w, SHOP_PROD, "git"));
                with(targets, vec![ResourcePattern::Empty])
            }
            Class::PrincipalSecret => {
                let mut targets = agents();
                targets.push(tool_target(w, SHOP_PROD, "pdf"));
                targets.push(tool_target(w, SHOP_STAGING, "pdf"));
                targets.push(PartTarget::Environment(place(w, SHOP_PROD)));
                let secret = |key: &str| ResourcePattern::parse(class, key).unwrap();
                with(
                    targets,
                    vec![secret("tokens.a"), secret("tokens.a.b"), secret("other.a")],
                )
            }
            Class::Network => with(
                vec![
                    PartTarget::Account("/acme/customer-1".parse().unwrap()),
                    PartTarget::Account("/acme/ci".parse().unwrap()),
                ],
                network_requests(),
            ),
            _ => unreachable!(),
        }
    }

    fn verb_named(class: Class, name: &str) -> Verb {
        class
            .verbs()
            .into_iter()
            .find(|verb| verb.name() == name)
            .unwrap()
    }

    #[derive(Debug, Clone, Copy)]
    struct Spec {
        owner: Index,
        recipient: Index,
        verb: Index,
        resource: Index,
        /// 0: the current lifetime of each named agent, 1: no lifetime, 2: agent 0 at `OTHER`.
        lifetime: Index,
    }

    fn spec() -> impl Strategy<Value = Spec> {
        any::<[Index; 5]>().prop_map(|[owner, recipient, verb, resource, lifetime]| Spec {
            owner,
            recipient,
            verb,
            resource,
            lifetime,
        })
    }

    /// `spec` with each part kept or replaced, so that one exception is often near the other.
    fn near(base: Spec) -> impl Strategy<Value = Spec> {
        ([(); 5].map(|()| prop::bool::weighted(0.75)), spec()).prop_map(move |(keep, other)| Spec {
            owner: if keep[0] { base.owner } else { other.owner },
            recipient: if keep[1] {
                base.recipient
            } else {
                other.recipient
            },
            verb: if keep[2] { base.verb } else { other.verb },
            resource: if keep[3] {
                base.resource
            } else {
                other.resource
            },
            lifetime: if keep[4] {
                base.lifetime
            } else {
                other.lifetime
            },
        })
    }

    /// The grant of `spec`, with a named verb only when `named` is true.
    fn grant(w: &World, kind: &Kind, spec: &Spec, named: bool) -> Grant {
        let verbs: Vec<&str> = kind
            .verbs
            .iter()
            .copied()
            .chain((!named).then_some("*"))
            .collect();
        let verb = *spec.verb.get(&verbs);
        let resource = if verb == "*" && kind.class == Class::Agent {
            "*"
        } else {
            *spec.resource.get(kind.resources)
        };
        let text = format!(
            "{}({}) @ {} : {} : {}",
            kind.class.name(),
            spec.owner.get(kind.owners),
            spec.recipient.get(RECIPIENTS),
            verb,
            resource
        )
        .replace("<invocation>", &invocation_of_agent_0())
        .replace("@0", &w.id(0))
        .replace("@1", &w.id(1))
        .replace("person", PERSON)
        .replace("golem", &format!("({GOLEM:?},*)"));
        match spec.lifetime.index(3) {
            0 => w.grant(&text),
            1 => text.parse().unwrap_or_else(|e| panic!("{text}: {e}")),
            _ => {
                let mut grant = w.grant(&text);
                if let Some(fingerprint) = grant.agent_fingerprints.get_mut(&w.agents[0].id) {
                    *fingerprint = OTHER;
                }
                grant
            }
        }
    }

    /// Whether the evaluator lets `except` remove the request.
    fn removes(except: &Grant, request: &Grant, part: &Part, w: &World) -> bool {
        except.may_remove(request, w)
            && resource_may_match(except.resource(), part, &Unobserved).unwrap()
    }

    /// Whether the evaluator lets `grant` allow the request.
    fn allows(grant: &Grant, request: &Grant, part: &Part, w: &World) -> bool {
        grant.reaches(request, w) && resource_allows(grant.resource(), part, &Unobserved).unwrap()
    }

    /// Whether the evaluator checks `part`. It refuses every other part before it matches any
    /// grant. Of the requests here, it refuses only the address lookups.
    fn checked(part: &Part) -> bool {
        let checked = in_checked_form(part);
        assert!(
            checked
                || matches!(
                    part.resource,
                    ResourcePattern::Network(NetworkResourcePattern::Lookup { .. })
                ),
            "the evaluator refuses {part:?}"
        );
        checked
    }

    /// Each request of the class with `verb` that the evaluator checks, from each caller.
    fn each_request(w: &World, class: Class, verb: Verb) -> Vec<(Option<Pair>, Part, Grant)> {
        let mut all = Vec::new();
        for caller in callers(w) {
            for (target, resource) in requests(w, class) {
                let part = Part {
                    verb,
                    target,
                    resource,
                };
                if !checked(&part) {
                    continue;
                }
                let request = request_grant(&part, recipient_of(caller.as_ref())).unwrap();
                all.push((caller.clone(), part, request));
            }
        }
        all
    }

    /// Runs `check` on `cases` generated values, and returns how many of them compared two
    /// different exceptions or a piece and another exception, with a request to compare on.
    fn run<T: std::fmt::Debug>(
        strategy: impl Strategy<Value = T>,
        check: impl Fn(T) -> Result<bool, TestCaseError>,
    ) -> usize {
        let compared = std::cell::Cell::new(0);
        let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig {
            cases: 10_000,
            failure_persistence: None,
            ..ProptestConfig::default()
        });
        runner
            .run(&strategy, |value| {
                if check(value)? {
                    compared.set(compared.get() + 1);
                }
                Ok(())
            })
            .unwrap();
        compared.get()
    }

    #[test]
    fn a_kept_exception_removes_all_that_the_source_exception_removes() {
        let w = world_with_invocation();
        let pairs =
            (0..KINDS.len(), spec(), any::<Index>()).prop_flat_map(|(kind, except, verb)| {
                (Just(kind), Just(except), near(except), Just(verb))
            });
        let compared = run(pairs, |(kind, except, kept, verb)| {
            let kind = &KINDS[kind];
            let (except, kept) = (
                grant(&w, kind, &except, false),
                grant(&w, kind, &kept, false),
            );
            let verb = verb_named(kind.class, verb.get(kind.verbs));
            if !removes_all(&kept, &except, verb, &w) {
                return Ok(false);
            }
            let mut removed = false;
            for (caller, part, request) in each_request(&w, kind.class, verb) {
                if removes(&except, &request, &part, &w) {
                    removed = true;
                    prop_assert!(
                        removes(&kept, &request, &part, &w),
                        "{kept} keeps {except}, but only {except} removes {part:?} for {caller:?}"
                    );
                }
            }
            Ok(removed && kept != except)
        });
        assert!(compared > COMPARED, "{compared}");
    }

    #[test]
    fn a_skipped_piece_allows_nothing_that_the_child_exception_keeps() {
        let w = world_with_invocation();
        let pairs = (0..KINDS.len(), spec())
            .prop_flat_map(|(kind, piece)| (Just(kind), Just(piece), near(piece)));
        let compared = run(pairs, |(kind, piece, except)| {
            let kind = &KINDS[kind];
            let (piece, except) = (
                grant(&w, kind, &piece, true),
                grant(&w, kind, &except, false),
            );
            if !removes_piece(&except, &piece, &w) {
                return Ok(false);
            }
            let mut allowed = false;
            for (caller, part, request) in each_request(&w, kind.class, piece.verb().unwrap()) {
                if allows(&piece, &request, &part, &w) {
                    allowed = true;
                    prop_assert!(
                        removes(&except, &request, &part, &w),
                        "{except} skips {piece}, but does not remove {part:?} for {caller:?}"
                    );
                }
            }
            Ok(allowed && except != piece)
        });
        assert!(compared > COMPARED, "{compared}");
    }

    /// A tool request with the parsed form of `text`: a literal value stays, and a wildcard
    /// becomes a value that admission cannot read.
    fn tool_request(text: &str) -> ResourcePattern {
        let ToolResourcePattern::Invocation(pattern) =
            ToolResourcePattern::parse_with_definition(text, None).unwrap()
        else {
            panic!("{text}");
        };
        let value = |value: &ToolValuePattern| match value {
            ToolValuePattern::Literal(literal) => ToolInvocationValue::Literal(literal.0.clone()),
            _ => ToolInvocationValue::Opaque,
        };
        ResourcePattern::Tool(ToolResourcePattern::Request(ToolInvocation {
            command_path: pattern.command_path.clone(),
            flags: pattern
                .flags
                .iter()
                .map(|flag| CanonicalToolFlag {
                    name: flag.name.clone(),
                    value: flag.value.as_ref().map(value),
                })
                .collect(),
            positionals: pattern.positionals.iter().map(value).collect(),
        }))
    }

    /// A class, the owner and the verb of its exceptions, the resource patterns to compare,
    /// and the requested resources to compare them on.
    type ResourceCase = (
        Class,
        &'static str,
        &'static str,
        &'static [&'static str],
        Vec<ResourcePattern>,
    );

    /// Every pair of resource patterns of each class with resources, against requests for
    /// each: the resource rule of a kept or a skipping exception agrees with the evaluator.
    #[test]
    fn exception_resources_agree_with_the_evaluator_in_each_class() {
        let w = world();
        let parsed = |class: Class, texts: &[&str]| -> Vec<ResourcePattern> {
            texts
                .iter()
                .map(|text| ResourcePattern::parse(class, text).unwrap())
                .collect()
        };
        let cases: Vec<ResourceCase> = vec![
            (
                Class::Filesystem,
                "?env",
                "read",
                &[
                    "*",
                    "/**",
                    "/data/**",
                    "/data/*",
                    "/data/a",
                    "/data/*/b",
                    "/data/a/**",
                    "/data/**/b",
                    "/x",
                ][..],
                parsed(
                    Class::Filesystem,
                    &["/data/a", "/data/a/b", "/data/c/b", "/x", "/data"],
                ),
            ),
            (
                Class::Secret,
                "?env",
                "reveal",
                &["*", "tokens.*", "tokens.**", "tokens.a", "other.a", "*.a"][..],
                parsed(Class::Secret, &["tokens.a", "tokens.a.b", "other.a"]),
            ),
            (
                Class::Kv,
                "?env",
                "read",
                &["*", "s.*", "s.a*", "s.ab", "*.ab", "t.ab", "*.*"][..],
                parsed(Class::Kv, &["s.ab", "s.ac", "t.ab"]),
            ),
            (
                Class::Blob,
                "?env",
                "read",
                &["*", "s.*", "s.a*", "s.ab", "*.ab", "t.ab", "*.*"][..],
                parsed(Class::Blob, &["s.ab", "s.ac", "t.ab"]),
            ),
            (
                Class::Rdbms,
                "?env",
                "query",
                &[
                    "*",
                    "db.public.users",
                    "db.*.users",
                    "db.public.*",
                    "*.*.*",
                    "other.public.users",
                ][..],
                parsed(
                    Class::Rdbms,
                    &["db.public.users", "db.public.orders", "other.public.users"],
                ),
            ),
            (
                Class::Oplog,
                "?env",
                "read",
                &["*", "start=1", "end=10", "start=1:end=10", "start=5:end=6"][..],
                parsed(
                    Class::Oplog,
                    &["start=2:end=3", "start=20:end=30", "start=5:end=5"],
                ),
            ),
            (
                Class::Tool,
                "/acme/customer-1/-/shop/prod/git",
                "invoke",
                &[
                    "*",
                    "push",
                    "push --force",
                    "push origin",
                    "push *",
                    "status --cwd *",
                    "status",
                ][..],
                [
                    "push --force",
                    "push origin",
                    "push --force origin",
                    "push *",
                    "status --cwd *",
                    "status",
                    "push other",
                ]
                .into_iter()
                .map(tool_request)
                .collect(),
            ),
            (
                Class::Network,
                "/acme",
                "connect",
                NETWORK_PATTERNS,
                network_requests(),
            ),
        ];
        for (class, owner, verb_name, patterns, resources) in cases {
            let verb = verb_named(class, verb_name);
            let part = |resource: &ResourcePattern| Part {
                verb,
                target: PartTarget::Account("/acme".parse().unwrap()),
                resource: resource.clone(),
            };
            let resources: Vec<ResourcePattern> = resources
                .into_iter()
                .filter(|resource| checked(&part(resource)))
                .collect();
            let grant = |resource: &str| {
                w.grant(&format!(
                    "{}({owner}) @ * : {verb_name} : {resource}",
                    class.name()
                ))
            };
            let mut kept_pairs = 0;
            for kept_text in patterns {
                for except_text in patterns {
                    let (kept, except) = (grant(kept_text), grant(except_text));
                    let matches = |grant: &Grant, resource: &ResourcePattern| {
                        let part = part(resource);
                        (
                            resource_may_match(grant.resource(), &part, &Unobserved).unwrap(),
                            resource_allows(grant.resource(), &part, &Unobserved).unwrap(),
                        )
                    };
                    if removes_all(&kept, &except, verb, &w) {
                        kept_pairs += 1;
                        for resource in &resources {
                            assert!(
                                !matches(&except, resource).0 || matches(&kept, resource).0,
                                "{kept} keeps {except}, but only {except} removes {resource:?}"
                            );
                        }
                    }
                    if removes_piece(&kept, &except, &w) {
                        for resource in &resources {
                            assert!(
                                !matches(&except, resource).1 || matches(&kept, resource).0,
                                "{kept} skips {except}, but does not remove {resource:?}"
                            );
                        }
                    }
                }
            }
            assert!(kept_pairs > patterns.len(), "{class:?}: {kept_pairs}");
        }
    }
}

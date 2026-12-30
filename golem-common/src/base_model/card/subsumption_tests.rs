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
use crate::model::auth::TokenId;
use crate::model::card::owner::{
    AccountOwnerPattern, AgentOwnerLeafPattern, AgentOwnerPattern, ApplicationOwnerPattern,
    ComponentOwnerPattern, EmptyOwnerPattern, EnvironmentOwnerPattern, FilesystemOwnerPattern,
    OwnerPattern, ToolOwnerPattern,
};
use crate::model::card::recipient::RecipientPattern;
use RecipientPattern as AccountRecipientPattern;
use RecipientPattern as AgentRecipientPattern;
use RecipientPattern as EnvironmentRecipientPattern;
use jiff::Timestamp as JiffTimestamp;
use pretty_assertions::assert_matches;
use std::collections::HashSet;
use test_r::core::{DynamicTestRegistration, TestProperties};
use test_r::{add_test, test, test_gen};
use uuid::Uuid;

pub(super) fn fs(
    owner: &str,
    recipient: &str,
    resource: FilesystemResourcePattern,
) -> PermissionPattern {
    PermissionPattern::Filesystem(ClassPermissionPattern::<FilesystemClass> {
        verb: Some(FilesystemVerb::Read),
        owner: FilesystemOwnerPattern::parse(owner).unwrap(),
        recipient: AgentRecipientPattern::parse(recipient).unwrap(),
        resource,
    })
}

pub(super) fn fs_target(owner: &str, resource: FilesystemResourcePattern) -> PermissionTarget {
    PermissionTarget::Filesystem(ClassPermissionTarget::<FilesystemClass> {
        verb: Some(FilesystemVerb::Read),
        owner: FilesystemOwnerPattern::parse(owner).unwrap(),
        resource,
    })
}

fn fs_path(segments: Vec<FilesystemPathSegmentPattern>) -> FilesystemResourcePattern {
    FilesystemResourcePattern::Path(FilesystemPathPattern { segments })
}

fn fs_lit(value: &str) -> FilesystemPathSegmentPattern {
    FilesystemPathSegmentPattern::Literal(value.to_string())
}

fn fs_permission(permission: ClassPermissionPattern<FilesystemClass>) -> PermissionPattern {
    PermissionPattern::Filesystem(permission)
}

fn network(recipient: &str, resource: NetworkResourcePattern) -> PermissionPattern {
    PermissionPattern::Network(ClassPermissionPattern::<NetworkClass> {
        verb: Some(NetworkVerb::Connect),
        owner: EmptyOwnerPattern,
        recipient: AgentRecipientPattern::parse(recipient).unwrap(),
        resource,
    })
}

fn oplog_read(resource: OplogResourcePattern) -> PermissionPattern {
    PermissionPattern::Oplog(ClassPermissionPattern::<OplogClass> {
        verb: Some(OplogVerb::Read),
        owner: AgentOwnerPattern::parse("acme/shop/prod/cart/00000007-0000-8000-8000-000000000002")
            .unwrap(),
        recipient: AgentRecipientPattern::parse("acme/*/*/*/*").unwrap(),
        resource,
    })
}

fn fixed_uuid() -> Uuid {
    Uuid::from_u128(0x550e8400e29b41d4a716446655440000)
}

fn fixed_token_id() -> TokenId {
    TokenId(fixed_uuid())
}

fn card(lower_positive: Vec<PermissionPattern>, upper_positive: Vec<PermissionPattern>) -> Card {
    Card {
        card_id: CardId::new(),
        parent_ids: Vec::new(),
        lower_positive,
        lower_negative: Vec::new(),
        upper_positive,
        upper_negative: Vec::new(),
        created_at: JiffTimestamp::now(),
        expires_at: None,
        system_card: false,
        managed_by: None,
    }
}

#[test]
fn owner_wildcards_subsume_segments() {
    let broad = AgentOwnerPattern::parse("acme/shop/prod/*/*").unwrap();
    let narrow =
        AgentOwnerPattern::parse("acme/shop/prod/cart/00000007-0000-8000-8000-000000000002")
            .unwrap();

    assert!(broad.subsumes(&narrow));
    assert!(!narrow.subsumes(&broad));
}

/// Parses owner text whose concrete agent leaf may be written `Type#n`: agent `n` of type tag 7
/// with the trusted type name `Type`, as Golem builds the owner of a running agent.
pub(super) fn owner(text: &str) -> AgentOwnerPattern {
    match text.rsplit_once('/') {
        Some((prefix, leaf)) if leaf.contains('#') => {
            let (agent_type, n) = leaf.split_once('#').unwrap();
            let agent_id = crate::base_model::AgentId::from_parts(7, n.parse().unwrap());
            let mut pattern = AgentOwnerPattern::parse(&format!("{prefix}/{agent_id}")).unwrap();
            if let AgentOwnerPattern::Agent { agent, .. } = &mut pattern {
                *agent = AgentOwnerLeafPattern::agent(
                    agent_id,
                    Some(crate::model::agent::AgentTypeName(agent_type.to_string())),
                );
            }
            pattern
        }
        _ => AgentOwnerPattern::parse(text).unwrap(),
    }
}

/// The owner cases: the owner of a grant, the owner of a request, and whether the first covers
/// the second. The compatibility tests decide the same cases.
pub(super) fn owner_subsumption_cases() -> Vec<(&'static str, &'static str, bool)> {
    vec![
        ("acme/shop/prod/*/*", "acme/shop/prod/cart/Agent#1", true),
        ("acme/shop/*/*/*", "acme/shop/prod/cart/Agent#1", true),
        ("*/*/*/*/*", "acme/shop/prod/cart/Agent#1", true),
        (
            "acme/shop/prod/cart/Agent#1",
            "acme/shop/prod/cart/Agent#1",
            true,
        ),
        (
            "acme/shop/prod/cart/00000007-0000-8000-8000-000000000001",
            "acme/shop/prod/cart/Agent#1",
            true,
        ),
        (
            "acme/shop/prod/cart/Agent#1",
            "acme/shop/prod/cart/Agent#2",
            false,
        ),
        (
            "acme/shop/prod/cart/Agent#1",
            "acme/shop/prod/cart/*",
            false,
        ),
        (
            "acme/shop/prod/cart/Agent#1",
            "other/shop/prod/cart/Agent#1",
            false,
        ),
        (
            "acme/shop/prod/cart/CartAgent(*)",
            "acme/shop/prod/cart/CartAgent#4",
            true,
        ),
        (
            "acme/shop/prod/cart/CartAgent#4",
            "acme/shop/prod/cart/CartAgent(*)",
            false,
        ),
        (
            "acme/shop/prod/cart/ShoppingCart(*)",
            "acme/shop/prod/cart/ShoppingCart#4",
            true,
        ),
        (
            "acme/shop/prod/cart/ShoppingCart(*)",
            "acme/shop/prod/cart/Order#4",
            false,
        ),
        (
            "acme/shop/prod/cart/ShoppingCart(*)",
            "acme/shop/prod/cart/00000007-0000-8000-8000-000000000004",
            false,
        ),
        (
            "acme/shop/prod/cart/*",
            "acme/shop/prod/other/Agent#1",
            false,
        ),
        ("acme/*/*/*/*", "other/shop/prod/cart/Agent#1", false),
    ]
}

#[test_gen]
fn generate_owner_subsumption_tests(r: &mut DynamicTestRegistration) {
    for (left, right, expected) in owner_subsumption_cases() {
        add_test!(
            r,
            format!(
                "owner_subsumption_{}_{}_{}",
                test_name(left),
                if expected {
                    "subsumes"
                } else {
                    "does_not_subsume"
                },
                test_name(right)
            ),
            TestProperties::unit_test(),
            || {
                assert_eq!(owner(left).subsumes(&owner(right)), expected);
            }
        );
    }
}

/// The agents of one type as Golem builds their owners: each has an ID from one of the
/// derivations Golem issues and the trusted type name. Keyed, unkeyed, ephemeral and forked
/// agents, and an imported 1.6 phantom agent, are all agents of the type.
pub(super) fn agents_of_type(
    agent_type: &str,
    type_tag: u32,
) -> Vec<(&'static str, AgentOwnerLeafPattern)> {
    use crate::base_model::environment::EnvironmentId;
    use crate::base_model::type_id::TypeId;
    use crate::base_model::{AgentFingerprint, AgentId, IdempotencyKey, IdempotencyScope};
    use crate::model::agent::{AgentKey, AgentTypeName};
    use crate::schema::{SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue};

    let environment = EnvironmentId(Uuid::from_u128(1));
    let type_id = TypeId::try_from(type_tag).unwrap();
    let type_name = AgentTypeName(agent_type.to_string());
    let key = AgentKey::new(
        type_name.clone(),
        TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::record(Vec::new())),
            SchemaValue::Record { fields: Vec::new() },
        ),
    )
    .unwrap();
    let keyed = AgentId::keyed(environment, type_id, &key);
    let idempotency_key = |value: &str| IdempotencyKey::new(value.to_string());
    [
        ("keyed", keyed),
        ("unkeyed", AgentId::random(type_id)),
        (
            "unkeyed with an idempotency key",
            AgentId::idempotent_create(
                environment,
                type_id,
                &IdempotencyScope::Pair {
                    issuer: "golem".to_string(),
                    subject: "account:acct".to_string(),
                },
                &idempotency_key("k"),
            ),
        ),
        (
            "ephemeral",
            AgentId::ephemeral_invocation(environment, type_id, &idempotency_key("owner")),
        ),
        (
            "allocated inside an agent",
            AgentId::allocated(
                environment,
                type_tag,
                keyed,
                AgentFingerprint(Uuid::from_u128(5)),
                &idempotency_key("call"),
            ),
        ),
        (
            "forked",
            AgentId::durable_stream_fork(environment, keyed, "fork"),
        ),
        (
            "imported 1.6 phantom",
            AgentId::imported_phantom(
                environment,
                type_id,
                &format!("{agent_type}()[550e8400-e29b-41d4-a716-446655440000]"),
            ),
        ),
    ]
    .into_iter()
    .map(|(kind, agent_id)| {
        (
            kind,
            AgentOwnerLeafPattern::agent(agent_id, Some(type_name.clone())),
        )
    })
    .collect()
}

/// Replaces the leaf of the agent owner of `target`.
pub(super) fn with_agent_leaf(
    mut target: PermissionTarget,
    leaf: &AgentOwnerLeafPattern,
) -> PermissionTarget {
    let owner = match &mut target {
        PermissionTarget::Filesystem(target) => target.owner.as_agent_mut().unwrap(),
        PermissionTarget::Env(target) => &mut target.owner,
        PermissionTarget::Oplog(target) => &mut target.owner,
        PermissionTarget::Config(target) => &mut target.owner,
        PermissionTarget::Agent(target) => &mut target.owner,
        _ => panic!("not an agent-owned target"),
    };
    let AgentOwnerPattern::Agent { agent, .. } = owner else {
        panic!("not a concrete agent owner");
    };
    *agent = leaf.clone();
    target
}

/// The classes that an agent owns, each with a verb and a resource of the class. The
/// compatibility tests decide the same classes.
pub(super) const AGENT_OWNED_CLASSES: [(&str, &str, &str); 5] = [
    ("agent", "invoke", "add-item"),
    ("env", "read", "GOLEM_AGENT_ID"),
    ("filesystem", "read", "/data/a.txt"),
    ("oplog", "read", "*"),
    ("config", "read", "model.retry-count"),
];

/// These tests guard the type-name match of `Type(*)` owners for every kind of agent of the type.
#[test]
fn type_wildcard_grants_cover_every_agent_of_the_type_in_every_agent_owned_class() {
    let holder = RecipientPattern::parse("acme/shop/prod/cart/Caller").unwrap();
    let untyped = AgentOwnerLeafPattern::agent(crate::base_model::AgentId::from_parts(7, 1), None);

    for (class, verb, resource) in AGENT_OWNED_CLASSES {
        let grant = |owner: &str| {
            parse_permission(&format!(
                "{class}(acme/shop/prod/cart/{owner}) @ * : {verb} : {resource}"
            ))
            .unwrap()
        };
        let target = |leaf: &AgentOwnerLeafPattern| {
            with_agent_leaf(
                grant("00000007-0000-8000-8000-000000000001").to_target(),
                leaf,
            )
        };
        let surface =
            EffectiveSurface::from_grants(&[grant("Cart(*)")], &[], &[], &[], &holder).unwrap();

        for (kind, agent) in agents_of_type("Cart", 7) {
            assert!(
                surface.authorize(&target(&agent)).unwrap(),
                "{class} grant on Cart(*) must cover the {kind} Cart agent"
            );
        }
        for (kind, agent) in agents_of_type("CartX", 8) {
            assert!(
                !surface.authorize(&target(&agent)).unwrap(),
                "{class} grant on Cart(*) must not cover the {kind} CartX agent"
            );
        }
        assert!(
            !surface.authorize(&target(&untyped)).unwrap(),
            "{class} grant on Cart(*) must not cover an agent without its type name"
        );
    }
}

#[test]
fn type_wildcard_denials_cover_every_agent_of_the_type() {
    let holder = RecipientPattern::parse("acme/shop/prod/cart/Caller").unwrap();
    let grant = |owner: &str| {
        parse_permission(&format!(
            "agent(acme/shop/prod/cart/{owner}) @ * : invoke : add-item"
        ))
        .unwrap()
    };
    let target = |leaf: &AgentOwnerLeafPattern| {
        with_agent_leaf(
            grant("00000007-0000-8000-8000-000000000001").to_target(),
            leaf,
        )
    };
    let all_agents = grant("*");
    let denied_type = grant("Cart(*)");

    let with_upper_denial = EffectiveSurface::from_grants(
        std::slice::from_ref(&all_agents),
        &[],
        &[],
        std::slice::from_ref(&denied_type),
        &holder,
    )
    .unwrap();
    let with_lower_denial = EffectiveSurface::from_grants(
        std::slice::from_ref(&all_agents),
        std::slice::from_ref(&denied_type),
        &[],
        &[],
        &holder,
    )
    .unwrap();

    for surface in [with_upper_denial, with_lower_denial] {
        for (kind, agent) in agents_of_type("Cart", 7) {
            assert!(
                !surface.authorize(&target(&agent)).unwrap(),
                "a denial on Cart(*) must deny the {kind} Cart agent"
            );
        }
        for (kind, agent) in agents_of_type("CartX", 8) {
            assert!(
                surface.authorize(&target(&agent)).unwrap(),
                "a denial on Cart(*) must not deny the {kind} CartX agent"
            );
        }
    }
}

#[test]
fn invalid_owner_paths_fail_subsumption() {
    assert_matches!(
        AgentOwnerPattern::parse("acme//prod/cart/00000007-0000-8000-8000-000000000002"),
        Err(path) if path == "acme//prod/cart/00000007-0000-8000-8000-000000000002"
    );
    assert_matches!(AgentOwnerPattern::parse("acme/*/prod/*/*"), Err(_));
    assert_matches!(
        AgentOwnerPattern::parse("*/shop/prod/cart/00000007-0000-8000-8000-000000000002"),
        Err(_)
    );
}

#[test]
fn recipient_patterns_subsume_only_matching_holder_subtrees() {
    let account = AccountRecipientPattern::parse("acme").unwrap();
    let account_environments = EnvironmentRecipientPattern::parse("acme/*/*").unwrap();
    let environment = EnvironmentRecipientPattern::parse("acme/shop/prod").unwrap();
    let account_agents = AgentRecipientPattern::parse("acme/*/*/*/*").unwrap();
    let application_agents = AgentRecipientPattern::parse("acme/shop/*/*/*").unwrap();
    let agent_type = AgentRecipientPattern::parse("acme/shop/prod/cart-svc/*").unwrap();
    let agent = AgentRecipientPattern::parse("acme/shop/prod/cart-svc/ShoppingCart").unwrap();
    let other_agent =
        AgentRecipientPattern::parse("other/shop/prod/cart-svc/ShoppingCart").unwrap();

    assert!(account.subsumes(&agent));
    assert!(account.subsumes(&environment));
    assert!(account_environments.subsumes(&environment));
    assert!(account_environments.subsumes(&agent));
    assert!(environment.subsumes(&agent));
    assert!(account_agents.subsumes(&agent));
    assert!(application_agents.subsumes(&agent));
    assert!(!account_agents.subsumes(&environment));
    assert!(agent_type.subsumes(&agent));
    assert!(!agent.subsumes(&agent_type));
    assert!(!account.subsumes(&other_agent));
}

#[test_gen]
fn generate_recipient_subsumption_scope_tests(r: &mut DynamicTestRegistration) {
    let environment_cases = [
        ("*", "acme/shop/prod", true),
        ("acme/*/*", "acme/shop/prod", true),
        ("acme/*/*", "other/shop/prod", false),
        ("acme/shop/*", "acme/shop/prod", true),
        (
            "acme/shop/prod",
            "acme/shop/prod/cart-svc/ShoppingCart(\"42\")",
            true,
        ),
        ("acme/shop/prod", "acme/shop/*", false),
    ];

    for (left, right, expected) in environment_cases {
        add_test!(
            r,
            format!(
                "environment_recipient_subsumption_{}_{}_{}",
                test_name(left),
                if expected {
                    "subsumes"
                } else {
                    "does_not_subsume"
                },
                test_name(right)
            ),
            TestProperties::unit_test(),
            || {
                let left = EnvironmentRecipientPattern::parse(left).unwrap();
                let right = EnvironmentRecipientPattern::parse(right).unwrap();

                assert_eq!(left.subsumes(&right), expected);
            }
        );
    }

    let agent_cases = [
        ("*", "acme/shop/prod/cart-svc/ShoppingCart(\"42\")", true),
        (
            "acme/*/*/*/*",
            "acme/shop/prod/cart-svc/ShoppingCart(\"42\")",
            true,
        ),
        (
            "acme/*/*/*/*",
            "other/shop/prod/cart-svc/ShoppingCart(\"42\")",
            false,
        ),
        ("acme/shop/*/*/*", "acme/shop/prod/*/*", true),
        ("acme/shop/prod/*/*", "acme/shop/*/*/*", false),
        ("acme/shop/prod/*/*", "acme/shop/prod/cart-svc/*", true),
        ("acme/shop/prod/cart-svc/*", "acme/shop/prod/*/*", false),
        (
            "acme/shop/prod/cart-svc/*",
            "acme/shop/prod/cart-svc/ShoppingCart(\"42\")",
            true,
        ),
        (
            "acme/shop/prod/cart-svc/ShoppingCart(\"42\")",
            "acme/shop/prod/cart-svc/*",
            false,
        ),
    ];

    for (left, right, expected) in agent_cases {
        add_test!(
            r,
            format!(
                "agent_recipient_subsumption_{}_{}_{}",
                test_name(left),
                if expected {
                    "subsumes"
                } else {
                    "does_not_subsume"
                },
                test_name(right)
            ),
            TestProperties::unit_test(),
            || {
                let left = AgentRecipientPattern::parse(left).unwrap();
                let right = AgentRecipientPattern::parse(right).unwrap();

                assert_eq!(left.subsumes(&right), expected);
            }
        );
    }
}

/// The holder of the recipient matching cases.
pub(super) const RECIPIENT_HOLDER: &str = "acme/shop/prod/cart-svc/ShoppingCart(\"42\")";

/// The recipient matching cases: the recipient of a grant, and whether it covers
/// `RECIPIENT_HOLDER`. The compatibility tests decide the same cases.
pub(super) fn recipient_matching_cases() -> Vec<(&'static str, bool)> {
    vec![
        ("*", true),
        ("acme", true),
        ("acme/*/*", true),
        ("acme/shop/*", true),
        ("acme/shop/prod", true),
        ("acme/*/*/*/*", true),
        ("acme/shop/*/*/*", true),
        ("acme/shop/prod/cart-svc/*", true),
        ("acme/shop/prod/other-svc/*", false),
        ("other", false),
    ]
}

#[test_gen]
fn generate_recipient_matching_tests(r: &mut DynamicTestRegistration) {
    for (recipient, expected) in recipient_matching_cases() {
        add_test!(
            r,
            format!(
                "recipient_matching_{}_{}",
                test_name(recipient),
                if expected {
                    "subsumes_holder"
                } else {
                    "does_not_subsume_holder"
                }
            ),
            TestProperties::unit_test(),
            || {
                assert_eq!(
                    recipient_subsumes_holder(recipient, RECIPIENT_HOLDER),
                    expected
                );
            }
        );
    }
}

fn recipient_subsumes_holder(recipient: &str, holder: &str) -> bool {
    parse_recipient(recipient).subsumes(&parse_recipient(holder))
}

pub(super) fn parse_recipient(value: &str) -> RecipientPattern {
    AgentRecipientPattern::parse(value)
        .or_else(|_| EnvironmentRecipientPattern::parse(value))
        .or_else(|_| AccountRecipientPattern::parse(value))
        .unwrap()
}

#[test]
fn glob_resource_subsumes_concrete_resource() {
    let broad = fs(
        "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002",
        "acme/shop/prod/cart/agent",
        fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
    );
    let narrow = fs(
        "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002",
        "acme/shop/prod/cart/agent",
        fs_path(vec![fs_lit("data"), fs_lit("item.json")]),
    );

    assert!(broad.subsumes(&narrow));
    assert!(!narrow.subsumes(&broad));
}

/// The path glob cases: a name, the path of a grant, the path of a request, and whether the first
/// covers the second. The compatibility tests decide the same cases.
pub(super) fn glob_resource_cases() -> Vec<(
    &'static str,
    FilesystemResourcePattern,
    FilesystemResourcePattern,
    bool,
)> {
    vec![
        (
            "any_subsumes_exact",
            FilesystemResourcePattern::any(),
            fs_path(vec![fs_lit("data"), fs_lit("file.txt")]),
            true,
        ),
        (
            "double_star_glob_subsumes_exact_prefix",
            fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
            fs_path(vec![fs_lit("data"), fs_lit("file.txt")]),
            true,
        ),
        (
            "double_star_glob_subsumes_deep_prefix",
            fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
            fs_path(vec![fs_lit("data"), fs_lit("x"), fs_lit("y"), fs_lit("z")]),
            true,
        ),
        (
            "double_star_glob_subsumes_zero_segments",
            fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
            fs_path(vec![fs_lit("data")]),
            true,
        ),
        (
            "infix_double_star_subsumes_deep_suffix",
            fs_path(vec![
                fs_lit("data"),
                FilesystemPathSegmentPattern::GlobStar,
                fs_lit("secret.txt"),
            ]),
            fs_path(vec![
                fs_lit("data"),
                fs_lit("x"),
                fs_lit("y"),
                fs_lit("secret.txt"),
            ]),
            true,
        ),
        (
            "star_glob_subsumes_exact_prefix",
            fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::Star]),
            fs_path(vec![fs_lit("data"), fs_lit("file.txt")]),
            true,
        ),
        (
            "star_glob_does_not_subsume_deep_prefix",
            fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::Star]),
            fs_path(vec![fs_lit("data"), fs_lit("x"), fs_lit("file.txt")]),
            false,
        ),
        (
            "exact_subsumes_same_exact",
            fs_path(vec![fs_lit("data"), fs_lit("file.txt")]),
            fs_path(vec![fs_lit("data"), fs_lit("file.txt")]),
            true,
        ),
        (
            "exact_does_not_subsume_glob",
            fs_path(vec![fs_lit("data"), fs_lit("file.txt")]),
            fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
            false,
        ),
        (
            "wrong_glob_prefix_does_not_subsume_exact",
            fs_path(vec![
                fs_lit("private"),
                FilesystemPathSegmentPattern::GlobStar,
            ]),
            fs_path(vec![fs_lit("data"), fs_lit("file.txt")]),
            false,
        ),
    ]
}

#[test]
fn filesystem_patterns_take_escaped_asterisks_as_literal_text() {
    let parse = |text| FilesystemResourcePattern::parse_resource(text);
    let segments = |text| {
        let FilesystemResourcePattern::Path(path) = parse(text).unwrap();
        path.segments
    };
    assert_eq!(
        segments("/logs/a\\*b.log"),
        vec![fs_lit("logs"), fs_lit("a\\*b.log")]
    );
    assert_eq!(segments("/logs/\\*"), vec![fs_lit("logs"), fs_lit("\\*")]);
    assert_eq!(
        segments("/logs/\\*\\*/a\\\\b"),
        vec![fs_lit("logs"), fs_lit("\\*\\*"), fs_lit("a\\\\b")]
    );
    assert_eq!(
        segments("/logs/*/**"),
        vec![
            fs_lit("logs"),
            FilesystemPathSegmentPattern::Star,
            FilesystemPathSegmentPattern::GlobStar
        ]
    );
    for text in [
        "/logs/a*b",
        "/logs/a\\\\*b",
        "/logs/\\**",
        "/logs/*\\*",
        "/logs/***",
    ] {
        assert!(parse(text).is_err(), "{text}");
    }

    let named_star = fs_path(vec![fs_lit("logs"), fs_lit("\\*")]);
    assert!(!named_star.subsumes(&fs_path(vec![fs_lit("logs"), fs_lit("x")])));
    assert!(parse("/logs/*").unwrap().subsumes(&named_star));
}

#[test_gen]
fn generate_glob_resource_subsumption_tests(r: &mut DynamicTestRegistration) {
    for (name, left, right, expected) in glob_resource_cases() {
        let left = std::sync::Arc::new(left);
        let right = std::sync::Arc::new(right);
        add_test!(
            r,
            format!("glob_resource_subsumption_{name}"),
            TestProperties::unit_test(),
            || {
                let left = fs(
                    "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002",
                    "acme/*/*/*/*",
                    (*left).clone(),
                );
                let right = fs(
                    "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002",
                    "acme/*/*/*/*",
                    (*right).clone(),
                );

                assert_eq!(left.subsumes(&right), expected);
            }
        );
    }
}

#[test_gen]
fn generate_domain_resource_subsumption_tests(r: &mut DynamicTestRegistration) {
    let application_cases = [(
        "application_unit_subsumes_unit",
        ApplicationResourcePattern,
        ApplicationResourcePattern,
        true,
    )];

    for (name, left, right, expected) in application_cases {
        let left = std::sync::Arc::new(left);
        let right = std::sync::Arc::new(right);
        add_test!(r, name, TestProperties::unit_test(), || {
            assert_eq!(left.as_ref().subsumes(right.as_ref()), expected);
        });
    }

    let environment_cases = [
        (
            "environment_any_subsumes_revision",
            EnvironmentResourcePattern::Any,
            EnvironmentResourcePattern::Revision { revision: 42 },
            true,
        ),
        (
            "environment_revision_does_not_subsume_any",
            EnvironmentResourcePattern::Revision { revision: 42 },
            EnvironmentResourcePattern::Any,
            false,
        ),
        (
            "environment_revision_requires_same_revision",
            EnvironmentResourcePattern::Revision { revision: 42 },
            EnvironmentResourcePattern::Revision { revision: 43 },
            false,
        ),
    ];

    for (name, left, right, expected) in environment_cases {
        let left = std::sync::Arc::new(left);
        let right = std::sync::Arc::new(right);
        add_test!(r, name, TestProperties::unit_test(), || {
            assert_eq!(left.as_ref().subsumes(right.as_ref()), expected);
        });
    }

    let component_cases = [
        (
            "component_any_subsumes_revision",
            ComponentResourcePattern::Any,
            ComponentResourcePattern::Revision { revision: 42 },
            true,
        ),
        (
            "component_revision_does_not_subsume_any",
            ComponentResourcePattern::Revision { revision: 42 },
            ComponentResourcePattern::Any,
            false,
        ),
        (
            "component_revision_requires_same_revision",
            ComponentResourcePattern::Revision { revision: 42 },
            ComponentResourcePattern::Revision { revision: 43 },
            false,
        ),
    ];

    for (name, left, right, expected) in component_cases {
        let left = std::sync::Arc::new(left);
        let right = std::sync::Arc::new(right);
        add_test!(r, name, TestProperties::unit_test(), || {
            assert_eq!(left.as_ref().subsumes(right.as_ref()), expected);
        });
    }

    let agent_cases = [
        (
            "agent_any_subsumes_method",
            AgentResourcePattern::Any,
            AgentResourcePattern::Method(AgentMethodName("charge".to_string())),
            true,
        ),
        (
            "agent_method_does_not_subsume_any",
            AgentResourcePattern::Method(AgentMethodName("charge".to_string())),
            AgentResourcePattern::Any,
            false,
        ),
        (
            "agent_invocation_uuid_requires_same_uuid",
            AgentResourcePattern::InvocationId(AgentInvocationIdPattern::Uuid(fixed_uuid())),
            AgentResourcePattern::InvocationId(AgentInvocationIdPattern::Uuid(Uuid::nil())),
            false,
        ),
        (
            "agent_oplog_index_requires_same_index",
            AgentResourcePattern::OplogIndex(42),
            AgentResourcePattern::OplogIndex(42),
            true,
        ),
        (
            "agent_any_subsumes_empty",
            AgentResourcePattern::Any,
            AgentResourcePattern::Empty,
            true,
        ),
        (
            "agent_empty_only_subsumes_empty",
            AgentResourcePattern::Empty,
            AgentResourcePattern::Empty,
            true,
        ),
        (
            "agent_empty_does_not_subsume_method",
            AgentResourcePattern::Empty,
            AgentResourcePattern::Method(AgentMethodName("charge".to_string())),
            false,
        ),
    ];

    for (name, left, right, expected) in agent_cases {
        let left = std::sync::Arc::new(left);
        let right = std::sync::Arc::new(right);
        add_test!(r, name, TestProperties::unit_test(), || {
            assert_eq!(left.as_ref().subsumes(right.as_ref()), expected);
        });
    }

    let tool_cases = [
        (
            "tool_any_subsumes_invocation",
            ToolResourcePattern::AnyInvocation,
            ToolResourcePattern::parse_resource("search").unwrap(),
            true,
        ),
        (
            "tool_invocation_does_not_subsume_any",
            ToolResourcePattern::parse_resource("search").unwrap(),
            ToolResourcePattern::AnyInvocation,
            false,
        ),
        (
            "tool_invocation_matches_argument_patterns",
            ToolResourcePattern::parse_resource("search --pattern=*").unwrap(),
            ToolResourcePattern::parse_resource("search --pattern=cart").unwrap(),
            true,
        ),
    ];

    for (name, left, right, expected) in tool_cases {
        let left = std::sync::Arc::new(left);
        let right = std::sync::Arc::new(right);
        add_test!(r, name, TestProperties::unit_test(), || {
            assert_eq!(left.as_ref().subsumes(right.as_ref()), expected);
        });
    }

    let plan_cases = [
        (
            "plan_any_subsumes_named",
            PlanResourcePattern::Any,
            PlanResourcePattern::Plan(PlanIdPattern::Identifier(PlanIdentifier(
                "plan-a".to_string(),
            ))),
            true,
        ),
        (
            "plan_named_does_not_subsume_any",
            PlanResourcePattern::Plan(PlanIdPattern::Identifier(PlanIdentifier(
                "plan-a".to_string(),
            ))),
            PlanResourcePattern::Any,
            false,
        ),
    ];

    for (name, left, right, expected) in plan_cases {
        let left = std::sync::Arc::new(left);
        let right = std::sync::Arc::new(right);
        add_test!(r, name, TestProperties::unit_test(), || {
            assert_eq!(left.as_ref().subsumes(right.as_ref()), expected);
        });
    }

    let account_token_cases = [
        (
            "account_token_any_subsumes_token",
            AccountTokenResourcePattern::Any,
            AccountTokenResourcePattern::Token(fixed_token_id()),
            true,
        ),
        (
            "account_token_token_does_not_subsume_any",
            AccountTokenResourcePattern::Token(fixed_token_id()),
            AccountTokenResourcePattern::Any,
            false,
        ),
    ];

    for (name, left, right, expected) in account_token_cases {
        let left = std::sync::Arc::new(left);
        let right = std::sync::Arc::new(right);
        add_test!(r, name, TestProperties::unit_test(), || {
            assert_eq!(left.as_ref().subsumes(right.as_ref()), expected);
        });
    }

    let card_cases = [
        (
            "card_any_subsumes_install_target",
            CardResourcePattern::Any,
            CardResourcePattern::InstallTarget(
                AgentRecipientPattern::parse("acme/shop/prod/cart-svc/ShoppingCart").unwrap(),
            ),
            true,
        ),
        (
            "card_install_target_subsumes_narrower_target",
            CardResourcePattern::InstallTarget(
                AgentRecipientPattern::parse("acme/shop/prod/cart-svc/*").unwrap(),
            ),
            CardResourcePattern::InstallTarget(
                AgentRecipientPattern::parse("acme/shop/prod/cart-svc/ShoppingCart").unwrap(),
            ),
            true,
        ),
        (
            "card_install_target_does_not_subsume_any",
            CardResourcePattern::InstallTarget(
                AgentRecipientPattern::parse("acme/shop/prod/cart-svc/*").unwrap(),
            ),
            CardResourcePattern::Any,
            false,
        ),
    ];

    for (name, left, right, expected) in card_cases {
        let left = std::sync::Arc::new(left);
        let right = std::sync::Arc::new(right);
        add_test!(r, name, TestProperties::unit_test(), || {
            assert_eq!(left.as_ref().subsumes(right.as_ref()), expected);
        });
    }
}

#[test]
fn verb_wildcard_subsumes_class_verbs_only() {
    let any_filesystem = fs_permission(ClassPermissionPattern::<FilesystemClass> {
        verb: None,
        owner: AgentOwnerPattern::parse("acme/shop/prod/cart/00000007-0000-8000-8000-000000000002")
            .unwrap()
            .into(),
        recipient: AgentRecipientPattern::parse("acme/*/*/*/*").unwrap(),
        resource: fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
    });
    let read_file = fs_permission(ClassPermissionPattern::<FilesystemClass> {
        verb: Some(FilesystemVerb::Read),
        owner: AgentOwnerPattern::parse("acme/shop/prod/cart/00000007-0000-8000-8000-000000000002")
            .unwrap()
            .into(),
        recipient: AgentRecipientPattern::parse("acme/*/*/*/*").unwrap(),
        resource: fs_path(vec![fs_lit("data"), fs_lit("file.txt")]),
    });
    let write_file = fs_permission(ClassPermissionPattern::<FilesystemClass> {
        verb: Some(FilesystemVerb::Write),
        owner: AgentOwnerPattern::parse("acme/shop/prod/cart/00000007-0000-8000-8000-000000000002")
            .unwrap()
            .into(),
        recipient: AgentRecipientPattern::parse("acme/*/*/*/*").unwrap(),
        resource: fs_path(vec![fs_lit("data"), fs_lit("file.txt")]),
    });

    assert!(any_filesystem.subsumes(&read_file));
    assert!(any_filesystem.subsumes(&write_file));
    assert!(!read_file.subsumes(&write_file));
}

#[test]
fn network_resource_subsumption_checks_host_and_ports() {
    let port_range = network(
        "acme/*/*/*/*",
        NetworkResourcePattern::HostPort {
            host: "api.internal".to_string(),
            ports: PortPattern::range(8000, 9000),
        },
    );
    let port_single = network(
        "acme/*/*/*/*",
        NetworkResourcePattern::HostPort {
            host: "api.internal".to_string(),
            ports: PortPattern::single(8080),
        },
    );
    let wrong_host = network(
        "acme/*/*/*/*",
        NetworkResourcePattern::HostPort {
            host: "other.internal".to_string(),
            ports: PortPattern::single(8080),
        },
    );
    let wildcard_host = network(
        "acme/*/*/*/*",
        NetworkResourcePattern::HostPort {
            host: "*.internal".to_string(),
            ports: PortPattern::single(8080),
        },
    );
    let deeper_host = network(
        "acme/*/*/*/*",
        NetworkResourcePattern::HostPort {
            host: "api.us.internal".to_string(),
            ports: PortPattern::single(8080),
        },
    );

    assert!(port_range.subsumes(&port_single));
    assert!(!port_single.subsumes(&port_range));
    assert!(!port_range.subsumes(&wrong_host));
    assert!(wildcard_host.subsumes(&port_single));
    assert!(!wildcard_host.subsumes(&deeper_host));
}

#[test]
fn oplog_ranges_subsume_inner_ranges() {
    let broad = oplog_read(OplogResourcePattern::range(Some(100), Some(500)));
    let narrow = oplog_read(OplogResourcePattern::range(Some(200), Some(300)));

    assert!(broad.subsumes(&narrow));
    assert!(!narrow.subsumes(&broad));
}

#[test]
fn subsumption_requires_same_permission_class() {
    let filesystem = fs(
        "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002",
        "acme/shop/prod/cart/agent",
        fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
    );
    let network = network(
        "acme/shop/prod/cart/agent",
        NetworkResourcePattern::HostPort {
            host: "api.internal".to_string(),
            ports: PortPattern::Any,
        },
    );

    assert!(!filesystem.subsumes(&network));
    assert!(!network.subsumes(&filesystem));
}

#[test]
fn derivation_must_be_subsumed_by_parent_union() {
    let parent_grant = fs(
        "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002",
        "acme/shop/prod/cart/agent",
        fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
    );
    let child_grant = fs(
        "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002",
        "acme/shop/prod/cart/agent",
        fs_path(vec![fs_lit("data"), fs_lit("file.txt")]),
    );
    let denied_child = fs(
        "other/shop/prod/cart/00000007-0000-8000-8000-000000000002",
        "acme/shop/prod/cart/agent",
        fs_path(vec![fs_lit("data"), fs_lit("file.txt")]),
    );

    let parent = card(vec![parent_grant], Vec::new());
    let parent_surface = DelegationSurface::from_cards(std::slice::from_ref(&parent));

    assert!(
        parent_surface
            .validate_attenuation(std::slice::from_ref(&child_grant), &[], &[], &[],)
            .is_ok()
    );
    assert_matches!(
        parent_surface.validate_attenuation(std::slice::from_ref(&denied_child), &[], &[], &[],),
        Err(CardAlgebraError::LowerBoundTooBroad { .. })
    );
}

#[test]
fn derivation_checks_upper_bounds_against_parent_upper_surface() {
    let parent_upper = fs(
        "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002",
        "acme/shop/prod/cart/agent",
        fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
    );
    let child_upper = fs(
        "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002",
        "acme/shop/prod/cart/agent",
        fs_path(vec![fs_lit("data"), fs_lit("file.txt")]),
    );
    let too_broad_child_upper = fs(
        "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002",
        "acme/shop/prod/cart/agent",
        fs_path(vec![fs_lit("other"), fs_lit("file.txt")]),
    );
    let parent = card(Vec::new(), vec![parent_upper.clone()]);
    let parent_surface = DelegationSurface::from_cards(std::slice::from_ref(&parent));

    assert!(
        parent_surface
            .validate_attenuation(&[], &[], std::slice::from_ref(&child_upper), &[],)
            .is_ok()
    );
    assert_matches!(
        parent_surface.validate_attenuation(
            &[],
            &[],
            std::slice::from_ref(&too_broad_child_upper),
            &[],
        ),
        Err(CardAlgebraError::UpperBoundTooBroad { .. })
    );
    assert_matches!(
        parent_surface.validate_attenuation(&[], &[], &[], &[]),
        Err(CardAlgebraError::UpperCeilingNotKept { ceiling }) if *ceiling == parent_upper
    );
}

#[test]
fn attenuation_rejects_upper_positive_for_disjoint_recipient() {
    let holder = "acme/shop/prod/cart/agent";
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let parent_upper = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
    );
    let child_upper = fs(
        owner,
        "acme/shop/prod/cart/child",
        fs_path(vec![fs_lit("data"), fs_lit("file.txt")]),
    );
    let parent = card(Vec::new(), vec![parent_upper]);
    let parent_surface = DelegationSurface::from_cards(std::slice::from_ref(&parent));

    assert_matches!(
        parent_surface.validate_attenuation(&[], &[], std::slice::from_ref(&child_upper), &[],),
        Err(CardAlgebraError::UpperCeilingNotKept { .. })
    );
}

#[test]
fn attenuation_rejects_narrowing_upper_positive_recipient() {
    let holder = "acme/shop/prod/cart/agent";
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let other_recipient = "acme/shop/prod/cart/other";
    let parent_upper = fs(
        owner,
        "*",
        fs_path(vec![fs_lit("data"), fs_lit("public.txt")]),
    );
    let child_upper = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("public.txt")]),
    );
    let lower_grant = fs(
        owner,
        other_recipient,
        fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]),
    );
    let parent_ceiling = card(Vec::new(), vec![parent_upper]);
    let companion = card(vec![lower_grant], Vec::new());
    let child_ceiling = card(Vec::new(), vec![child_upper.clone()]);
    let recipient = RecipientPattern::parse(other_recipient).unwrap();
    let parent_surface =
        EffectiveSurface::from_cards(&[parent_ceiling.clone(), companion.clone()], &recipient)
            .unwrap();
    let child_surface =
        EffectiveSurface::from_cards(&[child_ceiling, companion], &recipient).unwrap();
    let secret = fs_target(owner, fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]));

    assert!(!parent_surface.authorize(&secret).unwrap());
    assert!(child_surface.authorize(&secret).unwrap());

    let delegation_surface = DelegationSurface::from_cards(std::slice::from_ref(&parent_ceiling));
    assert_matches!(
        delegation_surface.validate_attenuation(&[], &[], std::slice::from_ref(&child_upper), &[],),
        Err(CardAlgebraError::UpperCeilingNotKept { .. })
    );
}

#[test]
fn attenuation_accepts_equivalent_disjoint_recipient_ceilings() {
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let upper_a = fs(
        owner,
        "acme/shop/prod/cart/a",
        fs_path(vec![fs_lit("data"), fs_lit("public.txt")]),
    );
    let upper_b = fs(
        owner,
        "acme/shop/prod/cart/b",
        fs_path(vec![fs_lit("data"), fs_lit("public.txt")]),
    );
    let parent_a = card(Vec::new(), vec![upper_a.clone()]);
    let parent_b = card(Vec::new(), vec![upper_b.clone()]);
    let parent_surface = DelegationSurface::from_cards(&[parent_a, parent_b]);

    let result = parent_surface.validate_attenuation(&[], &[], &[upper_a, upper_b], &[]);

    assert!(
        result.is_ok(),
        "retaining the same holder-local ceilings must be accepted: {result:?}"
    );
}

#[test]
fn attenuation_accepts_lower_grant_where_retained_ceiling_is_locally_top() {
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let recipient_a = "acme/shop/prod/cart/a";
    let recipient_b = "acme/shop/prod/cart/b";
    let parent_lower = fs(
        owner,
        "*",
        fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
    );
    let child_lower = fs(
        owner,
        recipient_b,
        fs_path(vec![fs_lit("data"), fs_lit("public.txt")]),
    );
    let retained_upper = fs(
        owner,
        recipient_a,
        fs_path(vec![fs_lit("data"), fs_lit("public.txt")]),
    );
    let parent = card(vec![parent_lower], vec![retained_upper.clone()]);
    let parent_surface = DelegationSurface::from_cards(std::slice::from_ref(&parent));

    let result = parent_surface.validate_attenuation(
        std::slice::from_ref(&child_lower),
        &[],
        std::slice::from_ref(&retained_upper),
        &[],
    );

    assert!(
        result.is_ok(),
        "the unchanged ceiling is implicit top for the lower grant's disjoint recipient: {result:?}"
    );
}

#[test]
fn attenuation_rejects_dropped_positive_ceiling_when_child_has_lower_grant() {
    let holder = "acme/shop/prod/cart/agent";
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let recipient = RecipientPattern::parse(holder).unwrap();
    let read_public = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("public.txt")]),
    );
    let read_secret = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]),
    );
    let bounded_parent = card(vec![read_public.clone()], vec![read_public.clone()]);
    let companion = card(vec![read_secret], Vec::new());
    let parent_cards = [bounded_parent, companion.clone()];
    let parent_surface = EffectiveSurface::from_cards(&parent_cards, &recipient).unwrap();
    let parent_delegation_surface = DelegationSurface::from_cards(&parent_cards);

    let child = card(vec![read_public.clone()], Vec::new());
    let child_surface = EffectiveSurface::from_cards(&[child, companion], &recipient).unwrap();
    let secret_target = fs_target(owner, fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]));

    assert!(!parent_surface.authorize(&secret_target).unwrap());
    assert!(child_surface.authorize(&secret_target).unwrap());
    assert_matches!(
        parent_delegation_surface.validate_attenuation(
            std::slice::from_ref(&read_public),
            &[],
            &[],
            &[],
        ),
        Err(CardAlgebraError::UpperCeilingNotKept { .. })
    );
}

#[test]
fn attenuation_preserves_parent_denials_and_accepts_additions_on_both_bounds() {
    let holder = "acme/shop/prod/cart/agent";
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let parent_grant = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
    );
    let child_grant = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("file.txt")]),
    );
    let added_negative = fs(
        owner,
        holder,
        fs_path(vec![
            fs_lit("other"),
            FilesystemPathSegmentPattern::GlobStar,
        ]),
    );
    let inherited_negative = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]),
    );
    let mut parent = card(vec![parent_grant.clone()], vec![parent_grant]);
    parent.lower_negative = vec![inherited_negative.clone()];
    parent.upper_negative = vec![inherited_negative.clone()];
    let parent_id = parent.card_id;
    let parent_surface = DelegationSurface::from_cards(std::slice::from_ref(&parent));
    let resulting_negative = vec![inherited_negative, added_negative];

    assert_matches!(
        parent_surface.validate_attenuation(
            std::slice::from_ref(&child_grant),
            std::slice::from_ref(&resulting_negative[1]),
            &[],
            &[],
        ),
        Err(CardAlgebraError::LowerDenialNotKept { .. })
    );
    assert_matches!(
        parent_surface.validate_attenuation(
            &[],
            &resulting_negative,
            std::slice::from_ref(&child_grant),
            std::slice::from_ref(&resulting_negative[1]),
        ),
        Err(CardAlgebraError::UpperDenialNotKept { .. })
    );

    let witness = parent_surface
        .validate_attenuation(
            std::slice::from_ref(&child_grant),
            &resulting_negative,
            std::slice::from_ref(&child_grant),
            &resulting_negative,
        )
        .unwrap();

    assert_eq!(witness, vec![parent_id]);
}

#[test]
fn attenuation_witness_excludes_grantless_lower_denial_parent() {
    let holder = "acme/shop/prod/cart/agent";
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let parent_grant = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
    );
    let child_grant = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("public.txt")]),
    );
    let inherited_negative = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]),
    );
    let granting_parent = card(vec![parent_grant], Vec::new());
    let granting_parent_id = granting_parent.card_id;
    let mut denial_parent = card(Vec::new(), Vec::new());
    denial_parent.lower_negative = vec![inherited_negative.clone()];
    let parent_surface = DelegationSurface::from_cards(&[granting_parent, denial_parent]);

    let witness = parent_surface
        .validate_attenuation(std::slice::from_ref(&child_grant), &[], &[], &[])
        .unwrap();

    assert_eq!(witness, vec![granting_parent_id]);
}

#[test]
fn attenuation_does_not_preserve_a_parent_denial_with_an_unrelated_recipient() {
    let holder = "acme/shop/prod/cart/agent";
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let recipient = RecipientPattern::parse(holder).unwrap();
    let parent_grant = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
    );
    let child_grant = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
    );
    let inherited_negative = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]),
    );
    let unrelated_recipient_negative = fs(
        owner,
        "other/shop/prod/cart/agent",
        fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]),
    );
    let mut parent = card(vec![parent_grant.clone()], vec![parent_grant]);
    parent.lower_negative = vec![inherited_negative.clone()];
    parent.upper_negative = vec![inherited_negative.clone()];
    let parent_delegation_surface = DelegationSurface::from_cards(std::slice::from_ref(&parent));
    let parent_surface =
        EffectiveSurface::from_cards(std::slice::from_ref(&parent), &recipient).unwrap();
    let mut child = card(vec![child_grant.clone()], vec![child_grant.clone()]);
    child.lower_negative = vec![unrelated_recipient_negative.clone()];
    child.upper_negative = vec![unrelated_recipient_negative.clone()];
    let child_surface =
        EffectiveSurface::from_cards(std::slice::from_ref(&child), &recipient).unwrap();
    let denied_target = fs_target(owner, fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]));

    assert!(!parent_surface.authorize(&denied_target).unwrap());
    assert!(child_surface.authorize(&denied_target).unwrap());

    assert_matches!(
        parent_delegation_surface.validate_attenuation(
            std::slice::from_ref(&child_grant),
            std::slice::from_ref(&unrelated_recipient_negative),
            &[],
            &[],
        ),
        Err(CardAlgebraError::LowerDenialNotKept { .. })
    );
    assert_matches!(
        parent_delegation_surface.validate_attenuation(
            &[],
            std::slice::from_ref(&inherited_negative),
            std::slice::from_ref(&child_grant),
            std::slice::from_ref(&unrelated_recipient_negative),
        ),
        Err(CardAlgebraError::UpperDenialNotKept { .. })
    );
}

#[test]
fn attenuation_keeps_inherited_denials_scoped_to_the_parent_recipient() {
    let holder = "acme/shop/prod/cart/agent";
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let child_recipient = "acme/shop/prod/cart/child";
    let parent_grant = fs(
        owner,
        "*",
        fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
    );
    let child_grant = fs(
        owner,
        child_recipient,
        fs_path(vec![fs_lit("data"), fs_lit("public.txt")]),
    );
    let inherited_negative = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]),
    );
    let mut parent = card(vec![parent_grant], Vec::new());
    parent.lower_negative = vec![inherited_negative.clone()];
    parent.upper_negative = vec![inherited_negative.clone()];
    let parent_surface = DelegationSurface::from_cards(std::slice::from_ref(&parent));

    let lower_result = parent_surface.validate_attenuation(
        std::slice::from_ref(&child_grant),
        std::slice::from_ref(&inherited_negative),
        &[],
        std::slice::from_ref(&inherited_negative),
    );
    let upper_result = parent_surface.validate_attenuation(
        &[],
        std::slice::from_ref(&inherited_negative),
        std::slice::from_ref(&child_grant),
        std::slice::from_ref(&inherited_negative),
    );

    assert!(
        lower_result.is_ok() && upper_result.is_ok(),
        "lower: {lower_result:?}, upper: {upper_result:?}"
    );
}

#[test]
fn attenuation_rejects_narrowing_an_inherited_upper_denial_recipient() {
    let holder = "acme/shop/prod/cart/agent";
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let parent_grant = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
    );
    let inherited_negative = fs(
        owner,
        "*",
        fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]),
    );
    let narrowed_negative = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]),
    );
    let mut parent = card(Vec::new(), vec![parent_grant.clone()]);
    parent.upper_negative = vec![inherited_negative];
    let parent_surface = DelegationSurface::from_cards(std::slice::from_ref(&parent));

    assert_matches!(
        parent_surface.validate_attenuation(
            &[],
            &[],
            std::slice::from_ref(&parent_grant),
            std::slice::from_ref(&narrowed_negative),
        ),
        Err(CardAlgebraError::UpperDenialNotKept { .. })
    );
}

#[test]
fn attenuation_rejects_omitting_selected_parent_denials_for_other_recipients() {
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let other_recipient = "acme/shop/prod/cart/other";
    let parent_grant = fs(
        owner,
        "*",
        fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
    );
    let inherited_negative = fs(
        owner,
        other_recipient,
        fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]),
    );
    let mut parent = card(vec![parent_grant.clone()], Vec::new());
    parent.lower_negative = vec![inherited_negative];
    let parent_surface = DelegationSurface::from_cards(std::slice::from_ref(&parent));

    assert_matches!(
        parent_surface.validate_attenuation(std::slice::from_ref(&parent_grant), &[], &[], &[],),
        Err(CardAlgebraError::LowerDenialNotKept { .. })
    );
}

#[test]
fn attenuation_rejects_upper_denial_scoped_away_from_lower_recipient() {
    let holder = "acme/shop/prod/cart/agent";
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let lower_recipient = "acme/shop/prod/cart/child";
    let unrelated_upper_recipient = "acme/shop/prod/cart/other";
    let parent_grant = fs(
        owner,
        "*",
        fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
    );
    let inherited_negative = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]),
    );
    let mut parent = card(vec![parent_grant], Vec::new());
    parent.upper_negative = vec![inherited_negative];
    let parent_surface = DelegationSurface::from_cards(std::slice::from_ref(&parent));
    let parent_effective_surface = EffectiveSurface::from_cards(
        std::slice::from_ref(&parent),
        &RecipientPattern::parse(holder).unwrap(),
    )
    .unwrap();

    let child_lower = fs(
        owner,
        lower_recipient,
        fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
    );
    let child_upper = fs(
        owner,
        unrelated_upper_recipient,
        fs_path(vec![fs_lit("data"), fs_lit("public.txt")]),
    );
    let child_negative = fs(
        owner,
        unrelated_upper_recipient,
        fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]),
    );
    let mut child = card(vec![child_lower.clone()], vec![child_upper.clone()]);
    child.upper_negative = vec![child_negative.clone()];
    let child_surface = EffectiveSurface::from_cards(
        std::slice::from_ref(&child),
        &RecipientPattern::parse(lower_recipient).unwrap(),
    )
    .unwrap();
    let secret = fs_target(owner, fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]));

    assert!(!parent_effective_surface.authorize(&secret).unwrap());
    assert!(child_surface.authorize(&secret).unwrap());
    assert_matches!(
        parent_surface.validate_attenuation(
            std::slice::from_ref(&child_lower),
            &[],
            std::slice::from_ref(&child_upper),
            std::slice::from_ref(&child_negative),
        ),
        Err(CardAlgebraError::UpperDenialNotKept { .. })
    );
}

#[test]
fn attenuation_accepts_retained_negative_only_ceiling_without_lower_grants() {
    let holder = "acme/shop/prod/cart/agent";
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let inherited_negative = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]),
    );
    let retained_negative = fs(
        owner,
        "*",
        fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]),
    );
    let mut parent = card(Vec::new(), Vec::new());
    parent.upper_negative = vec![inherited_negative];
    let parent_id = parent.card_id;
    let parent_surface = DelegationSurface::from_cards(std::slice::from_ref(&parent));

    let witness = parent_surface
        .validate_attenuation(&[], &[], &[], std::slice::from_ref(&retained_negative))
        .unwrap();

    assert_eq!(witness, vec![parent_id]);
}

#[test]
fn attenuation_rejects_negative_only_child_ceiling_that_drops_parent_positive_ceiling() {
    let holder = "acme/shop/prod/cart/agent";
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let recipient = RecipientPattern::parse(holder).unwrap();
    let parent_upper = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
    );
    let deny_parent_upper = fs(owner, holder, FilesystemResourcePattern::any());
    let network_grant = network(holder, NetworkResourcePattern::Any);
    let network_target = network_grant.to_target();
    let parent = card(Vec::new(), vec![parent_upper]);
    let parent_surface = DelegationSurface::from_cards(std::slice::from_ref(&parent));
    let companion = card(vec![network_grant], Vec::new());
    let parent_effective_surface =
        EffectiveSurface::from_cards(&[parent, companion.clone()], &recipient).unwrap();
    let mut child_ceiling = card(Vec::new(), Vec::new());
    child_ceiling.upper_negative = vec![deny_parent_upper.clone()];
    let child_effective_surface =
        EffectiveSurface::from_cards(&[child_ceiling, companion], &recipient).unwrap();

    assert!(!parent_effective_surface.authorize(&network_target).unwrap());
    assert!(child_effective_surface.authorize(&network_target).unwrap());

    assert_matches!(
        parent_surface.validate_attenuation(
            &[],
            &[],
            &[],
            std::slice::from_ref(&deny_parent_upper),
        ),
        Err(CardAlgebraError::UpperCeilingNotKept { .. })
    );
}

#[test]
fn attenuation_requires_retaining_positive_ceiling_even_when_negative_denies_it() {
    let holder = "acme/shop/prod/cart/agent";
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let parent_grant = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
    );
    let child_grant = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("public.txt")]),
    );
    let deny_everything = fs(owner, holder, FilesystemResourcePattern::any());
    let parent = card(vec![parent_grant.clone()], vec![parent_grant.clone()]);
    let parent_id = parent.card_id;
    let parent_surface = DelegationSurface::from_cards(std::slice::from_ref(&parent));

    assert_matches!(
        parent_surface.validate_attenuation(
            std::slice::from_ref(&child_grant),
            &[],
            &[],
            std::slice::from_ref(&deny_everything),
        ),
        Err(CardAlgebraError::UpperCeilingNotKept { .. })
    );

    let witness = parent_surface
        .validate_attenuation(
            std::slice::from_ref(&child_grant),
            &[],
            std::slice::from_ref(&parent_grant),
            std::slice::from_ref(&deny_everything),
        )
        .unwrap();

    assert_eq!(witness, vec![parent_id]);
}

#[test]
fn attenuation_accepts_identical_fully_denied_parent_ceiling() {
    let holder = "acme/shop/prod/cart/agent";
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let retained_positive = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
    );
    let mut parent = card(Vec::new(), vec![retained_positive.clone()]);
    parent.upper_negative = vec![retained_positive.clone()];
    let parent_id = parent.card_id;
    let parent_surface = DelegationSurface::from_cards(std::slice::from_ref(&parent));

    let witness = parent_surface
        .validate_attenuation(
            &[],
            &[],
            std::slice::from_ref(&retained_positive),
            std::slice::from_ref(&retained_positive),
        )
        .unwrap();

    assert_eq!(witness, vec![parent_id]);
}

#[test]
fn attenuation_accepts_identical_fully_denied_parent_lower_bound() {
    let holder = "acme/shop/prod/cart/agent";
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let retained_positive = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
    );
    let mut parent = card(vec![retained_positive.clone()], Vec::new());
    parent.lower_negative = vec![retained_positive.clone()];
    let parent_id = parent.card_id;
    let parent_surface = DelegationSurface::from_cards(std::slice::from_ref(&parent));

    let witness = parent_surface
        .validate_attenuation(
            std::slice::from_ref(&retained_positive),
            std::slice::from_ref(&retained_positive),
            &[],
            &[],
        )
        .unwrap();

    assert_eq!(witness, vec![parent_id]);
}

#[test]
fn attenuation_accepts_fully_denied_ceiling_against_implicit_and_explicit_top() {
    macro_rules! grant {
        ($variant:ident, $owner:expr, $resource:expr) => {
            PermissionPattern::$variant(ClassPermissionPattern {
                verb: None,
                owner: $owner,
                recipient: RecipientPattern::Any,
                resource: $resource,
            })
        };
    }

    let universal = vec![
        grant!(
            Filesystem,
            FilesystemOwnerPattern::Agent(AgentOwnerPattern::AnyAgents),
            FilesystemResourcePattern::any()
        ),
        grant!(Network, EmptyOwnerPattern, NetworkResourcePattern::Any),
        grant!(Env, AgentOwnerPattern::AnyAgents, EnvResourcePattern::Any),
        grant!(
            Oplog,
            AgentOwnerPattern::AnyAgents,
            OplogResourcePattern::Any
        ),
        grant!(
            Config,
            AgentOwnerPattern::AnyAgents,
            ConfigResourcePattern::Any
        ),
        grant!(
            Secret,
            EnvironmentOwnerPattern::AnyEnvironments,
            SecretResourcePattern::Any
        ),
        grant!(
            Agent,
            AgentOwnerPattern::AnyAgents,
            AgentResourcePattern::Any
        ),
        grant!(Tool, ToolOwnerPattern::AnyTools, ToolResourcePattern::any()),
        grant!(
            Kv,
            EnvironmentOwnerPattern::AnyEnvironments,
            KvResourcePattern::any()
        ),
        grant!(
            Blob,
            EnvironmentOwnerPattern::AnyEnvironments,
            BlobResourcePattern::any()
        ),
        grant!(
            Rdbms,
            EnvironmentOwnerPattern::AnyEnvironments,
            RdbmsResourcePattern::any()
        ),
        grant!(Card, AccountOwnerPattern::Any, CardResourcePattern::Any),
        grant!(System, EmptyOwnerPattern, SystemResourcePattern),
        grant!(Plan, EmptyOwnerPattern, PlanResourcePattern::Any),
        grant!(Account, AccountOwnerPattern::Any, AccountResourcePattern),
        grant!(
            AccountUsage,
            AccountOwnerPattern::Any,
            AccountUsageResourcePattern
        ),
        grant!(
            AccountToken,
            AccountOwnerPattern::Any,
            AccountTokenResourcePattern::Any
        ),
        grant!(
            AccountPlugin,
            AccountOwnerPattern::Any,
            AccountPluginResourcePattern::Any
        ),
        grant!(
            AccountToolRelease,
            AccountOwnerPattern::Any,
            AccountToolReleaseResourcePattern::Any
        ),
        grant!(
            Application,
            ApplicationOwnerPattern::AnyApplications,
            ApplicationResourcePattern
        ),
        grant!(
            Environment,
            EnvironmentOwnerPattern::AnyEnvironments,
            EnvironmentResourcePattern::Any
        ),
        grant!(
            EnvironmentPluginGrant,
            EnvironmentOwnerPattern::AnyEnvironments,
            EnvironmentPluginGrantResourcePattern::Any
        ),
        grant!(
            EnvironmentToolGrant,
            EnvironmentOwnerPattern::AnyEnvironments,
            EnvironmentToolGrantResourcePattern::Any
        ),
        grant!(
            EnvironmentDomainRegistration,
            EnvironmentOwnerPattern::AnyEnvironments,
            EnvironmentDomainRegistrationResourcePattern::Any
        ),
        grant!(
            EnvironmentSecurityScheme,
            EnvironmentOwnerPattern::AnyEnvironments,
            EnvironmentSecuritySchemeResourcePattern::Any
        ),
        grant!(
            EnvironmentHttpApiDeployment,
            EnvironmentOwnerPattern::AnyEnvironments,
            EnvironmentHttpApiDeploymentResourcePattern::Any
        ),
        grant!(
            EnvironmentMcpDeployment,
            EnvironmentOwnerPattern::AnyEnvironments,
            EnvironmentMcpDeploymentResourcePattern::Any
        ),
        grant!(
            EnvironmentAgentSecret,
            EnvironmentOwnerPattern::AnyEnvironments,
            EnvironmentAgentSecretResourcePattern::Any
        ),
        grant!(
            EnvironmentSharedConfig,
            EnvironmentOwnerPattern::AnyEnvironments,
            EnvironmentSharedConfigResourcePattern::Any
        ),
        grant!(
            EnvironmentResourceDefinition,
            EnvironmentOwnerPattern::AnyEnvironments,
            EnvironmentResourceDefinitionResourcePattern::Any
        ),
        grant!(
            EnvironmentRetryPolicy,
            EnvironmentOwnerPattern::AnyEnvironments,
            EnvironmentRetryPolicyResourcePattern::Any
        ),
        grant!(
            Component,
            ComponentOwnerPattern::AnyComponents,
            ComponentResourcePattern::Any
        ),
        grant!(
            AccountOauth2Identity,
            AccountOwnerPattern::Any,
            AccountOauth2IdentityResourcePattern::Any
        ),
        grant!(
            EnvironmentInitialFiles,
            ComponentOwnerPattern::AnyComponents,
            EnvironmentInitialFilesResourcePattern::any()
        ),
        grant!(
            EnvironmentKvBucket,
            EnvironmentOwnerPattern::AnyEnvironments,
            EnvironmentKvBucketResourcePattern::Any
        ),
        grant!(
            EnvironmentBlobBucket,
            EnvironmentOwnerPattern::AnyEnvironments,
            EnvironmentBlobBucketResourcePattern::Any
        ),
        grant!(
            AccountPermissionShare,
            AccountOwnerPattern::Any,
            AccountPermissionShareResourcePattern::Any
        ),
    ];
    assert_eq!(universal.len(), 37);

    let implicit_top = card(Vec::new(), Vec::new());
    let implicit_top_surface = DelegationSurface::from_cards(std::slice::from_ref(&implicit_top));
    assert!(
        implicit_top_surface
            .validate_attenuation(&[], &[], &[], &universal)
            .is_ok(),
        "the implicit top representation accepts the same empty child ceiling"
    );

    let explicit_top = card(Vec::new(), universal.clone());
    let surface = DelegationSurface::from_cards(std::slice::from_ref(&explicit_top));

    let result = surface.validate_attenuation(&[], &[], &universal, &universal);

    assert!(
        result.is_ok(),
        "a retained child ceiling denying every permission is a subset of an explicit top ceiling: {result:?}"
    );
}

#[test]
fn attenuation_accepts_exactly_retained_negative_only_ceiling() {
    let holder = "acme/shop/prod/cart/agent";
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let inherited_negative = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]),
    );
    let mut parent = card(Vec::new(), Vec::new());
    parent.upper_negative = vec![inherited_negative.clone()];
    let parent_id = parent.card_id;
    let parent_surface = DelegationSurface::from_cards(std::slice::from_ref(&parent));

    let witness = parent_surface
        .validate_attenuation(&[], &[], &[], std::slice::from_ref(&inherited_negative))
        .unwrap();

    assert_eq!(witness, vec![parent_id]);
}

#[test]
fn attenuation_rejects_negative_only_ceiling_retained_for_another_recipient() {
    let holder = "acme/shop/prod/cart/agent";
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let other_recipient = "acme/shop/prod/cart/other";
    let inherited_negative = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]),
    );
    let mismatched_negative = fs(
        owner,
        other_recipient,
        fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]),
    );
    let lower_grant = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]),
    );

    let mut parent_ceiling = card(Vec::new(), Vec::new());
    parent_ceiling.upper_negative = vec![inherited_negative];
    let companion = card(vec![lower_grant], Vec::new());
    let recipient = RecipientPattern::parse(holder).unwrap();
    let parent_surface =
        EffectiveSurface::from_cards(&[parent_ceiling.clone(), companion.clone()], &recipient)
            .unwrap();

    let mut child_ceiling = card(Vec::new(), Vec::new());
    child_ceiling.upper_negative = vec![mismatched_negative.clone()];
    let child_surface =
        EffectiveSurface::from_cards(&[child_ceiling, companion], &recipient).unwrap();
    let secret = fs_target(owner, fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]));

    assert!(!parent_surface.authorize(&secret).unwrap());
    assert!(child_surface.authorize(&secret).unwrap());

    let parent_ceiling_surface =
        DelegationSurface::from_cards(std::slice::from_ref(&parent_ceiling));
    assert_matches!(
        parent_ceiling_surface.validate_attenuation(
            &[],
            &[],
            &[],
            std::slice::from_ref(&mismatched_negative),
        ),
        Err(CardAlgebraError::UpperDenialNotKept { .. })
    );
}

#[test]
fn wallet_derivation_parent_selection_chooses_highest_qualifying_card_id() {
    let holder = "acme/shop/prod/cart/agent";
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let parent_grant = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
    );
    let child_grant = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("public.txt")]),
    );
    let lower_id = CardId(Uuid::from_u128(1));
    let higher_id = CardId(Uuid::from_u128(2));
    let mut lower = card(vec![parent_grant.clone()], Vec::new());
    lower.card_id = lower_id;
    let mut higher = card(vec![parent_grant], Vec::new());
    higher.card_id = higher_id;

    for cards in [
        vec![lower.clone(), higher.clone()],
        vec![higher.clone(), lower.clone()],
    ] {
        assert_eq!(
            DelegationSurface::from_cards(&cards)
                .select_wallet_derivation_parent(std::slice::from_ref(&child_grant), &[], &[], &[],)
                .unwrap(),
            WalletDerivationParent::Single(higher_id)
        );
    }
}

#[test]
fn wallet_derivation_parent_selection_detects_multi_source_lower_union() {
    let holder = "acme/shop/prod/cart/agent";
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let first_grant = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("first.txt")]),
    );
    let second_grant = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("second.txt")]),
    );
    let parents = [
        card(vec![first_grant.clone()], Vec::new()),
        card(vec![second_grant.clone()], Vec::new()),
    ];

    assert_eq!(
        DelegationSurface::from_cards(&parents)
            .select_wallet_derivation_parent(&[first_grant, second_grant], &[], &[], &[],)
            .unwrap(),
        WalletDerivationParent::MultipleRequired
    );
}

#[test]
fn wallet_derivation_parent_selection_rejects_empty_wallet() {
    assert_eq!(
        DelegationSurface::default()
            .select_wallet_derivation_parent(&[], &[], &[], &[])
            .unwrap(),
        WalletDerivationParent::NotPermitted
    );
}

#[test]
fn wallet_derivation_parent_selection_preserves_combined_attenuation_failure() {
    let holder = "acme/shop/prod/cart/agent";
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let available_grant = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("available.txt")]),
    );
    let unavailable_grant = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("unavailable.txt")]),
    );
    let surface = DelegationSurface::from_cards(&[card(vec![available_grant], Vec::new())]);

    assert_matches!(
        surface.select_wallet_derivation_parent(
            std::slice::from_ref(&unavailable_grant),
            &[],
            &[],
            &[],
        ),
        Err(CardAlgebraError::LowerBoundTooBroad { grant }) if *grant == unavailable_grant
    );
}

fn data_grant(segments: &[&str]) -> PermissionPattern {
    let holder = "acme/shop/prod/cart/agent";
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let mut path: Vec<_> = segments.iter().map(|segment| fs_lit(segment)).collect();
    path.push(FilesystemPathSegmentPattern::GlobStar);
    fs(owner, holder, fs_path(path))
}

#[test]
fn attenuation_failures_name_what_the_child_drops_from_the_parent() {
    let all_data = data_grant(&["data"]);
    let public = data_grant(&["data", "public"]);
    let secret = data_grant(&["data", "secret"]);
    let mut parent = card(vec![all_data.clone()], vec![all_data.clone()]);
    parent.lower_negative = vec![secret.clone()];
    parent.upper_negative = vec![secret.clone()];
    let surface = DelegationSurface::from_cards(std::slice::from_ref(&parent));
    let keep = std::slice::from_ref(&secret);

    assert_matches!(
        surface.validate_attenuation(std::slice::from_ref(&public), &[], std::slice::from_ref(&public), keep),
        Err(CardAlgebraError::LowerDenialNotKept { grant, denial })
            if *grant == public && *denial == secret
    );
    assert_matches!(
        surface.validate_attenuation(std::slice::from_ref(&public), keep, std::slice::from_ref(&public), &[]),
        Err(CardAlgebraError::UpperDenialNotKept { denial }) if *denial == secret
    );
    assert_matches!(
        surface.validate_attenuation(std::slice::from_ref(&public), keep, &[], keep),
        Err(CardAlgebraError::UpperCeilingNotKept { ceiling }) if *ceiling == all_data
    );
    let other_recipient = fs(
        "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002",
        "acme/shop/prod/cart/other",
        fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
    );
    assert_matches!(
        surface.validate_attenuation(
            std::slice::from_ref(&public),
            keep,
            std::slice::from_ref(&other_recipient),
            keep
        ),
        Err(CardAlgebraError::UpperCeilingNotKept { ceiling }) if *ceiling == all_data
    );
    let outside = data_grant(&["other"]);
    assert_matches!(
        surface.validate_attenuation(
            std::slice::from_ref(&public),
            keep,
            &[public.clone(), outside.clone()],
            keep
        ),
        Err(CardAlgebraError::UpperBoundTooBroad { grant }) if *grant == outside
    );
    assert_matches!(
        surface.validate_attenuation(std::slice::from_ref(&outside), keep, std::slice::from_ref(&public), keep),
        Err(CardAlgebraError::LowerBoundTooBroad { grant }) if *grant == outside
    );
    assert!(
        surface
            .validate_attenuation(
                std::slice::from_ref(&public),
                keep,
                std::slice::from_ref(&public),
                keep
            )
            .is_ok()
    );

    let rendered_secret = secret.render().unwrap();
    let upper_denial = CardAlgebraError::UpperDenialNotKept {
        denial: Box::new(secret.clone()),
    };
    assert_eq!(
        upper_denial.to_string(),
        format!("the child card must keep the parent's upper-bound denial `{rendered_secret}`")
    );
    assert_eq!(
        upper_denial.wallet_derivation_message(),
        format!(
            "the child card must keep the parent's upper-bound denial `{rendered_secret}`; derive-from-wallet takes complete bounds, so restate this denial in the upper-negative grants of the request"
        )
    );
    let ceiling = CardAlgebraError::UpperCeilingNotKept {
        ceiling: Box::new(all_data.clone()),
    };
    assert_eq!(
        ceiling.to_string(),
        format!(
            "the parent card has the upper-bound ceiling `{}`, which the child card does not keep; an empty upper-positive list means no ceiling",
            all_data.render().unwrap()
        )
    );
    assert!(ceiling.wallet_derivation_message().ends_with(
        "restate this ceiling or a narrower one in the upper-positive grants of the request"
    ));
    let lower_denial = CardAlgebraError::LowerDenialNotKept {
        grant: Box::new(public.clone()),
        denial: Box::new(secret.clone()),
    };
    assert!(
        lower_denial
            .to_string()
            .contains(&format!("lower-bound denial `{rendered_secret}`"))
    );
    assert!(
        lower_denial
            .wallet_derivation_message()
            .ends_with("restate this denial in the lower-negative grants of the request")
    );
    let not_granted = CardAlgebraError::LowerBoundTooBroad {
        grant: Box::new(outside.clone()),
    };
    assert_eq!(
        not_granted.wallet_derivation_message(),
        not_granted.to_string()
    );
}

/// A wallet card that grants everything under `/data` and denies `/data/<denied>` in its upper
/// bound.
fn wallet_card_denying(card_id: u128, denied: &str) -> Card {
    let mut wallet_card = card(vec![data_grant(&["data"])], Vec::new());
    wallet_card.card_id = CardId(Uuid::from_u128(card_id));
    wallet_card.upper_negative = vec![data_grant(&["data", denied])];
    wallet_card
}

#[test]
fn wallet_derivation_parent_selection_reports_the_only_card_reason() {
    let surface = DelegationSurface::from_cards(&[wallet_card_denying(1, "secret")]);

    assert_matches!(
        surface.select_wallet_derivation_parent(&[data_grant(&["data"])], &[], &[], &[]),
        Err(CardAlgebraError::UpperDenialNotKept { denial })
            if *denial == data_grant(&["data", "secret"])
    );
}

#[test]
fn wallet_derivation_parent_selection_lists_the_reason_of_every_card() {
    let request = [data_grant(&["data"])];
    let cards = [
        wallet_card_denying(2, "private"),
        wallet_card_denying(1, "secret"),
    ];
    let surface = DelegationSurface::from_cards(&cards);

    let error = surface
        .select_wallet_derivation_parent(&request, &[], &[], &[])
        .unwrap_err();
    let CardAlgebraError::NoWalletCardFits {
        combined,
        cards: failures,
    } = &error
    else {
        panic!("expected a failure per wallet card, got {error:?}");
    };
    assert_matches!(**combined, CardAlgebraError::UpperDenialNotKept { .. });
    assert_eq!(
        failures
            .iter()
            .map(|failure| failure.card_id)
            .collect::<Vec<_>>(),
        vec![CardId(Uuid::from_u128(1)), CardId(Uuid::from_u128(2))]
    );
    let message = error.to_string();
    let first = format!(
        "card {}: the child card must keep the parent's upper-bound denial `{}`",
        Uuid::from_u128(1),
        data_grant(&["data", "secret"]).render().unwrap()
    );
    let second = format!(
        "card {}: the child card must keep the parent's upper-bound denial `{}`",
        Uuid::from_u128(2),
        data_grant(&["data", "private"]).render().unwrap()
    );
    assert_eq!(
        message,
        format!(
            "no wallet card permits the requested derivation: across the whole wallet, {combined}; {first}; {second}"
        )
    );

    let many: Vec<_> = (1..=5)
        .map(|card_id| wallet_card_denying(card_id, &format!("denied-{card_id}")))
        .collect();
    let message = DelegationSurface::from_cards(&many)
        .select_wallet_derivation_parent(&request, &[], &[], &[])
        .unwrap_err()
        .to_string();
    assert!(message.contains(&format!("card {}:", Uuid::from_u128(3))));
    assert!(!message.contains(&format!("card {}:", Uuid::from_u128(4))));
    assert!(message.ends_with("; +2 more"), "{message}");
}

/// A wallet card that grants `/data/<granted>` and, if given, denies `/data/<granted>/<denied>` in
/// its upper bound.
fn wallet_card_granting(card_id: u128, granted: &str, denied: Option<&str>) -> Card {
    let mut wallet_card = card(vec![data_grant(&["data", granted])], Vec::new());
    wallet_card.card_id = CardId(Uuid::from_u128(card_id));
    wallet_card.upper_negative = denied
        .map(|denied| vec![data_grant(&["data", granted, denied])])
        .unwrap_or_default();
    wallet_card
}

#[test]
fn wallet_derivation_message_leads_with_the_whole_wallet_reason() {
    let surface = DelegationSurface::from_cards(&[
        wallet_card_granting(1, "a", None),
        wallet_card_granting(2, "b", Some("secret")),
    ]);
    let request = [data_grant(&["data", "a"]), data_grant(&["data", "b"])];

    let error = surface
        .select_wallet_derivation_parent(&request, &[], &[], &[])
        .unwrap_err();
    let denial = data_grant(&["data", "b", "secret"]).render().unwrap();
    let message = error.wallet_derivation_message();
    assert!(
        message.starts_with(&format!(
            "no wallet card permits the requested derivation: across the whole wallet, the child card must keep the parent's upper-bound denial `{denial}`; card {}: no parent card grants",
            Uuid::from_u128(1)
        )),
        "{message}"
    );
    assert!(
        message.ends_with("restate this denial in the upper-negative grants of the request"),
        "{message}"
    );

    assert_eq!(
        surface.select_wallet_derivation_parent(
            &request,
            &[],
            &[],
            &[data_grant(&["data", "b", "secret"])]
        ),
        Ok(WalletDerivationParent::MultipleRequired)
    );
}

#[test]
fn wallet_derivation_message_has_no_restate_hint_when_no_card_grants_the_request() {
    let surface = DelegationSurface::from_cards(&[
        wallet_card_granting(1, "a", Some("secret")),
        wallet_card_granting(2, "b", None),
    ]);

    let error = surface
        .select_wallet_derivation_parent(&[data_grant(&["data", "c"])], &[], &[], &[])
        .unwrap_err();
    assert_matches!(&error, CardAlgebraError::NoWalletCardFits { .. });
    assert_eq!(error.wallet_derivation_message(), error.to_string());
}

#[test]
fn wallet_derivation_parent_selection_keeps_choosing_a_card_whose_bounds_the_request_restates() {
    let cards = [
        wallet_card_denying(1, "secret"),
        wallet_card_denying(2, "private"),
    ];
    let surface = DelegationSurface::from_cards(&cards);

    assert_eq!(
        surface
            .select_wallet_derivation_parent(
                &[data_grant(&["data"])],
                &[],
                &[],
                &[data_grant(&["data", "secret"])],
            )
            .unwrap(),
        WalletDerivationParent::Single(CardId(Uuid::from_u128(1)))
    );
    assert_eq!(
        surface
            .select_wallet_derivation_parent(
                &[data_grant(&["data"])],
                &[],
                &[],
                &[
                    data_grant(&["data", "secret"]),
                    data_grant(&["data", "private"])
                ],
            )
            .unwrap(),
        WalletDerivationParent::Single(CardId(Uuid::from_u128(2)))
    );
}

#[test]
fn wallet_derivation_parent_selection_applies_upper_intersection_after_lower_union() {
    let holder = "acme/shop/prod/cart/agent";
    let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
    let first_lower = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("first.txt")]),
    );
    let second_lower = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("second.txt")]),
    );
    let broad_upper = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
    );
    let narrow_upper = fs(
        owner,
        holder,
        fs_path(vec![fs_lit("data"), fs_lit("public.txt")]),
    );
    let parents = [
        card(vec![first_lower.clone()], vec![broad_upper.clone()]),
        card(vec![second_lower.clone()], vec![narrow_upper]),
    ];

    assert_matches!(
        DelegationSurface::from_cards(&parents).select_wallet_derivation_parent(
            &[first_lower, second_lower],
            &[],
            std::slice::from_ref(&broad_upper),
            &[],
        ),
        Err(CardAlgebraError::NoWalletCardFits { combined, .. })
            if matches!(*combined, CardAlgebraError::UpperBoundTooBroad { .. })
    );
}

#[test]
fn shared_config_wildcards_keep_the_rest_of_the_path() {
    let grant = |path: &str| {
        parse_permission(&format!(
            "environment.shared-config(acme/shop/prod) @ * : view : {path}"
        ))
        .unwrap()
    };

    for (pattern, covered, not_covered) in [
        (
            "team.*",
            vec!["team.a", "team.*"],
            vec!["team", "team.a.b", "other.a", "team.**"],
        ),
        (
            "team.**",
            vec!["team", "team.a", "team.a.b", "team.*.b", "team.**"],
            vec!["other", "other.team", "**"],
        ),
        (
            "**.limit",
            vec!["limit", "team.limit", "team.a.limit"],
            vec!["team", "limit.a", "team.*", "**"],
        ),
        (
            "team.**.limit",
            vec!["team.limit", "team.a.b.limit"],
            vec!["team.a", "other.limit"],
        ),
        ("**", vec!["team", "team.a.b", "**"], vec![]),
    ] {
        for path in covered {
            assert!(
                grant(pattern).subsumes(&grant(path)),
                "{pattern} covers {path}"
            );
            assert!(
                grant(pattern).subsumes_target(&grant(path).to_target()),
                "{pattern} covers {path}"
            );
        }
        for path in not_covered {
            assert!(
                !grant(pattern).subsumes(&grant(path)),
                "{pattern} does not cover {path}"
            );
            assert!(
                !grant(pattern).subsumes_target(&grant(path).to_target()),
                "{pattern} does not cover {path}"
            );
        }
    }
}

#[test]
fn rdbms_unanalyzed_requires_explicit_scoped_authority() {
    let grant = |verb: &str, resource: &str| {
        parse_permission(&format!("rdbms(acme/shop/prod) @ * : {verb} : {resource}")).unwrap()
    };
    let requested = grant("unanalyzed", "database(orders)");
    let target = requested.to_target();
    let table = grant("mutate", "orders.public.jobs");
    let explicit = grant("unanalyzed", "database(orders)");
    let all_databases = grant("unanalyzed", "database(*)");
    assert!(explicit.subsumes_target(&target));
    assert!(all_databases.subsumes(&requested));
    assert!(!explicit.subsumes(&grant("unanalyzed", "database(other)")));
    assert!(!explicit.subsumes_target(&table.to_target()));
    for wildcard in [grant("*", "*.*.*"), grant("*", "orders.*.*")] {
        assert!(!wildcard.subsumes(&requested));
        assert!(!wildcard.subsumes_target(&target));
        assert!(!wildcard.to_target().subsumes(&target));
        assert!(wildcard.subsumes(&table));
    }

    // Even an internally constructed wildcard verb cannot confer the opt-in capability.
    let PermissionPattern::Rdbms(mut wildcard) = explicit.clone() else {
        unreachable!()
    };
    wildcard.verb = None;
    let wildcard = PermissionPattern::Rdbms(wildcard);
    assert!(!wildcard.subsumes(&requested));
    assert!(!wildcard.subsumes_target(&target));
    assert!(!wildcard.to_target().subsumes(&target));

    let holder = RecipientPattern::parse("acme/shop/prod/migrations/Migrator").unwrap();
    let surface = EffectiveSurface::from_grants(&[explicit], &[], &[], &[], &holder).unwrap();
    assert!(surface.authorize(&target).unwrap());
    assert!(!surface.authorize(&table.to_target()).unwrap());
    assert!(
        !surface
            .authorize(&grant("unanalyzed", "database(other)").to_target())
            .unwrap()
    );

    for (verb, resource) in [
        ("*", "database(orders)"),
        ("mutate", "database(orders)"),
        ("unanalyzed", "*.*.*"),
        ("unanalyzed", "database()"),
        ("unanalyzed", "database(ord*)"),
    ] {
        assert!(
            parse_permission(&format!("rdbms(acme/shop/prod) @ * : {verb} : {resource}")).is_err()
        );
    }
}

#[test]
fn negative_grants_override_positive_grants() {
    let public = fs_target(
        "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002",
        fs_path(vec![fs_lit("data"), fs_lit("public.txt")]),
    );
    let secret = fs_target(
        "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002",
        fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]),
    );
    let surface = GrantSurface {
        positive: vec![fs_target(
            "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002",
            fs_path(vec![fs_lit("data"), FilesystemPathSegmentPattern::GlobStar]),
        )],
        negative: vec![fs_target(
            "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002",
            fs_path(vec![fs_lit("data"), fs_lit("secret.txt")]),
        )],
    };

    assert!(surface.allows(&public).unwrap());
    assert!(!surface.allows(&secret).unwrap());
}

#[test]
fn request_authority_covers_the_grants_and_not_the_cards_that_hold_them() {
    let target = |file: &str| {
        fs_target(
            "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002",
            fs_path(vec![fs_lit("data"), fs_lit(file)]),
        )
    };
    let grants = |positive: Vec<PermissionTarget>, negative: Vec<PermissionTarget>| GrantSurface {
        positive,
        negative,
    };
    let base = EffectiveSurface {
        source_card_ids: vec![CardId(Uuid::from_u128(1))],
        lower: vec![
            grants(vec![target("a")], Vec::new()),
            grants(vec![target("c")], Vec::new()),
        ],
        upper: Vec::new(),
    };
    let from_other_cards = EffectiveSurface {
        source_card_ids: vec![CardId(Uuid::from_u128(2))],
        lower: base.lower.iter().rev().cloned().collect(),
        ..base.clone()
    };
    assert_eq!(
        base.request_authority(),
        from_other_cards.request_authority()
    );

    let others = [
        EffectiveSurface {
            lower: vec![grants(vec![target("b")], Vec::new())],
            ..base.clone()
        },
        EffectiveSurface {
            lower: vec![
                grants(vec![target("a")], vec![target("a")]),
                grants(vec![target("c")], Vec::new()),
            ],
            ..base.clone()
        },
        EffectiveSurface {
            lower: vec![
                grants(vec![target("a")], Vec::new()),
                grants(vec![target("c")], vec![target("a")]),
            ],
            ..base.clone()
        },
        EffectiveSurface {
            lower: Vec::new(),
            upper: base.lower.clone(),
            ..base.clone()
        },
    ];
    let digests: HashSet<_> = others
        .iter()
        .chain([&base])
        .map(EffectiveSurface::request_authority)
        .collect();
    assert_eq!(digests.len(), others.len() + 1);
    assert_ne!(
        EffectiveSurface::default().request_authority(),
        RequestAuthority::system()
    );
}

#[test]
fn environment_tool_owner_containment_preserves_declaration_boundaries() {
    let owners = [
        "*/*/*/*",
        "acme/*/*/*",
        "acme/shop/*/*",
        "acme/shop/prod/*",
        "acme/shop/prod/git",
    ]
    .map(|text| ToolOwnerPattern::parse(text).unwrap());
    for (i, broad) in owners.iter().enumerate() {
        for (j, narrow) in owners.iter().enumerate() {
            assert_eq!(broad.subsumes(narrow), i <= j, "{i} -> {j}");
        }
    }
    for other in [
        "other/shop/prod/git",
        "acme/other/prod/git",
        "acme/shop/dev/git",
        "acme/shop/prod/grep",
    ] {
        assert!(!owners[4].subsumes(&ToolOwnerPattern::parse(other).unwrap()));
    }
}

#[test]
fn environment_tool_command_grants_do_not_admit_sibling_declarations_or_view() {
    let grant =
        parse_permission("tool(acme/shop/prod/git) @ acme : invoke : status --cwd=/workspace/**")
            .unwrap();
    let surface = EffectiveSurface::from_grants(
        &[grant],
        &[],
        &[],
        &[],
        &RecipientPattern::parse("acme").unwrap(),
    )
    .unwrap();
    for (owner, verb, resource, allowed) in [
        (
            "acme/shop/prod/git",
            "invoke",
            "status --cwd=/workspace/project",
            true,
        ),
        (
            "acme/shop/prod/git",
            "invoke",
            "status --cwd=/private",
            false,
        ),
        (
            "acme/shop/prod/git",
            "invoke",
            "commit --cwd=/workspace/project",
            false,
        ),
        (
            "acme/shop/prod/grep",
            "invoke",
            "status --cwd=/workspace/project",
            false,
        ),
        (
            "acme/shop/dev/git",
            "invoke",
            "status --cwd=/workspace/project",
            false,
        ),
        ("acme/shop/prod/git", "view", "*", false),
    ] {
        let text = format!("tool({owner}) @ acme : {verb} : {resource}");
        assert_eq!(
            surface
                .authorize(&parse_permission(&text).unwrap().to_target())
                .unwrap(),
            allowed,
            "{text}"
        );
    }
}

#[test]
fn tool_attenuation_checks_both_bounds_and_preserves_denial_direction() {
    let grant = |resource: &str| {
        parse_permission(&format!(
            "tool(acme/shop/prod/git) @ * : invoke : {resource}"
        ))
        .unwrap()
    };
    let broad = grant("status --cwd=/workspace/**");
    let narrow = grant("status --short --cwd=/workspace/project/*");
    let denial = grant("status --include=/private/** --force");
    let stronger_denial = grant("status --include=/private/**");
    let parent = DelegationSurface {
        cards: vec![DelegationCard {
            lower_positive: vec![broad.clone()],
            lower_negative: vec![denial.clone()],
            upper_positive: vec![broad.clone()],
            upper_negative: vec![denial.clone()],
            source_card_id: None,
        }],
    };
    assert!(
        parent
            .validate_attenuation(
                std::slice::from_ref(&narrow),
                std::slice::from_ref(&stronger_denial),
                std::slice::from_ref(&narrow),
                std::slice::from_ref(&stronger_denial),
            )
            .is_ok()
    );
    for upper in [false, true] {
        let mut child = parent.cards[0].clone();
        if upper {
            child.upper_positive = vec![grant("status")];
        } else {
            child.lower_positive = vec![grant("status")];
        }
        assert!(
            parent
                .validate_attenuation(
                    &child.lower_positive,
                    &child.lower_negative,
                    &child.upper_positive,
                    &child.upper_negative
                )
                .is_err()
        );
        let mut child = parent.cards[0].clone();
        if upper {
            child.upper_negative = vec![grant("status --include=/private/a --force")];
        } else {
            child.lower_negative = vec![grant("status --include=/private/a --force")];
        }
        assert!(
            parent
                .validate_attenuation(
                    &child.lower_positive,
                    &child.lower_negative,
                    &child.upper_positive,
                    &child.upper_negative
                )
                .is_err()
        );
    }
}

#[test]
fn tool_effective_surface_uses_definite_allows_and_possible_denials() {
    let grant = |resource: &str| {
        parse_permission(&format!(
            "tool(acme/shop/prod/git) @ * : invoke : {resource}"
        ))
        .unwrap()
    };
    let holder = RecipientPattern::parse("acme/shop/prod/cart/agent").unwrap();
    let mut request = grant("status").to_target();
    let PermissionTarget::Tool(target) = &mut request else {
        unreachable!()
    };
    target.resource = ToolResourcePattern::Request(ToolInvocation {
        command_path: vec![ToolIdentifier("status".into())],
        flags: vec![CanonicalToolFlag {
            name: ToolIdentifier("cwd".into()),
            value: Some(ToolInvocationValue::Opaque),
        }],
        positionals: vec![],
    });
    let surface = |allow: &str, denial: Option<&str>, upper: bool| {
        let denials = denial.map(grant).into_iter().collect::<Vec<_>>();
        EffectiveSurface::from_grants(
            &[grant(allow)],
            if upper { &[] } else { &denials },
            &[],
            if upper { &denials } else { &[] },
            &holder,
        )
        .unwrap()
    };
    assert!(surface("status", None, false).authorize(&request).unwrap());
    assert!(
        !surface("status --cwd=/workspace/**", None, false)
            .authorize(&request)
            .unwrap()
    );
    for upper in [false, true] {
        assert!(
            !surface("status", Some("status --cwd=/private/**"), upper)
                .authorize(&request)
                .unwrap()
        );
        assert!(
            surface("status", Some("commit --cwd=/private/**"), upper)
                .authorize(&request)
                .unwrap()
        );
    }
}

fn network_grant(resource: &str) -> NetworkResourcePattern {
    NetworkResourcePattern::parse_resource(resource).unwrap()
}

fn socket(address: &str) -> NetworkResourcePattern {
    let address: std::net::SocketAddr = address.parse().unwrap();
    NetworkResourcePattern::socket_address(address.ip(), address.port(), false, Vec::new())
}

fn this_host_socket(address: &str) -> NetworkResourcePattern {
    let address: std::net::SocketAddr = address.parse().unwrap();
    NetworkResourcePattern::socket_address(address.ip(), address.port(), true, Vec::new())
}

fn linked_socket(address: &str, this_host: bool, hostnames: &[&str]) -> NetworkResourcePattern {
    let address: std::net::SocketAddr = address.parse().unwrap();
    NetworkResourcePattern::socket_address(
        address.ip(),
        address.port(),
        this_host,
        hostnames.iter().map(|name| name.to_string()).collect(),
    )
}

#[test]
fn bracketed_ipv6_grants_are_canonical_and_ipv4_mapped_grants_are_ipv4() {
    assert_eq!(
        network_grant("[2001:DB8:0::1]:443"),
        NetworkResourcePattern::host_port("2001:db8::1", PortPattern::single(443))
    );
    assert_eq!(
        network_grant("[2001:db8::1]"),
        NetworkResourcePattern::host_port("2001:db8::1", PortPattern::any())
    );
    assert_eq!(
        network_grant("[::ffff:10.0.0.1]:5432"),
        network_grant("10.0.0.1:5432")
    );
    for invalid in [
        "2001:db8::1:443",
        "2001:db8::1",
        "[2001:db8::1]443",
        "[2001:db8::1]:",
        "[2001:db8::1",
        "[10.0.0.1]:80",
        "[*]:80",
        "[fe80::1%eth0]:80",
    ] {
        assert!(
            NetworkResourcePattern::parse_resource(invalid).is_err(),
            "{invalid} must not parse"
        );
    }
    let permission =
        parse_polymorphic_permission("network() @ * : connect : [2001:DB8::1]:443").unwrap();
    assert_eq!(
        permission.render().unwrap(),
        "network() @ * : connect : [2001:db8::1]:443"
    );
}

#[test]
fn wildcard_network_grants_reach_only_public_socket_destinations() {
    let public = ["1.0.0.1:443", "[2606:4700::1111]:443"];
    let internal = [
        "127.0.0.1:443",
        "10.0.0.1:443",
        "169.254.169.254:443",
        "[::1]:443",
        "[fd00::1]:443",
        "[::ffff:10.0.0.1]:443",
        "[64:ff9b::a00:1]:443",
        "0.0.0.0:443",
        "[::]:443",
    ];
    for wildcard in ["*", "*:443", "*:1-65535"] {
        let grant = network_grant(wildcard);
        for destination in public {
            assert!(
                grant.subsumes(&socket(destination)),
                "{wildcard} must reach {destination}"
            );
        }
        for destination in internal {
            assert!(
                !grant.subsumes(&socket(destination)),
                "{wildcard} must not reach {destination}"
            );
        }
    }
    for segment_wildcard in ["*.0.0.1:443", "*.*.*.*"] {
        let grant = network_grant(segment_wildcard);
        assert!(grant.subsumes(&socket("1.0.0.1:443")));
        assert!(!grant.subsumes(&socket("10.0.0.1:443")));
        assert!(!grant.subsumes(&socket("127.0.0.1:443")));
    }
    // A public address of the executor host is internal too.
    assert!(!network_grant("*").subsumes(&this_host_socket("1.2.3.4:6379")));
    assert!(!network_grant("*:6379").subsumes(&this_host_socket("1.2.3.4:6379")));
    assert!(network_grant("1.2.3.4:6379").subsumes(&this_host_socket("1.2.3.4:6379")));
    // Only socket destinations follow D28; HTTP and WebSocket targets keep host matching.
    let PermissionTarget::Network(http) =
        network_target::network_target("127.0.0.1", Some(443)).unwrap()
    else {
        unreachable!()
    };
    assert!(network_grant("*").subsumes(&http.resource));
}

#[test]
fn named_network_grants_reach_internal_socket_destinations() {
    assert!(network_grant("10.0.0.1:443").subsumes(&socket("10.0.0.1:443")));
    assert!(network_grant("10.0.0.1").subsumes(&socket("10.0.0.1:444")));
    assert!(!network_grant("10.0.0.1:443").subsumes(&socket("10.0.0.1:444")));
    assert!(!network_grant("10.0.0.1:443").subsumes(&socket("10.0.0.2:443")));
    assert!(network_grant("10.0.0.1:5432").subsumes(&socket("[::ffff:10.0.0.1]:5432")));
    assert!(network_grant("[2001:db8::1]:443").subsumes(&socket("[2001:db8:0::1]:443")));
    assert!(network_grant("[::1]").subsumes(&socket("[::1]:8080")));
    assert!(!network_grant("127.0.0.1").subsumes(&socket("[::1]:8080")));
    assert!(!network_grant("[::1]").subsumes(&socket("127.0.0.1:8080")));
    assert!(!socket("10.0.0.1:443").subsumes(&socket("10.0.0.1:443")));
}

#[test]
fn wildcard_network_denials_cover_internal_socket_destinations() {
    let holder = RecipientPattern::parse("acme/shop/prod/cart/agent").unwrap();
    let target =
        |address: &str| network_target::socket_target(address.parse().unwrap(), false, Vec::new());
    let surface = |positive: &str, negative: &str| {
        EffectiveSurface::from_grants(
            &[network("*", network_grant(positive))],
            &[network("*", network_grant(negative))],
            &[],
            &[],
            &holder,
        )
        .unwrap()
    };
    assert!(
        surface("10.0.0.1:443", "*:22")
            .authorize(&target("10.0.0.1:443"))
            .unwrap()
    );
    assert!(
        !surface("10.0.0.1:443", "*:443")
            .authorize(&target("10.0.0.1:443"))
            .unwrap()
    );
    assert!(
        !surface("10.0.0.1:443", "*")
            .authorize(&target("10.0.0.1:443"))
            .unwrap()
    );
    assert!(
        !surface("*", "*")
            .authorize(&target("93.184.215.14:443"))
            .unwrap()
    );
    assert!(
        !surface("*", "*:22")
            .authorize(&target("10.0.0.1:443"))
            .unwrap()
    );
    assert!(
        surface("*", "*:22")
            .authorize(&target("93.184.215.14:443"))
            .unwrap()
    );

    let ceiling = |upper: &str| {
        EffectiveSurface::from_grants(
            &[network("*", network_grant("10.0.0.1:443"))],
            &[],
            &[network("*", network_grant(upper))],
            &[],
            &holder,
        )
        .unwrap()
    };
    assert!(
        ceiling("10.0.0.1")
            .authorize(&target("10.0.0.1:443"))
            .unwrap()
    );
    assert!(!ceiling("*").authorize(&target("10.0.0.1:443")).unwrap());

    // A denial of an IPv4 host covers the IPv6 forms that embed it.
    for address in [
        "93.184.215.14:22",
        "[::ffff:93.184.215.14]:22",
        "[64:ff9b::5db8:d70e]:22",
        "[2002:5db8:d70e::1]:22",
        "[::93.184.215.14]:22",
    ] {
        assert!(
            !surface("*", "93.184.215.14")
                .authorize(&target(address))
                .unwrap(),
            "{address} must be denied"
        );
        assert!(
            !surface("*", "93.184.215.14:22")
                .authorize(&target(address))
                .unwrap(),
            "{address} must be denied"
        );
        assert!(
            surface("*", "93.184.215.14:23")
                .authorize(&target(address))
                .unwrap(),
            "{address} must stay allowed on another port"
        );
    }
    assert!(
        surface("*", "93.184.215.15")
            .authorize(&target("[64:ff9b::5db8:d70e]:22"))
            .unwrap()
    );
}

pub(super) fn test_name(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

#[test]
fn linked_hostnames_reach_socket_destinations_under_d28() {
    let linked = |address: &str| linked_socket(address, false, &["db.test"]);
    // An exact hostname grant reaches every address the name was linked to, internal or not.
    for address in ["10.0.0.5:5432", "127.0.0.1:5432", "93.184.215.14:5432"] {
        assert!(
            network_grant("db.test:5432").subsumes(&linked(address)),
            "{address}"
        );
        assert!(
            network_grant("db.test").subsumes(&linked(address)),
            "{address}"
        );
    }
    assert!(!network_grant("db.test:5432").subsumes(&linked("10.0.0.5:5433")));
    assert!(!network_grant("db.test:5432").subsumes(&socket("10.0.0.5:5432")));
    assert!(!network_grant("other.test:5432").subsumes(&linked("10.0.0.5:5432")));
    // A wildcard hostname grant reaches a linked address only when it is public.
    for wildcard in ["*.test:5432", "*", "*:5432"] {
        let grant = network_grant(wildcard);
        assert!(!grant.subsumes(&linked("10.0.0.5:5432")), "{wildcard}");
        assert!(!grant.subsumes(&linked("127.0.0.1:5432")), "{wildcard}");
    }
    assert!(network_grant("*.test:5432").subsumes(&linked("93.184.215.14:5432")));
    assert!(!network_grant("*.test:5432").subsumes(&socket("93.184.215.14:5432")));
    // The address keeps its own rules next to the links.
    assert!(network_grant("10.0.0.5:5432").subsumes(&linked("10.0.0.5:5432")));
    assert!(network_grant("db.test:5432").subsumes(&linked_socket(
        "10.0.0.5:5432",
        false,
        &["a.test", "db.test"]
    )));
    // A public address of this host is like an internal one: an exact hostname linked to it
    // reaches it, a wildcard grant does not.
    let own = linked_socket("93.184.215.14:5432", true, &["db.test"]);
    assert!(network_grant("db.test:5432").subsumes(&own));
    for wildcard in ["*.test:5432", "*", "*:5432"] {
        assert!(!network_grant(wildcard).subsumes(&own), "{wildcard}");
    }
    assert!(!network_grant("other.test:5432").subsumes(&own));
}

#[test]
fn denials_of_a_linked_hostname_cover_the_address() {
    let holder = RecipientPattern::parse("acme/shop/prod/cart/agent").unwrap();
    let surface = |positive: &str, negative: &str| {
        EffectiveSurface::from_grants(
            &[network("*", network_grant(positive))],
            &[network("*", network_grant(negative))],
            &[],
            &[],
            &holder,
        )
        .unwrap()
    };
    let target = |hostnames: Vec<String>| {
        network_target::socket_target("10.0.0.5:5432".parse().unwrap(), false, hostnames)
    };
    let linked = || target(vec!["db.test".to_string()]);
    assert!(
        surface("10.0.0.5:5432", "other.test")
            .authorize(&linked())
            .unwrap()
    );
    assert!(
        !surface("10.0.0.5:5432", "db.test")
            .authorize(&linked())
            .unwrap()
    );
    assert!(
        !surface("10.0.0.5:5432", "*.test:5432")
            .authorize(&linked())
            .unwrap()
    );
    assert!(
        surface("10.0.0.5:5432", "db.test")
            .authorize(&target(Vec::new()))
            .unwrap()
    );
    assert!(
        !surface("db.test:5432", "10.0.0.5")
            .authorize(&linked())
            .unwrap()
    );
}

#[test]
fn a_lookup_matches_grants_of_its_host_whatever_their_ports() {
    let holder = RecipientPattern::parse("acme/shop/prod/cart/agent").unwrap();
    let surface = |positive: &str, negative: Option<&str>| {
        EffectiveSurface::from_grants(
            &[network("*", network_grant(positive))],
            &negative
                .map(|negative| vec![network("*", network_grant(negative))])
                .unwrap_or_default(),
            &[],
            &[],
            &holder,
        )
        .unwrap()
    };
    let lookup = |host: &str| network_target::lookup_target(host).unwrap();
    // A grant that names a port allows the lookup of its host, not of another host.
    for grant in [
        "db.test:5432",
        "db.test:5000-6000",
        "db.test",
        "*.test:5432",
        "*",
    ] {
        assert!(
            surface(grant, None).authorize(&lookup("DB.test.")).unwrap(),
            "{grant}"
        );
    }
    assert!(
        !surface("other.test:5432", None)
            .authorize(&lookup("db.test"))
            .unwrap()
    );
    assert!(
        !surface("*.other:5432", None)
            .authorize(&lookup("db.test"))
            .unwrap()
    );
    // A grant of every host with a port names no host, so it allows no lookup, also as a ceiling.
    for grant in ["*:443", "*:1-65535"] {
        assert!(
            !surface(grant, None)
                .authorize(&lookup("db.internal"))
                .unwrap(),
            "{grant}"
        );
    }
    let ceiling = EffectiveSurface::from_grants(
        &[network("*", network_grant("*"))],
        &[],
        &[network("*", network_grant("*:443"))],
        &[],
        &holder,
    )
    .unwrap();
    assert!(!ceiling.authorize(&lookup("db.internal")).unwrap());
    // The connect is still checked against the port.
    let connect = |port| {
        network_target::socket_target(
            std::net::SocketAddr::new("10.0.0.5".parse().unwrap(), port),
            false,
            vec!["db.test".to_string()],
        )
    };
    assert!(
        surface("db.test:5432", None)
            .authorize(&connect(5432))
            .unwrap()
    );
    assert!(
        !surface("db.test:5432", None)
            .authorize(&connect(5433))
            .unwrap()
    );
    // A denial covers a lookup only when it covers every port of the host.
    assert!(
        !surface("*", Some("db.test"))
            .authorize(&lookup("db.test"))
            .unwrap()
    );
    assert!(
        !surface("*", Some("*.test"))
            .authorize(&lookup("db.test"))
            .unwrap()
    );
    for denial in ["db.test:0-65535", "db.test:1-65535", "*.test:1-65535"] {
        assert!(
            !surface("*", Some(denial))
                .authorize(&lookup("db.test"))
                .unwrap(),
            "{denial}"
        );
    }
    for denial in [
        "db.test:5432",
        "db.test:2-65535",
        "db.test:1-65534",
        "other.test",
        "*.other",
    ] {
        assert!(
            surface("*", Some(denial))
                .authorize(&lookup("db.test"))
                .unwrap(),
            "{denial}"
        );
    }
    // HTTP targets keep their port.
    let PermissionTarget::Network(http) =
        network_target::network_target("db.test", Some(443)).unwrap()
    else {
        unreachable!()
    };
    assert!(!network_grant("db.test:5432").subsumes(&http.resource));
}

#[test]
fn looked_up_names_link_as_grants_name_them() {
    assert_eq!(
        network_target::link_hostname("DB.Test."),
        Some("db.test".to_string())
    );
    for unlinked in ["10.0.0.5", "::1", "[::1]", "", "*.test", "a b"] {
        assert_eq!(network_target::link_hostname(unlinked), None, "{unlinked}");
    }
}

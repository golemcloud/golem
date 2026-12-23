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

use super::subsumption_tests as subsumption;
use super::*;
use crate::base_model::authority::{
    self as v2, AgentTarget, CatalogOperation, Decision, Denial, DesignatedKind, GrantorCard,
    Grantors, Operation, Resource, Target, ToolTarget,
};
use crate::base_model::tool::ToolName;
use crate::base_model::{AgentFingerprint, AgentId};
use crate::model::agent::AgentTypeName;
use crate::model::card::owner::{AgentOwnerLeafPattern, AgentOwnerPattern};
use crate::model::card::recipient::RecipientPattern;
use crate::model::environment::EnvironmentId;
use jiff::Timestamp as JiffTimestamp;
use test_r::core::{DynamicTestRegistration, TestProperties};
use test_r::{add_test, test, test_gen};
use uuid::Uuid;

const OWNER: &str = "acme/shop/prod/cart";

fn agent_id() -> AgentId {
    AgentId::from_parts(7, 1)
}

fn agent_target() -> AgentTarget {
    AgentTarget {
        environment_id: EnvironmentId(Uuid::from_u128(0xe1)),
        agent_type: AgentTypeName("Cart".to_string()),
        agent_id: agent_id(),
        fingerprint: Some(AgentFingerprint(Uuid::from_u128(0xf1))),
    }
}

fn tool_target() -> ToolTarget {
    ToolTarget {
        environment_id: EnvironmentId(Uuid::from_u128(0xe1)),
        tool_name: ToolName::try_from("bash").unwrap(),
    }
}

/// The 1.6 owner of the agent of `agent_target`.
fn agent_owner() -> AgentOwnerPattern {
    AgentOwnerPattern::parse(&format!("{OWNER}/{}", agent_id())).unwrap()
}

fn grant(text: &str) -> PermissionPattern {
    parse_permission(text).unwrap_or_else(|error| panic!("{text}: {error}"))
}

/// A concrete 1.6 check, written as grant text with the agent's own owner.
fn check(class: &str, verb: &str, resource: &str) -> PermissionTarget {
    grant(&format!(
        "{class}({OWNER}/{}) @ acme : {verb} : {resource}",
        agent_id()
    ))
    .to_target()
}

fn holder() -> RecipientPattern {
    RecipientPattern::parse("acme").unwrap()
}

fn surface(lower: &[&str], lower_negative: &[&str], upper: &[&str]) -> EffectiveSurface {
    let parse = |texts: &[&str]| texts.iter().map(|text| grant(text)).collect::<Vec<_>>();
    EffectiveSurface::from_grants(
        &parse(lower),
        &parse(lower_negative),
        &parse(upper),
        &[],
        &holder(),
    )
    .unwrap()
}

fn card_with(lower: &[&str]) -> Card {
    Card {
        card_id: CardId::new(),
        parent_ids: Vec::new(),
        lower_positive: lower.iter().map(|text| grant(text)).collect(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: JiffTimestamp::now(),
        expires_at: None,
        system_card: false,
        managed_by: None,
    }
}

fn single(name: CatalogOperation, resource: Resource) -> Operation {
    Operation::single(name, resource, Target::Agent(agent_target())).unwrap()
}

fn hosted_exec() -> Operation {
    Operation::hosted_exec(agent_target(), tool_target(), "bash".to_string()).unwrap()
}

fn is_allowed(decision: &Decision) -> bool {
    matches!(decision, Decision::Allow(_))
}

/// One 1.6 case that the subsumption tests do not hold as a table: the grants of a surface, the
/// operation that the check belongs to, and today's 1.6 check. These cases add upper bounds,
/// negative grants and oplog ranges to the shared tables below.
struct Case {
    name: &'static str,
    lower: &'static [&'static str],
    lower_negative: &'static [&'static str],
    upper: &'static [&'static str],
    operation: fn() -> Operation,
    check: fn() -> PermissionTarget,
}

fn invoke_increment() -> Operation {
    single(
        CatalogOperation::InvokeAgent,
        Resource::Method("increment".to_string()),
    )
}

fn read_oplog() -> Operation {
    single(CatalogOperation::ReadAgentOplog, Resource::None)
}

fn read_file() -> Operation {
    single(
        CatalogOperation::ReadFile,
        Resource::Path("/data/a.txt".to_string()),
    )
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            name: "invoke_star_allows_a_method",
            lower: &["agent(acme/shop/prod/cart/*) @ acme : invoke : *"],
            lower_negative: &[],
            upper: &[],
            operation: invoke_increment,
            check: || check("agent", "invoke", "increment"),
        },
        Case {
            name: "invoke_of_another_method_denies",
            lower: &["agent(acme/shop/prod/cart/*) @ acme : invoke : decrement"],
            lower_negative: &[],
            upper: &[],
            operation: invoke_increment,
            check: || check("agent", "invoke", "increment"),
        },
        Case {
            name: "another_component_denies",
            lower: &["agent(acme/shop/prod/billing/*) @ acme : invoke : *"],
            lower_negative: &[],
            upper: &[],
            operation: invoke_increment,
            check: || check("agent", "invoke", "increment"),
        },
        Case {
            name: "a_negative_grant_denies",
            lower: &["agent(acme/shop/prod/cart/*) @ acme : invoke : *"],
            lower_negative: &["agent(acme/shop/prod/cart/*) @ acme : invoke : increment"],
            upper: &[],
            operation: invoke_increment,
            check: || check("agent", "invoke", "increment"),
        },
        Case {
            name: "an_upper_bound_without_the_method_denies",
            lower: &["agent(acme/shop/prod/cart/*) @ acme : invoke : *"],
            lower_negative: &[],
            upper: &["agent(acme/shop/prod/cart/*) @ acme : view : *"],
            operation: invoke_increment,
            check: || check("agent", "invoke", "increment"),
        },
        Case {
            name: "an_oplog_range_inside_the_grant_allows",
            lower: &["oplog(acme/shop/prod/cart/*) @ acme : read : start=0:end=100"],
            lower_negative: &[],
            upper: &[],
            operation: read_oplog,
            check: || check("oplog", "read", "start=10:end=20"),
        },
        Case {
            name: "an_oplog_range_outside_the_grant_denies",
            lower: &["oplog(acme/shop/prod/cart/*) @ acme : read : start=0:end=100"],
            lower_negative: &[],
            upper: &[],
            operation: read_oplog,
            check: || check("oplog", "read", "start=90:end=120"),
        },
        Case {
            name: "a_path_glob_allows_a_file",
            lower: &["filesystem(acme/shop/prod/cart/*) @ acme : read : /data/**"],
            lower_negative: &[],
            upper: &[],
            operation: read_file,
            check: || check("filesystem", "read", "/data/a.txt"),
        },
        Case {
            name: "a_path_glob_elsewhere_denies",
            lower: &["filesystem(acme/shop/prod/cart/*) @ acme : read : /etc/**"],
            lower_negative: &[],
            upper: &[],
            operation: read_file,
            check: || check("filesystem", "read", "/data/a.txt"),
        },
    ]
}

#[test_gen]
fn generate_compatibility_equals_effective_surface_tests(r: &mut DynamicTestRegistration) {
    for case in cases() {
        add_test!(
            r,
            format!("compatibility_equals_effective_surface_{}", case.name),
            TestProperties::unit_test(),
            move || {
                let surface = surface(case.lower, case.lower_negative, case.upper);
                let check = (case.check)();
                let today = surface.authorize(&check).unwrap();
                let decision =
                    decide_with_checks(&surface, &(case.operation)(), &[vec![check].into()]);
                assert_eq!(is_allowed(&decision), today, "{decision:?}");
            }
        );
    }
}

/// Today's answer and the decision's answer for one check of `operation` on `surface`.
fn answers(
    surface: &EffectiveSurface,
    operation: &Operation,
    check: PermissionTarget,
) -> (bool, bool) {
    let today = surface.authorize(&check).unwrap();
    let decision = decide_with_checks(surface, operation, &[vec![check].into()]);
    (today, is_allowed(&decision))
}

fn surface_of(grant: PermissionPattern, holder: &RecipientPattern) -> EffectiveSurface {
    EffectiveSurface::from_grants(&[grant], &[], &[], &[], holder).unwrap()
}

/// The owner cases of the subsumption tests, as a `view` grant and a `view` check: today's check
/// allows exactly where the owner of the grant covers the owner of the request, and so does the
/// decision.
#[test_gen]
fn generate_decision_over_owner_subsumption_tests(r: &mut DynamicTestRegistration) {
    for (granted, requested, covers) in subsumption::owner_subsumption_cases() {
        add_test!(
            r,
            format!(
                "decision_over_owner_subsumption_{}_{}",
                subsumption::test_name(granted),
                subsumption::test_name(requested)
            ),
            TestProperties::unit_test(),
            move || {
                let grant = PermissionPattern::Agent(ClassPermissionPattern {
                    verb: Some(AgentVerb::View),
                    owner: subsumption::owner(granted),
                    recipient: RecipientPattern::parse("*").unwrap(),
                    resource: AgentResourcePattern::Any,
                });
                let check = PermissionTarget::Agent(ClassPermissionTarget {
                    owner: subsumption::owner(requested),
                    verb: Some(AgentVerb::View),
                    resource: AgentResourcePattern::Any,
                });
                let view = single(CatalogOperation::ViewAgent, Resource::None);
                let (today, decided) = answers(&surface_of(grant, &holder()), &view, check);
                assert_eq!(today, covers);
                assert_eq!(decided, today);
            }
        );
    }
}

/// The recipient matching cases of the subsumption tests: an `invoke` grant reaches its holder
/// exactly where its recipient covers the holder, today and in the decision.
#[test_gen]
fn generate_decision_over_recipient_matching_tests(r: &mut DynamicTestRegistration) {
    for (recipient, matches) in subsumption::recipient_matching_cases() {
        add_test!(
            r,
            format!(
                "decision_over_recipient_matching_{}",
                subsumption::test_name(recipient)
            ),
            TestProperties::unit_test(),
            move || {
                let grant = PermissionPattern::Agent(ClassPermissionPattern {
                    verb: Some(AgentVerb::Invoke),
                    owner: AgentOwnerPattern::parse(&format!("{OWNER}/*")).unwrap(),
                    recipient: subsumption::parse_recipient(recipient),
                    resource: AgentResourcePattern::Any,
                });
                let holder = subsumption::parse_recipient(subsumption::RECIPIENT_HOLDER);
                let (today, decided) = answers(
                    &surface_of(grant, &holder),
                    &invoke_increment(),
                    check("agent", "invoke", "increment"),
                );
                assert_eq!(today, matches);
                assert_eq!(decided, today);
            }
        );
    }
}

/// The path glob cases of the subsumption tests: a file read is allowed exactly where the path
/// of the grant covers the path of the request, today and in the decision.
#[test_gen]
fn generate_decision_over_glob_resource_tests(r: &mut DynamicTestRegistration) {
    for (index, (name, ..)) in subsumption::glob_resource_cases().into_iter().enumerate() {
        add_test!(
            r,
            format!("decision_over_glob_resource_{name}"),
            TestProperties::unit_test(),
            move || {
                let (_, granted, requested, covers) =
                    subsumption::glob_resource_cases().swap_remove(index);
                let owner = "acme/shop/prod/cart/00000007-0000-8000-8000-000000000002";
                let grant = subsumption::fs(owner, "acme/*/*/*/*", granted);
                let holder = subsumption::parse_recipient(subsumption::RECIPIENT_HOLDER);
                let (today, decided) = answers(
                    &surface_of(grant, &holder),
                    &read_file(),
                    subsumption::fs_target(owner, requested),
                );
                assert_eq!(today, covers);
                assert_eq!(decided, today);
            }
        );
    }
}

/// The type wildcard cases of the subsumption tests: a grant on `Cart(*)` covers every kind of
/// `Cart` agent and no other agent, today and in the decision. No REST agent operation checks
/// the `env` and `config` classes, so they have no decision here.
#[test]
fn a_type_wildcard_grant_decides_as_today_for_every_agent_of_the_type() {
    let holder = RecipientPattern::parse("acme/shop/prod/cart/Caller").unwrap();
    let untyped = AgentOwnerLeafPattern::agent(AgentId::from_parts(7, 1), None);
    for (class, verb, resource) in subsumption::AGENT_OWNED_CLASSES {
        let operation = match class {
            "agent" => single(
                CatalogOperation::InvokeAgent,
                Resource::Method(resource.to_string()),
            ),
            "filesystem" => single(
                CatalogOperation::ReadFile,
                Resource::Path(resource.to_string()),
            ),
            "oplog" => read_oplog(),
            _ => continue,
        };
        let grant = |owner: &str| {
            parse_permission(&format!(
                "{class}(acme/shop/prod/cart/{owner}) @ * : {verb} : {resource}"
            ))
            .unwrap()
        };
        let request = |leaf: &AgentOwnerLeafPattern| {
            subsumption::with_agent_leaf(
                grant("00000007-0000-8000-8000-000000000001").to_target(),
                leaf,
            )
        };
        let surface = surface_of(grant("Cart(*)"), &holder);
        let agents = subsumption::agents_of_type("Cart", 7)
            .into_iter()
            .map(|(kind, agent)| (kind, agent, true))
            .chain(
                subsumption::agents_of_type("CartX", 8)
                    .into_iter()
                    .map(|(kind, agent)| (kind, agent, false)),
            )
            .chain([("untyped", untyped.clone(), false)]);
        for (kind, agent, covers) in agents {
            let (today, decided) = answers(&surface, &operation, request(&agent));
            assert_eq!(today, covers, "{class}: {kind}");
            assert_eq!(decided, today, "{class}: {kind}");
        }
    }
}

#[test]
fn agent_exec_is_allowed_exactly_where_invoke_star_is() {
    let grants: [&[&str]; 4] = [
        &["agent(acme/shop/prod/cart/*) @ acme : invoke : *"],
        &["agent(acme/shop/prod/cart/*) @ acme : invoke : increment"],
        &["agent(acme/shop/prod/cart/*) @ acme : view : *"],
        &["agent(acme/shop/prod/billing/*) @ acme : invoke : *"],
    ];
    for lower in grants {
        let surface = surface(lower, &[], &[]);
        let invoke_star = surface.authorize(&check("agent", "invoke", "*")).unwrap();
        let exec = exec_check(agent_owner());
        assert_eq!(exec, check("agent", "invoke", "*"), "{lower:?}");
        let decision = decide_with_checks(
            &surface,
            &hosted_exec(),
            &[vec![exec].into(), PartChecks::NotCheckedToday],
        );
        assert_eq!(
            is_allowed(&decision),
            invoke_star,
            "{lower:?}: {decision:?}"
        );
    }
}

#[test]
fn a_hosted_exec_needs_both_parts() {
    let tool_check = grant("tool(acme/shop/prod/*) @ acme : invoke : *").to_target();
    let agent_only = surface(
        &["agent(acme/shop/prod/cart/*) @ acme : invoke : *"],
        &[],
        &[],
    );
    assert_eq!(
        decide_with_checks(
            &agent_only,
            &hosted_exec(),
            &[
                vec![exec_check(agent_owner())].into(),
                vec![tool_check.clone()].into()
            ]
        ),
        Decision::Deny(Denial::Forbidden {
            missing_grant: None
        })
    );

    let tool_only = surface(&["tool(acme/shop/prod/*) @ acme : invoke : *"], &[], &[]);
    assert_eq!(
        decide_with_checks(
            &tool_only,
            &hosted_exec(),
            &[
                vec![exec_check(agent_owner())].into(),
                vec![tool_check].into()
            ]
        ),
        Decision::Deny(Denial::LooksUnknown {
            kind: DesignatedKind::Agent
        })
    );
}

#[test]
fn a_denied_agent_part_looks_like_an_unknown_agent() {
    let surface = surface(&[], &[], &[]);
    assert_eq!(
        decide_with_checks(
            &surface,
            &invoke_increment(),
            &[vec![check("agent", "invoke", "increment")].into()]
        ),
        Decision::Deny(Denial::LooksUnknown {
            kind: DesignatedKind::Agent
        })
    );
}

#[test]
fn every_check_of_a_part_must_allow() {
    let list_files = single(
        CatalogOperation::ListFiles,
        Resource::Path("/data".to_string()),
    );
    let checks = || {
        vec![PartChecks::from(vec![
            check("filesystem", "stat", "/data"),
            check("filesystem", "list", "/data"),
        ])]
    };
    let stat_only = surface(
        &["filesystem(acme/shop/prod/cart/*) @ acme : stat : /**"],
        &[],
        &[],
    );
    assert!(!is_allowed(&decide_with_checks(
        &stat_only,
        &list_files,
        &checks()
    )));

    let both = surface(
        &[
            "filesystem(acme/shop/prod/cart/*) @ acme : stat : /**",
            "filesystem(acme/shop/prod/cart/*) @ acme : list : /**",
        ],
        &[],
        &[],
    );
    assert!(is_allowed(&decide_with_checks(
        &both,
        &list_files,
        &checks()
    )));
}

#[test]
fn a_check_that_does_not_belong_to_the_part_is_refused() {
    let surface = surface(&["agent(acme/shop/prod/cart/*) @ acme : * : *"], &[], &[]);
    // The surface allows `delete`, but `delete` is not how 1.6 checks an invoke.
    assert!(surface.authorize(&check("agent", "delete", "")).unwrap());
    assert!(!is_allowed(&decide_with_checks(
        &surface,
        &invoke_increment(),
        &[vec![check("agent", "delete", "")].into()]
    )));
    assert!(!check_belongs_to_part(
        CatalogOperation::InvokeAgent,
        v2::Verb::Agent(v2::AgentVerb::Invoke),
        &check("agent", "delete", "")
    ));
    assert!(check_belongs_to_part(
        CatalogOperation::InvokeAgent,
        v2::Verb::Agent(v2::AgentVerb::Invoke),
        &check("agent", "invoke", "increment")
    ));
}

#[test]
fn a_missing_part_check_list_denies() {
    let surface = surface(&["agent(acme/shop/prod/cart/*) @ acme : * : *"], &[], &[]);
    assert!(!is_allowed(&decide_with_checks(
        &surface,
        &hosted_exec(),
        &[vec![exec_check(agent_owner())].into()]
    )));
}

/// A part that today's code checks with no check at all would allow every caller, so an empty
/// check list denies. Only `PartChecks::NotCheckedToday` allows a part without a check.
#[test]
fn an_empty_check_list_denies() {
    let surface = surface(&["agent(acme/shop/prod/cart/*) @ acme : * : *"], &[], &[]);
    assert!(!is_allowed(&decide_with_checks(
        &surface,
        &invoke_increment(),
        &[PartChecks::Checks(Vec::new())]
    )));
    assert!(!is_allowed(&decide_with_checks(
        &surface,
        &hosted_exec(),
        &[
            vec![exec_check(agent_owner())].into(),
            PartChecks::Checks(Vec::new())
        ]
    )));
    assert!(is_allowed(&decide_with_checks(
        &surface,
        &hosted_exec(),
        &[
            vec![exec_check(agent_owner())].into(),
            PartChecks::NotCheckedToday
        ]
    )));
}

#[test]
fn an_allow_names_the_card_whose_grant_allowed() {
    let view = card_with(&["agent(acme/shop/prod/cart/*) @ acme : view : *"]);
    let invoke = card_with(&["agent(acme/shop/prod/cart/*) @ acme : invoke : *"]);
    let surface = EffectiveSurface::from_cards(&[view, invoke.clone()], &holder()).unwrap();
    assert_eq!(
        decide_with_checks(
            &surface,
            &invoke_increment(),
            &[vec![check("agent", "invoke", "increment")].into()]
        ),
        Decision::Allow(Grantors {
            cards: vec![GrantorCard {
                card_id: invoke.card_id,
                ancestors: Vec::new(),
                presented_by: None,
            }]
        })
    );
}

/// An allowed alternative names only its own cards: a card that allows a later alternative did
/// not cover the part.
#[test]
fn an_alternative_names_only_the_cards_that_allowed_it() {
    let owner = card_with(&["account.permission-share(owner) @ acme : view : team-access"]);
    let recipient = card_with(&["account.permission-share(recipient) @ acme : view : team-access"]);
    let surface =
        EffectiveSurface::from_cards(&[recipient.clone(), owner.clone()], &holder()).unwrap();
    let view = |account: &str| {
        grant(&format!(
            "account.permission-share({account}) @ acme : view : team-access"
        ))
        .to_target()
    };
    let operation = Operation::single(
        CatalogOperation::ViewPermissionShare,
        Resource::Name("team-access".to_string()),
        Target::Account(v2::AccountTarget {
            account_id: crate::base_model::account::AccountId(Uuid::from_u128(1)),
        }),
    )
    .unwrap();
    let decision = |alternatives: Vec<Vec<PermissionTarget>>| {
        decide_with_checks(&surface, &operation, &[PartChecks::AnyChecks(alternatives)])
    };
    let only = |card: &Card| {
        Decision::Allow(Grantors {
            cards: vec![GrantorCard {
                card_id: card.card_id,
                ancestors: Vec::new(),
                presented_by: None,
            }],
        })
    };
    assert_eq!(
        decision(vec![vec![view("owner")], vec![view("recipient")]]),
        only(&owner)
    );
    assert_eq!(
        decision(vec![vec![view("nobody")], vec![view("recipient")]]),
        only(&recipient)
    );
    assert!(!is_allowed(&decision(vec![vec![view("nobody")]])));
    // A check of another part is no alternative.
    assert!(!is_allowed(&decision(vec![vec![check(
        "agent", "view", ""
    )]])));
}

#[test]
fn a_simulated_crash_is_answered_by_todays_simulate_crash() {
    let simulate_crash = v2::Verb::Agent(v2::AgentVerb::SimulateCrash);
    assert!(check_belongs_to_part(
        CatalogOperation::SimulateCrash,
        simulate_crash,
        &check("agent", "simulate-crash", "")
    ));
    assert!(!check_belongs_to_part(
        CatalogOperation::SimulateCrash,
        simulate_crash,
        &check("agent", "resume", "")
    ));
}

/// Today's `simulate-crash` verb took the place of `interrupt`: a stored card that granted
/// `interrupt` decodes as a `simulate-crash` grant, and the text `interrupt` names no verb.
#[test]
fn todays_simulate_crash_verb_has_the_place_of_interrupt() {
    assert_eq!(
        desert_rust::serialize_to_byte_vec(&AgentVerb::SimulateCrash).unwrap(),
        vec![0, 3, 0]
    );
    assert!(
        parse_permission(&format!(
            "agent({OWNER}/{}) @ acme : interrupt : ",
            agent_id()
        ))
        .is_err()
    );
}

#[test]
fn a_tool_view_is_answered_by_todays_agent_view() {
    let view = v2::Verb::Tool(v2::ToolVerb::View);
    let hosted = CatalogOperation::ViewHostedTool;
    assert!(check_belongs_to_part(
        hosted,
        view,
        &check("agent", "view", "*")
    ));
    assert!(!check_belongs_to_part(
        hosted,
        view,
        &check("agent", "invoke", "*")
    ));
}

#[test]
fn a_tool_view_requires_explicit_view_on_the_declaration() {
    let view = Operation::single(
        CatalogOperation::ViewTool,
        Resource::None,
        Target::Tool(tool_target()),
    )
    .unwrap();
    let view_check = grant("tool(acme/shop/prod/bash) @ acme : view : *").to_target();
    let invoke_check = grant("tool(acme/shop/prod/bash) @ acme : invoke : *").to_target();
    assert!(check_belongs_to_part(
        CatalogOperation::ViewTool,
        v2::Verb::Tool(v2::ToolVerb::View),
        &view_check
    ));
    assert!(!check_belongs_to_part(
        CatalogOperation::ViewTool,
        v2::Verb::Tool(v2::ToolVerb::View),
        &invoke_check
    ));
    assert!(!check_belongs_to_part(
        CatalogOperation::InvokeTool,
        v2::Verb::Tool(v2::ToolVerb::Invoke),
        &view_check
    ));
    for (permission, allowed) in [
        ("tool(acme/shop/prod/bash) @ acme : view : *", true),
        ("tool(acme/shop/prod/bash) @ acme : invoke : *", false),
        ("tool(acme/shop/prod/grep) @ acme : view : *", false),
        ("tool(acme/shop/dev/bash) @ acme : view : *", false),
    ] {
        assert_eq!(
            is_allowed(&decide_with_checks(
                &surface(&[permission], &[], &[]),
                &view,
                &[vec![view_check.clone()].into()]
            )),
            allowed,
            "{permission}"
        );
    }
}

#[test]
fn an_invocation_read_is_answered_by_todays_agent_view() {
    let read = v2::Verb::Invocation(v2::InvocationVerb::Read);
    let invocation = CatalogOperation::ReadInvocation;
    assert!(check_belongs_to_part(
        invocation,
        read,
        &check("agent", "view", "*")
    ));
    assert!(!check_belongs_to_part(
        invocation,
        read,
        &check("agent", "invoke", "*")
    ));
}

/// Today's view check of an environment shows that the caller may see the environment, not that
/// it may change it. A management part that is not the view of a scope, and not a listing, is
/// refused when its checks are only such view checks, even when the caller holds every
/// environment verb. The environment's own view, and a listing in the environment, are allowed
/// by them.
#[test]
fn scope_view_checks_alone_allow_only_a_scope_view_or_a_listing() {
    let surface = surface(&["environment(acme/shop/prod) @ acme : * : *"], &[], &[]);
    let environment_check =
        |verb: &str| grant(&format!("environment(acme/shop/prod) @ acme : {verb} : *")).to_target();
    let view = environment_check("view");
    let target = Target::Environment(v2::EnvironmentTarget {
        account_id: crate::base_model::account::AccountId(Uuid::from_u128(1)),
        application_id: crate::base_model::application::ApplicationId(Uuid::from_u128(2)),
        environment_id: EnvironmentId(Uuid::from_u128(0xe1)),
    });
    let decide = |name: CatalogOperation, checks: Vec<PermissionTarget>| {
        decide_with_checks(
            &surface,
            &Operation::single(name, Resource::None, target.clone()).unwrap(),
            &[checks.into()],
        )
    };

    assert!(surface.authorize(&environment_check("delete")).unwrap());
    assert!(!is_allowed(&decide(
        CatalogOperation::DeleteEnvironment,
        vec![view.clone()]
    )));
    assert!(is_allowed(&decide(
        CatalogOperation::DeleteEnvironment,
        vec![view.clone(), environment_check("delete")]
    )));
    assert!(is_allowed(&decide(
        CatalogOperation::ViewEnvironment,
        vec![view.clone()]
    )));
    assert!(is_allowed(&decide(
        CatalogOperation::ListComponents,
        vec![view]
    )));
}

/// The caller holds every verb of every class that these operations check, so only the rule of
/// the part can refuse.
fn every_management_verb() -> EffectiveSurface {
    surface(
        &[
            "environment(acme/shop/prod) @ acme : * : *",
            "environment.http-api-deployment(acme/shop/prod) @ acme : * : *",
            "environment.retry-policy(acme/shop/prod) @ acme : * : *",
            "environment.security-scheme(acme/shop/prod) @ acme : * : *",
            "environment.domain-registration(acme/shop/prod) @ acme : * : *",
            "component(acme/shop/prod/shop) @ acme : * : *",
            "account.permission-share(acme) @ acme : * : *",
        ],
        &[],
        &[],
    )
}

/// Whether `every_management_verb` allows `name` on `target` with `resource`, from `checks`.
fn allows(name: CatalogOperation, resource: Resource, target: Target, checks: &[&str]) -> bool {
    let checks = checks.iter().map(|text| grant(text).to_target()).collect();
    is_allowed(&decide_with_checks(
        &every_management_verb(),
        &Operation::single(name, resource, target).unwrap(),
        &[PartChecks::Checks(checks)],
    ))
}

fn prod() -> v2::EnvironmentTarget {
    v2::EnvironmentTarget {
        account_id: crate::base_model::account::AccountId(Uuid::from_u128(1)),
        application_id: crate::base_model::application::ApplicationId(Uuid::from_u128(2)),
        environment_id: EnvironmentId(Uuid::from_u128(0xe1)),
    }
}

const ENVIRONMENT_VIEW: &str = "environment(acme/shop/prod) @ acme : view : *";

/// A view check shows that the caller may see a resource, not that it may change it. A part that
/// changes a resource is refused when all of its checks are view checks, also when one of them is
/// the view of the resource itself. A view part keeps its view checks.
#[test]
fn view_checks_alone_do_not_allow_a_change() {
    let component = || {
        Target::Component(v2::ComponentTarget {
            environment: prod(),
            component_name: crate::base_model::component::ComponentName("shop".to_string()),
        })
    };
    let component_view = "component(acme/shop/prod/shop) @ acme : view : *";
    assert!(!allows(
        CatalogOperation::UpdateComponent,
        Resource::None,
        component(),
        &[ENVIRONMENT_VIEW, component_view]
    ));
    assert!(allows(
        CatalogOperation::UpdateComponent,
        Resource::None,
        component(),
        &[
            ENVIRONMENT_VIEW,
            component_view,
            "component(acme/shop/prod/shop) @ acme : update : *"
        ]
    ));
    assert!(allows(
        CatalogOperation::ViewComponent,
        Resource::None,
        component(),
        &[ENVIRONMENT_VIEW, component_view]
    ));

    let account = || {
        Target::Account(v2::AccountTarget {
            account_id: crate::base_model::account::AccountId(Uuid::from_u128(1)),
        })
    };
    let share = || Resource::Name("team-access".to_string());
    let share_view = "account.permission-share(acme) @ acme : view : team-access";
    assert!(!allows(
        CatalogOperation::DeletePermissionShare,
        share(),
        account(),
        &[share_view]
    ));
    assert!(allows(
        CatalogOperation::DeletePermissionShare,
        share(),
        account(),
        &[
            share_view,
            "account.permission-share(acme) @ acme : delete : team-access"
        ]
    ));

    let domain = || Resource::Name("api.acme.dev".to_string());
    let deployment_view = "environment.http-api-deployment(acme/shop/prod) @ acme : view : *";
    assert!(!allows(
        CatalogOperation::UpdateHttpApiDeployment,
        domain(),
        Target::Environment(prod()),
        &[deployment_view]
    ));
    assert!(allows(
        CatalogOperation::UpdateHttpApiDeployment,
        domain(),
        Target::Environment(prod()),
        &[
            deployment_view,
            "environment.http-api-deployment(acme/shop/prod) @ acme : update : *"
        ]
    ));
}

/// The deployed classes merge into the environment, so every change of a deployed resource is the
/// part `environment : deploy`. Only the operation shows which class and verb today's code checks:
/// the part takes that check, and not the check of another class, another verb, or the
/// environment's own deploy.
#[test]
fn a_change_of_a_deployed_resource_takes_only_the_check_of_its_class_and_verb() {
    let create = |checks: &[&str]| {
        allows(
            CatalogOperation::CreateHttpApiDeployment,
            Resource::Name("api.acme.dev".to_string()),
            Target::Environment(prod()),
            checks,
        )
    };
    let registration_view = "environment.domain-registration(acme/shop/prod) @ acme : view : *";
    assert!(create(&[
        ENVIRONMENT_VIEW,
        "environment.http-api-deployment(acme/shop/prod) @ acme : create : *",
        registration_view
    ]));
    assert!(!create(&[
        ENVIRONMENT_VIEW,
        "environment.http-api-deployment(acme/shop/prod) @ acme : delete : *",
        registration_view
    ]));
    assert!(!create(&[
        ENVIRONMENT_VIEW,
        "environment.retry-policy(acme/shop/prod) @ acme : create : *"
    ]));
    assert!(!create(&[
        ENVIRONMENT_VIEW,
        "environment(acme/shop/prod) @ acme : deploy : *"
    ]));

    let scheme = || Resource::Name("github".to_string());
    assert!(allows(
        CatalogOperation::ManageMcpOauth,
        scheme(),
        Target::Environment(prod()),
        &["environment.security-scheme(acme/shop/prod) @ acme : update : *"]
    ));
    assert!(!allows(
        CatalogOperation::ManageMcpOauth,
        scheme(),
        Target::Environment(prod()),
        &["environment.retry-policy(acme/shop/prod) @ acme : update : *"]
    ));

    let deploy = |checks: &[&str]| {
        allows(
            CatalogOperation::DeployEnvironment,
            Resource::None,
            Target::Environment(prod()),
            checks,
        )
    };
    assert!(deploy(&[
        ENVIRONMENT_VIEW,
        "environment(acme/shop/prod) @ acme : deploy : *"
    ]));
    assert!(!deploy(&[
        ENVIRONMENT_VIEW,
        "environment.retry-policy(acme/shop/prod) @ acme : create : *"
    ]));
}

/// A read of one deployed resource is the part `environment : view-deployment`, which is also the
/// environment's own view of its deployments. The read needs the view of its own class: the
/// environment's views, or the view of another class, do not allow it. A listing decides its rows
/// on their own, so it keeps the environment's view.
#[test]
fn a_read_of_a_deployed_resource_needs_the_view_of_its_class() {
    let read = |checks: &[&str]| {
        allows(
            CatalogOperation::ViewRetryPolicy,
            Resource::Name("fast".to_string()),
            Target::Environment(prod()),
            checks,
        )
    };
    assert!(read(&[
        "environment.retry-policy(acme/shop/prod) @ acme : view : *"
    ]));
    assert!(!read(&[ENVIRONMENT_VIEW]));
    assert!(!read(&[
        ENVIRONMENT_VIEW,
        "environment(acme/shop/prod) @ acme : view-deployment : *"
    ]));
    assert!(!read(&[
        "environment.http-api-deployment(acme/shop/prod) @ acme : view : *"
    ]));

    assert!(allows(
        CatalogOperation::ListRetryPolicies,
        Resource::All,
        Target::Environment(prod()),
        &[ENVIRONMENT_VIEW]
    ));
    assert!(allows(
        CatalogOperation::ListEnvironmentDeployments,
        Resource::None,
        Target::Environment(prod()),
        &[
            ENVIRONMENT_VIEW,
            "environment(acme/shop/prod) @ acme : view-deployment : *"
        ]
    ));
}

/// The checks of a listing's row, or of an agent type, allow a part only as a decision of that
/// part does: view checks alone do not allow a change, and a read of a deployed resource needs the
/// view of its class.
#[test]
fn checks_allow_a_part_only_as_its_decision_does() {
    let component = || {
        Target::Component(v2::ComponentTarget {
            environment: prod(),
            component_name: crate::base_model::component::ComponentName("shop".to_string()),
        })
    };
    let component_view = "component(acme/shop/prod/shop) @ acme : view : *";
    let retry_policy = || Resource::Name("fast".to_string());
    let retry_policy_view = "environment.retry-policy(acme/shop/prod) @ acme : view : *";
    for (name, resource, target, checks, expected) in [
        (
            CatalogOperation::UpdateComponent,
            Resource::None,
            component(),
            vec![ENVIRONMENT_VIEW, component_view],
            false,
        ),
        (
            CatalogOperation::UpdateComponent,
            Resource::None,
            component(),
            vec![
                ENVIRONMENT_VIEW,
                component_view,
                "component(acme/shop/prod/shop) @ acme : update : *",
            ],
            true,
        ),
        (
            CatalogOperation::ViewComponent,
            Resource::None,
            component(),
            vec![ENVIRONMENT_VIEW, component_view],
            true,
        ),
        (
            CatalogOperation::ViewRetryPolicy,
            retry_policy(),
            Target::Environment(prod()),
            vec![ENVIRONMENT_VIEW],
            false,
        ),
        (
            CatalogOperation::ViewRetryPolicy,
            retry_policy(),
            Target::Environment(prod()),
            vec![retry_policy_view],
            true,
        ),
    ] {
        let targets = checks
            .iter()
            .map(|text| grant(text).to_target())
            .collect::<Vec<_>>();
        let verb = name.parts()[0].verb;
        assert_eq!(
            checks_allow(&every_management_verb(), name, verb, &targets),
            expected,
            "{} with {checks:?}",
            name.name()
        );
        assert_eq!(
            allows(name, resource, target, &checks),
            expected,
            "the decision of {} with {checks:?}",
            name.name()
        );
    }
}

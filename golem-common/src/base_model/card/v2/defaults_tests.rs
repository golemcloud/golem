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

use super::containment_tests::{NOW, SHOP_PROD, at, world};
use super::*;
use crate::base_model::agent::AgentTypeName;
use crate::base_model::authority::{Class, NetworkVerb, Verb};
use crate::base_model::caller::Pair;
use crate::base_model::environment::EnvironmentId;
use crate::base_model::tool::ToolName;
use test_r::test;
use uuid::Uuid;

fn holder() -> Pair {
    Pair::new("https://golem.example", "holder-1")
}

fn environment_id() -> EnvironmentId {
    EnvironmentId(Uuid::from_u128(11))
}

fn printed(card: &Card) -> Vec<String> {
    card.grants.iter().map(ToString::to_string).collect()
}

#[test]
fn the_agent_default_card_holds_exactly_the_default_grants() {
    let card = default_agent_card(holder(), environment_id(), AgentTypeName("Support".into()));

    assert_eq!(
        printed(&card),
        [
            "filesystem(?agent) @ * : * : *",
            "network(?account) @ * : connect : *",
            "oplog(?agent) @ * : read : *",
            "secret(?env) @ * : * : *",
            "agent(?env) @ * : * : *",
            "invocation(?env) @ * : cancel : *",
            "tool(?env) @ * : invoke : *",
            "kv(?env) @ * : * : *",
            "blob(?env) @ * : * : *",
            "rdbms(?env) @ * : * : *",
            "environment(?env) @ * : * : *",
            "quota(?env) @ * : reserve : *",
        ]
    );
    assert_eq!(
        card.id,
        CardId::Initial {
            holder: holder(),
            declared_by: TypeOrTool::AgentType {
                environment_id: environment_id(),
                agent_type: AgentTypeName("Support".into()),
            },
        }
    );
}

#[test]
fn the_tool_default_card_names_the_tool_where_the_agent_card_names_the_agent() {
    let tool_name = ToolName::try_from("pdf").unwrap();
    let card = default_tool_card(holder(), environment_id(), tool_name.clone());

    assert_eq!(
        printed(&card),
        [
            "filesystem(?env/pdf) @ * : * : *",
            "network(?account) @ * : connect : *",
            "oplog(?env/pdf) @ * : read : *",
            "secret(?env) @ * : * : *",
            "agent(?env) @ * : * : *",
            "invocation(?env) @ * : cancel : *",
            "tool(?env) @ * : invoke : *",
            "kv(?env) @ * : * : *",
            "blob(?env) @ * : * : *",
            "rdbms(?env) @ * : * : *",
            "environment(?env) @ * : * : *",
            "quota(?env) @ * : reserve : *",
        ]
    );
    assert_eq!(
        card.id,
        CardId::Initial {
            holder: holder(),
            declared_by: TypeOrTool::Tool {
                environment_id: environment_id(),
                tool_name,
            },
        }
    );
}

#[test]
fn default_cards_manage_no_cards_make_no_tokens_and_prove_no_identity() {
    let cards = [
        default_agent_card(holder(), environment_id(), AgentTypeName("Support".into())),
        default_tool_card(
            holder(),
            environment_id(),
            ToolName::try_from("pdf").unwrap(),
        ),
    ];
    for card in &cards {
        assert!(!card.token_permission, "{}", card.id);
        assert!(card.except.is_empty(), "{}", card.id);
        assert!(card.conditions.is_empty(), "{}", card.id);
        assert!(card.bounds.is_empty(), "{}", card.id);
        assert_eq!(card.confinement, None, "{}", card.id);
        assert!(card.ancestors.is_empty(), "{}", card.id);
        assert_eq!(card.revoked_at, None, "{}", card.id);
        for grant in &card.grants {
            assert_ne!(grant.class(), Class::Card, "{grant}");
            assert_ne!(grant.class(), Class::Component, "{grant}");
            assert!(
                !grant.covers_verb(Verb::Network(NetworkVerb::ProveIdentity)),
                "{grant}"
            );
        }
    }
}

#[test]
fn each_default_card_issues_for_its_holder_with_every_placeholder_filled() {
    let w = world();
    let environment_id = w.environments[SHOP_PROD].0;
    let account = "/acme/customer-1";
    let environment = "/acme/customer-1/-/shop/prod";
    let issued = |own: &str, holder: &str| {
        vec![
            format!("filesystem({own}) @ {holder} : * : *"),
            format!("network({account}) @ {holder} : connect : *"),
            format!("oplog({own}) @ {holder} : read : *"),
            format!("secret({environment}) @ {holder} : * : *"),
            format!("agent({environment}) @ {holder} : * : *"),
            format!("invocation({environment}) @ {holder} : cancel : *"),
            format!("tool({environment}) @ {holder} : invoke : *"),
            format!("kv({environment}) @ {holder} : * : *"),
            format!("blob({environment}) @ {holder} : * : *"),
            format!("rdbms({environment}) @ {holder} : * : *"),
            format!("environment({environment}) @ {holder} : * : *"),
            format!("quota({environment}) @ {holder} : reserve : *"),
        ]
    };
    let issue = |card: &Card, pair: &Pair| {
        card.narrow_for(pair, CardId::Stored(Uuid::from_u128(1)), at(NOW), &w)
    };

    let agent = w.agent_pair(0);
    let agent_card = default_agent_card(
        agent.clone(),
        environment_id,
        AgentTypeName("Support".into()),
    );
    let child = issue(&agent_card, &agent).unwrap();
    assert_eq!(printed(&child), issued(&w.id(0), &w.id(0)));
    assert_eq!(child.ancestors, std::slice::from_ref(&agent_card.id));
    assert!(!child.token_permission);

    let tool = w.tool_pair(SHOP_PROD, "pdf");
    let tool_card = default_tool_card(
        tool.clone(),
        environment_id,
        ToolName::try_from("pdf").unwrap(),
    );
    let pdf = format!("{environment}/pdf");
    let child = issue(&tool_card, &tool).unwrap();
    assert_eq!(printed(&child), issued(&pdf, &pdf));
    assert_eq!(child.ancestors, std::slice::from_ref(&tool_card.id));
    assert!(!child.token_permission);

    assert_eq!(
        issue(&agent_card, &tool),
        Err(ContainmentError::PlaceholderHasNoValue),
        "a tool has no value for ?agent"
    );
}

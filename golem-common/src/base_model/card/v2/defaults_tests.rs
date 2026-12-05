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
            "filesystem(?agent) @ ?agent : * : *",
            "network(?account) @ ?agent : connect : *",
            "oplog(?agent) @ ?agent : read : *",
            "secret(?env) @ ?agent : * : *",
            "agent(?env) @ ?agent : * : *",
            "invocation(?env) @ ?agent : cancel : *",
            "tool(?env) @ ?agent : invoke : *",
            "kv(?env) @ ?agent : * : *",
            "blob(?env) @ ?agent : * : *",
            "rdbms(?env) @ ?agent : * : *",
            "environment(?env) @ ?agent : * : *",
            "quota(?env) @ ?agent : reserve : *",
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
            "filesystem(?env/pdf) @ ?env/pdf : * : *",
            "network(?account) @ ?env/pdf : connect : *",
            "oplog(?env/pdf) @ ?env/pdf : read : *",
            "secret(?env) @ ?env/pdf : * : *",
            "agent(?env) @ ?env/pdf : * : *",
            "invocation(?env) @ ?env/pdf : cancel : *",
            "tool(?env) @ ?env/pdf : invoke : *",
            "kv(?env) @ ?env/pdf : * : *",
            "blob(?env) @ ?env/pdf : * : *",
            "rdbms(?env) @ ?env/pdf : * : *",
            "environment(?env) @ ?env/pdf : * : *",
            "quota(?env) @ ?env/pdf : reserve : *",
        ]
    );
    for grant in &card.grants {
        assert_ne!(grant.owner(), &OwnerPattern::HolderAgent, "{grant}");
        assert!(
            !matches!(
                grant.recipient(),
                Recipient::Set(patterns)
                    if patterns.contains(&PrincipalPattern::Selector(OwnerPattern::HolderAgent))
            ),
            "{grant}"
        );
    }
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

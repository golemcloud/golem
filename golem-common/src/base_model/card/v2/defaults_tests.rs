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
use crate::base_model::agent_secret::CanonicalAgentSecretPath;
use crate::base_model::authority::{AgentVerb, Class, NetworkVerb, RdbmsVerb, Verb};
use crate::base_model::caller::Pair;
use crate::base_model::environment::EnvironmentId;
use crate::base_model::tool::{SecretKeyScope, ToolName};
use test_r::test;
use uuid::Uuid;

fn holder() -> Pair {
    Pair::new("https://golem.example", "holder-1")
}

fn environment_id() -> EnvironmentId {
    EnvironmentId(Uuid::from_u128(11))
}

fn secret_path(segments: &[&str]) -> CanonicalAgentSecretPath {
    CanonicalAgentSecretPath(segments.iter().map(|segment| segment.to_string()).collect())
}

fn keys(paths: &[&[&str]]) -> SecretKeyScope {
    SecretKeyScope::Keys(paths.iter().map(|path| secret_path(path)).collect())
}

fn printed(card: &Card) -> Vec<String> {
    card.grants.iter().map(ToString::to_string).collect()
}

fn agent_card(secret_paths: &[CanonicalAgentSecretPath]) -> Card {
    default_agent_card(
        holder(),
        environment_id(),
        AgentTypeName("Support".into()),
        secret_paths,
    )
    .unwrap()
}

fn tool_card(readable: &SecretKeyScope, revealable: &SecretKeyScope) -> Card {
    default_tool_card(
        holder(),
        environment_id(),
        ToolName::try_from("pdf").unwrap(),
        readable,
        revealable,
    )
    .unwrap()
}

#[test]
fn the_agent_default_card_holds_exactly_the_default_grants() {
    let card = agent_card(&[
        secret_path(&["service", "apiKey"]),
        secret_path(&["dbPassword"]),
    ]);

    assert_eq!(
        printed(&card),
        [
            "filesystem(?agent) @ ?agent : * : *",
            "network(?account) @ ?agent : connect : *",
            "oplog(?agent) @ ?agent : read : *",
            "secret(?env) @ ?agent : * : service.apiKey",
            "secret(?env) @ ?agent : * : dbPassword",
            "agent(?env) @ ?agent : create : *",
            "agent(?env) @ ?agent : invoke : *",
            "agent(?env) @ ?agent : exec : *",
            "agent(?env) @ ?agent : view : *",
            "agent(?env) @ ?agent : interrupt : *",
            "agent(?env) @ ?agent : resume : *",
            "agent(?env) @ ?agent : update-revision : *",
            "agent(?env) @ ?agent : fork : *",
            "agent(?env) @ ?agent : revert : *",
            "agent(?env) @ ?agent : activate-processor : *",
            "agent(?env) @ ?agent : deactivate-processor : *",
            "agent(?env) @ ?agent : simulate-crash : *",
            "agent(?env) @ ?agent : replay : *",
            "agent(?env) @ ?agent : close-webhook : *",
            "invocation(?env) @ ?agent : cancel : *",
            "tool(?env) @ ?agent : invoke : *",
            "kv(?env) @ ?agent : * : *",
            "blob(?env) @ ?agent : * : *",
            "rdbms(?env) @ ?agent : query : *",
            "rdbms(?env) @ ?agent : mutate : *",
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
fn an_agent_type_without_secret_config_gets_no_secret_grant() {
    let card = agent_card(&[]);

    assert!(
        card.grants
            .iter()
            .all(|grant| grant.class() != Class::Secret),
        "{:?}",
        printed(&card)
    );
}

#[test]
fn the_tool_default_card_names_the_tool_and_takes_its_secrets_from_the_binding() {
    let card = tool_card(&keys(&[&["mail", "user"]]), &keys(&[&["stripe", "key"]]));

    assert_eq!(
        printed(&card),
        [
            "filesystem(?env/pdf) @ ?env/pdf : * : *",
            "network(?account) @ ?env/pdf : connect : *",
            "oplog(?env/pdf) @ ?env/pdf : read : *",
            "secret(?env) @ ?env/pdf : hold : mail.user",
            "secret(?env) @ ?env/pdf : reveal : stripe.key",
            "agent(?env) @ ?env/pdf : create : *",
            "agent(?env) @ ?env/pdf : invoke : *",
            "agent(?env) @ ?env/pdf : exec : *",
            "agent(?env) @ ?env/pdf : view : *",
            "agent(?env) @ ?env/pdf : interrupt : *",
            "agent(?env) @ ?env/pdf : resume : *",
            "agent(?env) @ ?env/pdf : update-revision : *",
            "agent(?env) @ ?env/pdf : fork : *",
            "agent(?env) @ ?env/pdf : revert : *",
            "agent(?env) @ ?env/pdf : activate-processor : *",
            "agent(?env) @ ?env/pdf : deactivate-processor : *",
            "agent(?env) @ ?env/pdf : simulate-crash : *",
            "agent(?env) @ ?env/pdf : replay : *",
            "agent(?env) @ ?env/pdf : close-webhook : *",
            "invocation(?env) @ ?env/pdf : cancel : *",
            "tool(?env) @ ?env/pdf : invoke : *",
            "kv(?env) @ ?env/pdf : * : *",
            "blob(?env) @ ?env/pdf : * : *",
            "rdbms(?env) @ ?env/pdf : query : *",
            "rdbms(?env) @ ?env/pdf : mutate : *",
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
                tool_name: ToolName::try_from("pdf").unwrap(),
            },
        }
    );
}

#[test]
fn a_binding_with_all_keys_gives_wildcard_secret_grants_and_no_keys_gives_none() {
    let secret_lines = |card: &Card| -> Vec<String> {
        card.grants
            .iter()
            .filter(|grant| grant.class() == Class::Secret)
            .map(ToString::to_string)
            .collect()
    };

    assert_eq!(
        secret_lines(&tool_card(&SecretKeyScope::All, &SecretKeyScope::All)),
        [
            "secret(?env) @ ?env/pdf : hold : *",
            "secret(?env) @ ?env/pdf : reveal : *",
        ]
    );
    assert_eq!(
        secret_lines(&tool_card(&keys(&[]), &SecretKeyScope::All)),
        ["secret(?env) @ ?env/pdf : reveal : *"]
    );
    assert!(secret_lines(&tool_card(&keys(&[]), &keys(&[]))).is_empty());
}

#[test]
fn a_secret_path_that_is_not_one_exact_key_fails() {
    for path in [
        secret_path(&["service", "*"]),
        secret_path(&["**"]),
        secret_path(&["service.apiKey"]),
        secret_path(&["service", ""]),
        secret_path(&[]),
        secret_path(&[" lead"]),
        secret_path(&["trail "]),
        secret_path(&["service", "apiKey\t"]),
        secret_path(&["x?agent"]),
    ] {
        assert!(
            default_agent_card(
                holder(),
                environment_id(),
                AgentTypeName("Support".into()),
                std::slice::from_ref(&path),
            )
            .is_err(),
            "{path}"
        );
        assert!(
            default_tool_card(
                holder(),
                environment_id(),
                ToolName::try_from("pdf").unwrap(),
                &SecretKeyScope::Keys([path.clone()].into()),
                &SecretKeyScope::All,
            )
            .is_err(),
            "{path}"
        );
    }
}

#[test]
fn default_cards_delete_nothing_make_no_tokens_and_prove_no_identity() {
    let all = SecretKeyScope::All;
    let cards = [
        agent_card(&[secret_path(&["service", "apiKey"])]),
        tool_card(&all, &all),
    ];
    let refused = [
        Verb::Network(NetworkVerb::ProveIdentity),
        Verb::Agent(AgentVerb::Delete),
        Verb::Agent(AgentVerb::Limit),
        Verb::Rdbms(RdbmsVerb::Unanalyzed),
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
            assert!(
                !matches!(
                    grant.class(),
                    Class::Card | Class::Component | Class::Environment
                ),
                "{grant}"
            );
            for verb in refused {
                assert!(!grant.covers_verb(verb), "{grant} covers {verb}");
            }
        }
    }
}

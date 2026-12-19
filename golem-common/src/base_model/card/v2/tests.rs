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
use crate::base_model::authority::AgentVerb;
use crate::base_model::caller::Pair;
use crate::base_model::{AgentFingerprint, AgentId, InvocationId, OplogIndex};
use goldenfile::Mint;
use std::io::Write;
use test_r::test;
use uuid::Uuid;

const GRANTS: &[&str] = &[
    "agent(?env/Support(*)) @ [(\"https://login.acme.example\",*), ?env/Support(*)] : invoke : *",
    "agent(?env/Support(*)) @ (\"https://login.acme.example\",*) : create : *",
    "card(?account) @ ?agent : install : (\"https://login.acme.example\",\"subject-123\")",
    "oplog(?agent) @ ?env/Worker(*) : read : *",
    "filesystem(?agent) @ * : write : /data/**",
    "filesystem(?agent) @ ?agent : read : /data/foo/bar/**",
    "filesystem({ self }) @ ?env/pdf : read : /mnt/pdf/**",
    "tool({ field: \"orders\" }) @ ?agent : invoke : *",
    "tool({ field: \"tools.search\" }) @ ?agent : invoke : *",
    "quota(?env) @ ?agent : reserve : *",
    "quota(?env) @ ?agent : reserve : tenant-7",
    "domain(/acme/customer-1/**) @ * : publish : *.shops.acme.com",
    "protocol(/acme/customer-1/**) @ * : publish : mcp",
    "account(/) @ (\"https://login.acme.example\",\"operator\") : configure-sign-in :",
    "account(/acme/customer-1) @ /acme/ci : create-api-tokens :",
    "account(/acme/customer-1) @ /acme/ci : view-api-tokens : *",
    "account(/acme/customer-1) @ /acme/ci : revoke-api-tokens : token-123",
    "account(/acme/customer-1) @ /acme/ci : set-spend-mode : hardLimit",
    "account(/acme/**) @ /acme/ci : view-account-counts-report :",
    "account(/acme/**) @ /acme/ci : view-account-summaries-report :",
    "account(/acme) @ /acme/ci : create :",
    "agent(?env/Report(*)) @ * : create : render",
    "agent(?env/Support(*)) @ ?app/* : limit :",
    "agent(/acme/customer-1/-/shop/prod/Support(*)) @ /acme/customer-1/-/shop/* : invoke : answer",
    "tool(?env/pdf) @ /acme/customer-1/-/*/* : invoke : *",
    "invocation(?env) @ ?account/-/*/* : cancel : *",
    "invocation(?env/Support(*)) @ ?agent : read : invocation-123",
    "invocation(?env/pdf) @ ?agent : send : *",
    "secret(?env) @ ?agent : reveal : stripe-key",
    "principal-secret(?agent) @ ?agent : hold : tokens.*",
    "principal-secret(?env/Support(*)) @ ?agent : update : upstream.**",
    "principal-secret(?env/pdf) @ ?agent : reveal : tokens.*",
    "principal-secret({ self }) @ ?env/pdf : hold : upstream.*",
    "principal-secret(/acme/**) @ /acme : reveal : *",
    "network(?account) @ ?agent : connect : [2001:db8::1]:443",
    "artifact(artifact-123) @ * : read :",
    "artifact(artifact-123) @ * : unpublish :",
    "card(?account) @ ?agent : install : *",
    "invocation(?env) @ * : read : *",
    "invocation(?env) @ * : send : invocation-123",
    "account(/acme/customer-1) @ /acme/ci : revoke-api-tokens : *",
    "account(/acme/customer-1) @ /acme/ci : set-spend-mode : *",
    "filesystem(?agent) @ ?agent : read : /data/**",
    "account(/**) @ /acme : view :",
];

#[test]
fn spec_grants_round_trip_and_match_the_golden_file() {
    let mut mint = Mint::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/goldenfiles"));
    let mut file = mint.new_goldenfile("card_v2_grants.txt").unwrap();
    let agent = AgentId::from_parts(7, 19);
    let exact_grants = [
        format!("agent({agent}) @ * : invoke : render"),
        format!("oplog({agent}) @ {agent} : read : *"),
        format!("invocation({agent}) @ ?agent : cancel : invocation-123"),
        format!("promise({agent}/00000000-0000-0000-0000-000000000025/81) @ * : send :"),
        format!(
            "card(?account) @ ?agent : revoke : {}",
            CardId::Stored(Uuid::from_u128(23))
        ),
        format!(
            "card({}) @ ?agent : install : *",
            CardId::Stored(Uuid::from_u128(23))
        ),
    ];
    for text in GRANTS
        .iter()
        .copied()
        .chain(exact_grants.iter().map(String::as_str))
    {
        let grant: Grant = text.parse().unwrap_or_else(|e| panic!("{text}: {e}"));
        assert_eq!(grant.to_string(), text);
        assert_eq!(grant.to_string().parse::<Grant>().unwrap(), grant);
        writeln!(file, "{grant}").unwrap();
    }
    let grant: Grant = GRANTS[0].parse().unwrap();
    assert_eq!(grant.verb(), Some(AgentVerb::Invoke.into()));
}

#[test]
fn structured_tool_owners_are_not_recipient_selectors() {
    for path in ["orders", "tools.search"] {
        let text = format!("tool({{ field: \"{path}\" }}) @ ?agent : invoke : *");
        let grant: Grant = text.parse().unwrap();
        assert_eq!(
            grant.owner(),
            &OwnerPattern::ToolField(path.split('.').map(str::to_owned).collect())
        );
        assert_eq!(grant.to_string(), text);
        assert!(
            format!("tool(?env/pdf) @ {{ field: \"{path}\" }} : invoke : *")
                .parse::<Grant>()
                .is_err()
        );
    }
    let grant: Grant = "principal-secret({ self }) @ * : hold : *".parse().unwrap();
    assert_eq!(grant.owner(), &OwnerPattern::ToolSelf);
    assert!(
        "tool(?env/pdf) @ { self } : invoke : *"
            .parse::<Grant>()
            .is_err()
    );
}

#[test]
fn ipv6_hosts_have_one_spelling() {
    for (input, expected) in [
        ("[2001:db8::1]:443", "[2001:db8::1]:443"),
        ("[2001:db8::1]", "[2001:db8::1]"),
        ("[2001:DB8:0::1]", "[2001:db8::1]"),
        ("[::ffff:10.0.0.1]:5432", "10.0.0.1:5432"),
    ] {
        let grant: Grant = format!("network(?account) @ ?agent : connect : {input}")
            .parse()
            .unwrap();
        assert_eq!(
            grant.to_string(),
            format!("network(?account) @ ?agent : connect : {expected}")
        );
    }
    assert!(
        "network(?account) @ ?agent : connect : 2001:db8::1:443"
            .parse::<Grant>()
            .is_err()
    );
}

#[test]
fn malformed_and_removed_forms_have_named_errors() {
    for (text, expected) in [
        (
            "agent(?env) @ [(\"issuer\",*) : invoke : *",
            ParseError::UnbalancedDelimiters,
        ),
        (
            "agent(?env) @ (\"iss*uer\",*) : invoke : *",
            ParseError::QuotedWildcard,
        ),
        (
            "agent(?env) @ (*,\"subject*\") : invoke : *",
            ParseError::QuotedWildcard,
        ),
        (
            "unknown(?env) @ * : invoke : *",
            ParseError::UnknownClass("unknown".into()),
        ),
        (
            "agent(?env) @ * : debug : *",
            ParseError::UnknownVerb {
                class: "agent".into(),
                verb: "debug".into(),
            },
        ),
        (
            "agent(?env) @ * : invoke : ?agent",
            ParseError::PlaceholderInResource,
        ),
    ] {
        assert_eq!(text.parse::<Grant>().unwrap_err(), expected, "{text}");
    }
    let path = |segments: usize| {
        format!(
            "filesystem(?agent) @ * : read : /{}x",
            "**/".repeat(segments - 1)
        )
    };
    assert!(path(256).parse::<Grant>().is_ok());
    assert_eq!(
        path(257).parse::<Grant>().unwrap_err(),
        ParseError::PathTooLong
    );
    for text in [
        "agent(acme/shop/prod/component/Support(*)) @ * : invoke : *",
        "agent(/acme/-/shop/prod/component/Support(*)) @ * : invoke : *",
        "agent(?component/Support(*)) @ * : invoke : *",
        "network() @ * : connect : *",
        "system() @ * : create-account :",
        "agent(?env) @ * : mount : *",
        "agent(?app) @ * : invoke : *",
        "agent(00000000-0000-4000-8000-000000000001) @ * : invoke : *",
        "invocation(acme/shop/prod/cart-svc/CartAgent) @ * : cancel : *",
        "invocation(invocation-123) @ * : cancel : *",
        "card(acme) @ ?agent : install : *",
        "card(card_s_zz) @ ?agent : install : *",
        "promise(acme) @ * : send :",
        "promise(00000007-0000-8000-8000-000000000013/00000000-0000-0000-0000-000000000025/081) @ * : send :",
        "promise(00000007-0000-8000-8000-000000000013/00000000-0000-0000-0000-000000000025) @ * : send :",
    ] {
        assert!(text.parse::<Grant>().is_err(), "{text}");
    }
}

#[test]
fn secret_owner_classes_stay_separate() {
    let agent = AgentId::from_parts(7, 19).to_string();
    for owner in [
        agent.as_str(),
        "?agent",
        "?env/Support(*)",
        "?env/pdf",
        "{ self }",
    ] {
        assert!(
            format!("principal-secret({owner}) @ * : reveal : tokens.*")
                .parse::<Grant>()
                .is_ok(),
            "{owner}"
        );
        assert!(
            format!("secret({owner}) @ * : reveal : tokens.*")
                .parse::<Grant>()
                .is_err(),
            "{owner}"
        );
    }
    for owner in ["?env", "/acme/-/shop/*", "/acme/**"] {
        for class in ["secret", "principal-secret"] {
            assert!(
                format!("{class}({owner}) @ * : reveal : *")
                    .parse::<Grant>()
                    .is_ok(),
                "{class}({owner})"
            );
        }
    }
}

#[test]
fn typed_card_ids_locate_their_records() {
    let holder = Pair::new("https://golem.example", "agent-123");
    let declared_by = TypeOrTool::Tool {
        environment_id: crate::base_model::environment::EnvironmentId(Uuid::from_u128(11)),
        tool_name: crate::base_model::tool::ToolName::try_from("pdf").unwrap(),
    };
    let initial = CardId::Initial {
        holder: holder.clone(),
        declared_by: declared_by.clone(),
    };
    let entity = EntityRef::Agent {
        agent_id: AgentId::from_parts(7, 19),
        fingerprint: AgentFingerprint(Uuid::from_u128(37)),
    };
    let ids = [
        (
            "card_s_",
            CardId::Stored(Uuid::from_u128(23)),
            "card_s_aeaaaaaaaaaaaaaaaaaaaaaaaaabo",
        ),
        (
            "card_c_",
            CardId::Creation {
                entity,
                issuance: 3,
            },
            "card_c_aeaqaaaaaadqaaeaacaaaaaaaaaaaeyaaaaaaaaaaaaaaaaaaaaaaabfaaaaaay",
        ),
        (
            "card_i_",
            initial,
            "card_i_aebaaaaaaaaaaaavnb2hi4dthixs6z3pnrsw2ltfpbqw24dmmuaaaaaaaaaaaclbm5sw45bngezdgaiaaaaaaaaaaaaaaaaaaaaaaaalaaaaaaaaaaaag4demy",
        ),
        (
            "card_n_",
            CardId::Narrowing {
                agent_id: AgentId::from_parts(7, 19),
                fingerprint: AgentFingerprint(Uuid::from_u128(37)),
                entry: OplogIndex::from_u64(81),
            },
            "card_n_aebqaaaaa4aabaaaqaaaaaaaaaabgaaaaaaaaaaaaaaaaaaaaaaaajiaaaaaaaaaabiq",
        ),
        (
            "card_l_",
            CardId::Lent {
                invocation: InvocationRef::Agent {
                    agent_id: AgentId::from_parts(7, 19),
                    fingerprint: AgentFingerprint(Uuid::from_u128(37)),
                    invocation_id: InvocationId(Uuid::from_u128(41)),
                },
                ordinal: 2,
            },
            "card_l_aecaaaaaaadqaaeaacaaaaaaaaaaaeyaaaaaaaaaaaaaaaaaaaaaaabfaaaaaaaaaaaaaaaaaaaaaaaafeaaaaac",
        ),
        (
            "card_l_",
            CardId::Lent {
                invocation: InvocationRef::Tool {
                    environment_id: crate::base_model::environment::EnvironmentId(Uuid::from_u128(
                        11,
                    )),
                    tool_name: crate::base_model::tool::ToolName::try_from("pdf").unwrap(),
                    invocation_id: InvocationId(Uuid::from_u128(43)),
                },
                ordinal: 0,
            },
            "card_l_aecacaaaaaaaaaaaaaaaaaaaaaaaacyaaaaaaaaaaabxazdgaaaaaaaaaaaaaaaaaaaaaaaafmaaaaaa",
        ),
    ];
    // Each expected text encodes, by hand, the version byte, the kind byte and the fields in
    // declaration order. An initial card ID holds no revision, so an update keeps its text.
    for (prefix, id, expected) in &ids {
        let text = id.to_string();
        assert_eq!(text, *expected);
        assert!(text.starts_with(prefix));
        assert!(
            text.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        );
        assert_eq!(text.parse::<CardId>().unwrap(), *id);
        assert!(
            text.replacen(prefix, "card_z_", 1)
                .parse::<CardId>()
                .is_err()
        );
        assert!(text.to_uppercase().parse::<CardId>().is_err());
    }
    assert_eq!(
        CardId::Initial {
            holder,
            declared_by
        }
        .to_string(),
        ids[2].2
    );
    assert!(
        ids[0]
            .1
            .to_string()
            .replacen("card_s_", "card_c_", 1)
            .parse::<CardId>()
            .is_err()
    );
}

#[test]
fn selectors_and_pair_strings_preserve_their_boundaries() {
    let agent = AgentId::from_parts(7, 19).to_string();
    for selector in [
        "/",
        "/acme/customer-1",
        "/acme/**",
        "/**",
        "?account",
        "?agent",
        "?env",
        "?app/*",
        "?account/-/*/*",
        "/-/shop/prod",
        "/acme/customer-1/-/shop/prod",
        "/acme/customer-1/-/shop/*",
        "/acme/customer-1/-/*/*",
        "?env/Support(*)",
        "?env/pdf",
        &agent,
    ] {
        let parsed: PrincipalPattern = selector
            .parse()
            .unwrap_or_else(|e| panic!("{selector}: {e}"));
        assert_eq!(parsed.to_string(), selector);
    }
    for pair in [
        r#"("https://issuer.example/a:b@c",*)"#,
        r#"(*,"subject,with:delimiters@[]{}()")"#,
        r#"("issuer\"with-quote","subject\\with-backslash")"#,
        r#"("é","line\nend")"#,
        "(*,*)",
    ] {
        let text = format!("agent(?env/Support(*)) @ [{pair}, /acme] : invoke : answer");
        assert_eq!(text.parse::<Grant>().unwrap().to_string(), text);
    }
    for text in [
        "[]",
        "[/acme]",
        "[/acme,]",
        "[/acme,,/other]",
        "[*,/acme]",
        "?app",
        "?component",
        "?env/Support(1)",
        "/acme/-/*/prod",
        "/acme//**",
        "//-/shop/prod",
        "/acme/-/shop/prod/component/tool",
        r#"("issuer", "subject")"#,
        r#"("issuer","sub*ject")"#,
    ] {
        assert!(text.parse::<Recipient>().is_err(), "{text}");
    }
}

#[test]
fn id_payloads_preserve_entity_and_declaration_identity() {
    use crate::base_model::InvocationId;
    use crate::base_model::authority::EntityIdText;
    use crate::base_model::environment::EnvironmentId;
    let agent_id = AgentId::from_parts(7, 19);
    let fingerprint = AgentFingerprint(Uuid::from_u128(37));
    let environment_id = EnvironmentId(Uuid::from_u128(11));
    let invocation = InvocationRef::Agent {
        agent_id,
        fingerprint,
        invocation_id: InvocationId(Uuid::from_u128(42)),
    };
    let id_text = EntityIdText("owner.part/entity-42".into());
    let entities = [
        EntityRef::Agent {
            agent_id,
            fingerprint,
        },
        EntityRef::Invocation(invocation),
        EntityRef::Invocation(InvocationRef::Tool {
            environment_id,
            tool_name: "pdf".try_into().unwrap(),
            invocation_id: InvocationId(Uuid::from_u128(42)),
        }),
        EntityRef::Promise(id_text.clone()),
        EntityRef::Webhook(id_text.clone()),
        EntityRef::Artifact(id_text.clone()),
        EntityRef::Secret(id_text.clone()),
        EntityRef::Package(id_text),
    ]
    .into_iter()
    .chain(
        [
            (environment_id, fingerprint, tool("search"), 41),
            (environment_id, fingerprint, tool("search"), 59),
            (environment_id, fingerprint, middleware("search"), 41),
            (environment_id, fingerprint, tool("searcher"), 41),
            (
                environment_id,
                AgentFingerprint(Uuid::from_u128(38)),
                tool("search"),
                41,
            ),
            (
                EnvironmentId(Uuid::from_u128(12)),
                fingerprint,
                tool("search"),
                41,
            ),
        ]
        .into_iter()
        .map(|(environment_id, fingerprint, entity, start)| {
            EntityRef::Invocation(entity_invocation(
                environment_id,
                agent_id,
                fingerprint,
                entity,
                start,
            ))
        }),
    );
    let ids: Vec<_> = entities
        .into_iter()
        .map(|entity| CardId::Creation {
            entity,
            issuance: 257,
        })
        .collect();
    for id in &ids {
        assert_eq!(id.to_string().parse::<CardId>().unwrap(), *id);
    }
    let texts: std::collections::HashSet<_> = ids.iter().map(ToString::to_string).collect();
    assert_eq!(texts.len(), ids.len());

    let mut initial_ids = std::collections::HashSet::new();
    for holder in [Pair::new("ab", "c"), Pair::new("a", "bc")] {
        for declared_by in [
            TypeOrTool::AgentType {
                environment_id,
                agent_type: "Report".parse().unwrap(),
            },
            TypeOrTool::Tool {
                environment_id,
                tool_name: "pdf".try_into().unwrap(),
            },
            TypeOrTool::Tool {
                environment_id: EnvironmentId(Uuid::from_u128(12)),
                tool_name: "pdf".try_into().unwrap(),
            },
        ] {
            let id = CardId::Initial {
                holder: holder.clone(),
                declared_by,
            };
            assert_eq!(id.to_string().parse::<CardId>().unwrap(), id);
            assert!(initial_ids.insert(id.to_string()));
        }
    }
    // Independently encoded bytes: version 1, stored tag 0, then UUID 23.
    assert_eq!(
        CardId::Stored(Uuid::from_u128(23)).to_string(),
        "card_s_aeaaaaaaaaaaaaaaaaaaaaaaaaabo"
    );
    for payload in [
        vec![],
        vec![2, 0],
        vec![1, 1],
        vec![1, 0, 0],
        [vec![1, 0], vec![0; 17]].concat(),
    ] {
        let text = format!(
            "card_s_{}",
            data_encoding::BASE32_NOPAD.encode(&payload).to_lowercase()
        );
        assert!(text.parse::<CardId>().is_err(), "{text}");
    }
    let invalid_agent = CardId::Creation {
        entity: EntityRef::Agent {
            agent_id: AgentId(Uuid::from_u128(7)),
            fingerprint,
        },
        issuance: 3,
    };
    assert_eq!(
        invalid_agent.to_string().parse::<CardId>(),
        Err(CardIdError::Payload)
    );
}

#[test]
fn card_records_keep_metadata_outside_grant_text() {
    use crate::base_model::InvocationId;
    use crate::base_model::authority::{CardTokenId, SessionRef};
    let agent_id = AgentId::from_parts(7, 19);
    let fingerprint = AgentFingerprint(Uuid::from_u128(37));
    let text = format!("agent({agent_id}) @ {agent_id} : invoke : render");
    let mut grant: Grant = text.parse().unwrap();
    grant.agent_fingerprints.insert(agent_id, fingerprint);
    assert_eq!(grant.to_string(), text);
    let invocation = InvocationRef::Agent {
        agent_id,
        fingerprint,
        invocation_id: InvocationId(Uuid::from_u128(42)),
    };
    let conditions = vec![Condition::SourceNetworks(vec![
        "192.0.2.19/24".parse().unwrap(),
        "2001:db8::/32".parse().unwrap(),
    ])];
    let instant = "2026-11-30T12:00:00Z".parse().unwrap();
    let card = Card {
        id: CardId::Initial {
            holder: Pair::new("issuer", "holder"),
            declared_by: TypeOrTool::Tool {
                environment_id: crate::base_model::environment::EnvironmentId(Uuid::from_u128(11)),
                tool_name: "pdf".try_into().unwrap(),
            },
        },
        ancestors: (1..300)
            .map(|i| CardId::Stored(Uuid::from_u128(i)))
            .collect(),
        grants: vec![grant.clone()],
        except: vec![grant.clone()],
        conditions: conditions.clone(),
        bounds: vec![
            Bound::Time(instant),
            Bound::Agent {
                agent_id,
                fingerprint,
            },
            Bound::Invocation(invocation.clone()),
            Bound::SelfBound,
        ],
        token_permission: true,
        confinement: Some(invocation.clone()),
        revoked_at: Some(instant),
    };
    assert_json_and_binary_round_trip(&card);
    let mut updated = card.clone();
    updated.grants.clear();
    updated.except.clear();
    assert_eq!(updated.id.to_string(), card.id.to_string());
    assert_json_and_binary_round_trip(&CreationRecord {
        entity: EntityRef::Agent {
            agent_id,
            fingerprint,
        },
        issuance: 3,
        creator: Some(Pair::new("issuer", "creator")),
        creating_instance: Some(InvocationRef::Entity(
            crate::base_model::entity::EntityInvocationRef::new(
                crate::base_model::environment::EnvironmentId(Uuid::from_u128(11)),
                agent_id,
                fingerprint,
                crate::base_model::entity::AgentEntity::ToolMiddleware("audit".try_into().unwrap()),
                OplogIndex::from_u64(41),
            )
            .unwrap(),
        )),
        grants: vec![grant.clone()],
        except: vec![grant],
        bounds: card.bounds.clone(),
        conditions,
        token_permission: true,
        confinement: Some(invocation),
        revoked_at: Some(instant),
    });
    assert_json_and_binary_round_trip(&Token {
        id: CardTokenId(Uuid::from_u128(99)),
        value_hash: [13; 32],
        card: card.id,
        maker: None,
        expires_at: Some(instant),
        source_networks: vec!["192.0.2.0/24".parse().unwrap()],
        session: Some(SessionRef("session-42".into())),
        revoked_at: Some(instant),
    });
    assert_eq!(
        "192.0.2.19/24"
            .parse::<SourceNetwork>()
            .unwrap()
            .to_string(),
        "192.0.2.0/24"
    );
    for (text, printed) in [
        ("::ffff:10.0.0.5/104", "10.0.0.0/8"),
        ("::ffff:192.0.2.1/128", "192.0.2.1/32"),
        ("::fffe:0:0/96", "::fffe:0:0/96"),
        ("::/0", "::/0"),
    ] {
        assert_eq!(
            text.parse::<SourceNetwork>().unwrap().to_string(),
            printed,
            "{text}"
        );
    }
    assert!("192.0.2.1/33".parse::<SourceNetwork>().is_err());
    assert!(serde_json::from_str::<Condition>(r#"{"unknown": []}"#).is_err());
}

fn assert_json_and_binary_round_trip<T>(value: &T)
where
    T: serde::Serialize
        + serde::de::DeserializeOwned
        + desert_rust::BinarySerializer
        + desert_rust::BinaryDeserializer
        + PartialEq
        + std::fmt::Debug,
{
    assert_eq!(
        &serde_json::from_str::<T>(&serde_json::to_string(value).unwrap()).unwrap(),
        value
    );
    assert_eq!(
        &desert_rust::deserialize::<T>(&desert_rust::serialize_to_byte_vec(value).unwrap())
            .unwrap(),
        value
    );
}

#[test]
fn limits_refuse_recipients_in_positive_and_except_grants() {
    let grant: Grant = "filesystem(?agent) @ * : read : /data/**".parse().unwrap();
    let target = LimitTarget::Agent {
        agent_id: AgentId::from_parts(7, 19),
        fingerprint: AgentFingerprint(Uuid::from_u128(37)),
    };
    let limit = Limit::new(target.clone(), vec![grant.clone()], vec![grant.clone()]).unwrap();
    assert_eq!(limit.grants(), std::slice::from_ref(&grant));
    assert_eq!(limit.except(), std::slice::from_ref(&grant));
    assert_json_and_binary_round_trip(&limit);
    let restricted: Grant = "filesystem(?agent) @ ?agent : read : /data/**"
        .parse()
        .unwrap();
    for (grants, except) in [
        (vec![restricted.clone()], vec![grant.clone()]),
        (vec![grant], vec![restricted]),
    ] {
        assert_eq!(
            Limit::new(target.clone(), grants.clone(), except.clone()),
            Err(LimitError::Recipient)
        );
        let record = super::types::LimitRecord {
            target: target.clone(),
            grants,
            except,
        };
        assert!(serde_json::from_str::<Limit>(&serde_json::to_string(&record).unwrap()).is_err());
        assert!(
            desert_rust::deserialize::<Limit>(
                &desert_rust::serialize_to_byte_vec(&record).unwrap()
            )
            .is_err()
        );
    }
}

fn verb_names() -> std::collections::BTreeSet<&'static str> {
    crate::base_model::authority::Class::ALL
        .iter()
        .flat_map(|class| class.verbs())
        .map(|verb| verb.name())
        .collect()
}

#[test]
fn each_class_accepts_exactly_its_catalog_verbs() {
    use crate::base_model::authority::Class;
    for class in Class::ALL.iter().copied() {
        let own: Vec<_> = class.verbs().iter().map(|verb| verb.name()).collect();
        for verb in verb_names() {
            let text = format!("{}(/acme/**) @ * : {verb} : *", class.name());
            let unknown = matches!(text.parse::<Grant>(), Err(ParseError::UnknownVerb { .. }));
            assert_eq!(unknown, !own.contains(&verb), "{text}");
        }
    }
    for text in [
        "package(/acme) @ * : deploy :",
        "card(?env) @ * : derive : *",
        "secret(?env) @ * : mint : *",
        "agent(?env) @ * : cancel-invocation : *",
        "agent(?env) @ * : activate-plugin : *",
        "agent(?env) @ * : deactivate-plugin : *",
        "tool(?env) @ * : replay :",
        "tool(?env) @ * : exec :",
    ] {
        assert!(
            matches!(text.parse::<Grant>(), Err(ParseError::UnknownVerb { .. })),
            "{text}"
        );
    }
}

#[test]
fn removed_classes_do_not_parse() {
    for class in [
        "env",
        "config",
        "system",
        "account.token",
        "account.usage",
        "account.plugin",
        "account.tool-release",
        "account.tool-middleware-release",
        "account.oauth2-identity",
        "environment.plugin-grant",
        "environment.tool-grant",
        "environment.tool-middleware-grant",
        "environment.security-scheme",
        "environment.http-api-deployment",
        "environment.mcp-deployment",
        "environment.retry-policy",
        "environment.agent-secret",
        "environment.resource-definition",
    ] {
        assert_eq!(
            format!("{class}(/acme/**) @ * : view : *")
                .parse::<Grant>()
                .unwrap_err(),
            ParseError::UnknownClass(class.into())
        );
    }
}

#[test]
fn star_names_every_verb_except_the_named_only_verbs() {
    use crate::base_model::authority::{
        Class, NetworkVerb, PrincipalSecretVerb, SecretVerb, ToolVerb, Verb,
    };
    let named_only: Vec<Verb> = vec![
        NetworkVerb::ProveIdentity.into(),
        SecretVerb::View.into(),
        SecretVerb::Create.into(),
        SecretVerb::Update.into(),
        SecretVerb::Delete.into(),
        PrincipalSecretVerb::Update.into(),
        ToolVerb::View.into(),
    ];
    for class in Class::ALL.iter().copied() {
        for verb in class.verbs() {
            let expected = verb.name() != "limit" && !named_only.contains(&verb);
            assert_eq!(star_covers(verb), expected, "{verb}");
        }
    }

    let covered = |text: &str| -> Vec<&'static str> {
        let grant: Grant = text.parse().unwrap();
        grant
            .class()
            .verbs()
            .into_iter()
            .filter(|verb| grant.covers_verb(*verb))
            .map(|verb| verb.name())
            .collect()
    };
    assert_eq!(covered("network(?account) @ ?agent : * : *"), ["connect"]);
    assert_eq!(
        covered("principal-secret(?env) @ * : * : *"),
        ["hold", "reveal"]
    );
    assert_eq!(covered("secret(?env) @ ?agent : * : *"), ["hold", "reveal"]);
    assert_eq!(
        covered("tool(?env) @ * : * : *"),
        ["invoke", "interrupt", "resume", "close-webhook"]
    );
    assert!(covered("filesystem(?agent) @ ?agent : * : *").contains(&"mount"));
    assert!(!covered("agent(?env) @ ?agent : * : *").contains(&"limit"));
    assert!(covered("agent(?env) @ ?agent : * : *").contains(&"replay"));
    assert!(!covered("agent(?env) @ ?agent : * : *").contains(&"interrupt"));
    assert!(
        "agent(?env) @ ?agent : interrupt :"
            .parse::<Grant>()
            .is_err()
    );
    assert_eq!(
        covered("artifact(artifact-123) @ * : * :"),
        ["read", "unpublish"]
    );
    assert_eq!(covered("artifact(?env) @ * : * :"), ["unpublish", "view"]);

    let named: Grant = "network(?account) @ ?agent : prove-identity : *"
        .parse()
        .unwrap();
    assert!(named.covers_verb(NetworkVerb::ProveIdentity.into()));
    assert!(!named.covers_verb(NetworkVerb::Connect.into()));
    assert!(!named.covers_verb(ToolVerb::Invoke.into()));
}

#[cfg(feature = "full")]
#[test]
fn card_takes_a_sealed_webhook_id_as_an_exact_owner() {
    use crate::base_model::environment::EnvironmentId;
    use crate::base_model::sealed_id::{SealedId, SealedIdKind, SealedIdOwner, SealingKeyRing};
    let ring = SealingKeyRing::new([(1, [0x5a; 32])]).unwrap();
    let owner = SealedIdOwner::Agent {
        environment_id: EnvironmentId(Uuid::from_u128(5)),
        agent_id: AgentId::from_parts(7, 19),
        fingerprint: AgentFingerprint(Uuid::from_u128(37)),
    };
    let webhook = ring
        .seal(&SealedId::new(owner, SealedIdKind::Webhook, 3))
        .unwrap();

    let text = format!("card({webhook}) @ * : inspect : *");
    assert_eq!(text.parse::<Grant>().unwrap().to_string(), text);

    for owner in [
        "hook-1".to_string(),
        "webhook_hook1".to_string(),
        webhook[..webhook.len() - 1].to_string(),
        webhook.replacen("webhook_", "webhook-", 1),
    ] {
        let text = format!("card({owner}) @ * : inspect : *");
        assert!(
            matches!(text.parse::<Grant>(), Err(ParseError::InvalidOwner(_))),
            "{text}"
        );
    }
}

fn owner_error(text: &str) -> bool {
    matches!(
        text.parse::<Grant>(),
        Err(ParseError::InvalidOwnerForClass { .. })
    )
}

#[test]
fn classes_take_only_their_owner_forms() {
    let agent = AgentId::from_parts(7, 19).to_string();
    let promise = format!("{agent}/00000000-0000-0000-0000-000000000025/81");
    let invocation = "01890a5d-ac96-774b-bcce-b302099a8057";
    for text in [
        "package(/acme) @ * : publish :".to_string(),
        "package(?account) @ * : publish :".into(),
        "package(acme-tools/pdf) @ * : read :".into(),
        "package(acme-tools/pdf) @ * : attach-card :".into(),
        "package(/acme/**) @ * : de-publish :".into(),
        "card(?env) @ * : install : *".into(),
        "card(/acme/**) @ * : inspect : *".into(),
        format!("card({promise}) @ * : install : *"),
        format!("card({invocation}) @ * : install : *"),
        format!("invocation({invocation}) @ * : read :"),
        format!("invocation({agent}) @ * : cancel : *"),
        "invocation(?env/Support(*)) @ * : read : *".into(),
        "invocation(?env/pdf) @ * : read : *".into(),
        "invocation(?env) @ * : read : *".into(),
        "invocation(/acme/**) @ * : read : *".into(),
        "artifact(artifact-123) @ * : read :".into(),
        "artifact(?env) @ * : unpublish :".into(),
        "artifact(?env) @ * : view :".into(),
        "account.domain-registration(/acme) @ * : create : apps.example.com".into(),
        "account.domain-registration(?account) @ * : view : *".into(),
        "environment.domain-registration(/acme/**) @ * : create : shop.example.com".into(),
        "account(/) @ * : view-installation :".into(),
        "account(/**) @ * : view-installation :".into(),
        "oplog(?env/pdf) @ * : read : *".into(),
        "tool({ field: \"tools.search\" }) @ * : interrupt :".into(),
    ] {
        assert!(text.parse::<Grant>().is_ok(), "{text}");
    }
    for text in [
        "package(acme-tools/pdf) @ * : publish :",
        "package(/acme) @ * : read :",
        "package(?env) @ * : read :",
        "card(?agent) @ * : install : *",
        "card(?env/Support(*)) @ * : install : *",
        "invocation(/acme) @ * : read : *",
        "invocation({ self }) @ * : read : *",
        "artifact(artifact-123) @ * : view :",
        "artifact(?env) @ * : read :",
        "account.domain-registration(?env) @ * : create : apps.example.com",
        "account.domain-registration(/acme/-/shop/prod) @ * : create : apps.example.com",
        "account.domain-registration(?env/Support(*)) @ * : view : *",
        "environment.domain-registration(/acme) @ * : create : shop.example.com",
        "account(/acme) @ * : view-installation :",
        "account(/acme/**) @ * : view-installation :",
        "account(?account) @ * : view-installation :",
        "network(?env) @ * : connect : *",
        "secret(?agent) @ * : hold : *",
        "agent(?env/pdf) @ * : invoke : *",
        "tool(?env/Support(*)) @ * : invoke : *",
        "kv(?agent) @ * : read : *",
    ] {
        assert!(owner_error(text), "{text}");
    }

    for text in [
        "card(hook-1) @ * : install : *",
        "card(artifact-123) @ * : install : *",
        "invocation(01890A5D-AC96-774B-BCCE-B302099A8057) @ * : read :",
        "invocation({01890a5d-ac96-774b-bcce-b302099a8057}) @ * : read :",
    ] {
        assert!(
            matches!(text.parse::<Grant>(), Err(ParseError::InvalidOwner(_))),
            "{text}"
        );
    }

    let installation = crate::base_model::authority::AccountVerb::ViewInstallation.into();
    for (text, covers) in [
        ("account(/acme/**) @ * : * :", false),
        ("account(/acme) @ * : * :", false),
        ("account(/**) @ * : * :", true),
        ("account(/) @ * : * :", true),
    ] {
        let grant: Grant = text.parse().unwrap();
        assert_eq!(grant.covers_verb(installation), covers, "{text}");
    }
}

#[test]
fn the_tool_field_owner_belongs_only_to_the_tool_class() {
    use crate::base_model::authority::Class;
    for class in Class::ALL.iter().copied() {
        let text = format!("{}({{ field: \"orders\" }}) @ * : * : *", class.name());
        if class == Class::Tool {
            assert!(text.parse::<Grant>().is_ok(), "{text}");
        } else {
            assert!(owner_error(&text), "{text}");
        }
    }
    for verb in Class::Tool.verbs() {
        let text = format!(
            "tool({{ field: \"orders\" }}) @ ?agent : {} : *",
            verb.name()
        );
        assert!(text.parse::<Grant>().is_ok(), "{text}");
    }
}

#[test]
fn card_and_domain_resources_have_one_form_per_verb() {
    let card = CardId::Stored(Uuid::from_u128(23));
    let pair = "(\"https://login.acme.example\",\"subject-123\")";
    for (verb, resource, ok) in [
        ("revoke", card.to_string(), true),
        ("revoke", "*".to_string(), true),
        ("revoke", pair.to_string(), false),
        ("revoke", String::new(), false),
        ("revoke", "card-123".to_string(), false),
        ("inspect", card.to_string(), true),
        ("inspect", "*".to_string(), true),
        ("inspect", pair.to_string(), false),
        ("install", pair.to_string(), true),
        ("install", "*".to_string(), true),
        ("install", card.to_string(), false),
        ("install", String::new(), false),
        ("*", "*".to_string(), true),
        ("*", card.to_string(), false),
    ] {
        let text = format!("card(?env) @ * : {verb} : {resource}");
        let text = text.trim_end();
        match text.parse::<Grant>() {
            Ok(grant) => {
                assert!(ok, "{text}");
                assert_eq!(grant.to_string(), text);
            }
            Err(error) => assert!(
                !ok && matches!(error, ParseError::InvalidResource { .. }),
                "{text}: {error}"
            ),
        }
    }
    for (resource, ok) in [
        ("apps.example.com", true),
        ("*", true),
        ("*.apps.example.com", false),
        ("Apps.example.com", false),
        ("apps..example.com", false),
        ("-apps.example.com", false),
        ("localhost", false),
        ("10.0.0.1", false),
        ("", false),
    ] {
        let text = format!("account.domain-registration(/acme) @ * : create : {resource}");
        assert_eq!(text.trim_end().parse::<Grant>().is_ok(), ok, "{text}");
    }
    for prefix in [
        "environment.domain-registration(/acme/**) @ * : create",
        "domain(/acme/customer-1/**) @ * : publish",
    ] {
        for (resource, ok) in [
            ("api.example.com", true),
            ("*.shops.acme.com", true),
            ("localhost:9006", true),
            ("127.0.0.1", true),
            ("*", true),
            ("API.Example.com", false),
            ("api.example.com.", false),
            ("localhost:09006", false),
            ("localhost:99999", false),
        ] {
            let text = format!("{prefix} : {resource}");
            assert_eq!(text.parse::<Grant>().is_ok(), ok, "{text}");
        }
    }
}

#[test]
fn agent_and_tool_resources_are_validated_for_each_verb() {
    use crate::base_model::authority::Class;
    for class in [Class::Agent, Class::Tool] {
        let names = class.verbs().into_iter().map(|verb| verb.name());
        for verb in names.chain(["*"]) {
            let selects = matches!(
                (class, verb),
                (Class::Agent, "invoke" | "create") | (Class::Tool, "invoke")
            );
            let named = verb != "*";
            for (resource, ok) in [("*", true), ("render", selects), ("", named && !selects)] {
                let text = format!("{}(?env) @ * : {verb} : {resource}", class.name());
                let text = text.trim_end();
                match text.parse::<Grant>() {
                    Ok(grant) => {
                        assert!(ok, "{text}");
                        assert_eq!(grant.to_string(), text);
                    }
                    Err(error) => assert!(
                        !ok && matches!(error, ParseError::InvalidResource { .. }),
                        "{text}: {error}"
                    ),
                }
            }
        }
    }
}

#[test]
fn grant_new_refuses_an_empty_recipient_set() {
    use crate::base_model::authority::{Class, ToolVerb};
    let grant = |recipient| {
        Grant::new(
            Class::Tool,
            "?env".parse().unwrap(),
            recipient,
            Some(ToolVerb::Invoke.into()),
            ResourcePattern::Any,
        )
    };
    assert_eq!(
        grant(Recipient::Set(vec![])),
        Err(ParseError::InvalidRecipient("[]".into()))
    );
    for recipient in [Recipient::Any, "?agent".parse().unwrap()] {
        let grant = grant(recipient.clone()).unwrap();
        assert_eq!(grant.recipient(), &recipient);
    }
}

#[test]
fn grants_from_new_decode_or_new_refuses() {
    use crate::base_model::authority::{
        CardVerb, Class, EntityIdText, InvocationVerb, ToolVerb, Verb,
    };
    let invocation = "01890a5d-ac96-774b-bcce-b302099a8057";
    for (class, owner, verb, valid) in [
        (
            Class::Card,
            OwnerPattern::Entity(EntityIdText("wh_0123".into())),
            Some(Verb::Card(CardVerb::Inspect)),
            false,
        ),
        (
            Class::Invocation,
            OwnerPattern::Entity(EntityIdText("not-an-invocation".into())),
            Some(Verb::Invocation(InvocationVerb::Read)),
            false,
        ),
        (Class::Tool, OwnerPattern::ToolField(vec![]), None, false),
        (
            Class::Invocation,
            OwnerPattern::Entity(EntityIdText(invocation.into())),
            Some(Verb::Invocation(InvocationVerb::Read)),
            true,
        ),
        (
            Class::Tool,
            OwnerPattern::ToolField(vec!["tools".into(), "search".into()]),
            Some(Verb::Tool(ToolVerb::Invoke)),
            true,
        ),
    ] {
        let label = format!("{class:?} {owner:?}");
        match Grant::new(class, owner, Recipient::Any, verb, ResourcePattern::Any) {
            Ok(grant) => {
                assert!(valid, "{label}");
                assert_json_and_binary_round_trip(&grant);
            }
            Err(error) => assert!(
                !valid && matches!(error, ParseError::InvalidOwner(_)),
                "{label}: {error}"
            ),
        }
    }
}

fn tool(name: &str) -> crate::base_model::entity::AgentEntity {
    crate::base_model::entity::AgentEntity::Tool(name.try_into().unwrap())
}

fn middleware(name: &str) -> crate::base_model::entity::AgentEntity {
    crate::base_model::entity::AgentEntity::ToolMiddleware(name.try_into().unwrap())
}

fn entity_invocation(
    environment_id: crate::base_model::environment::EnvironmentId,
    agent_id: AgentId,
    fingerprint: AgentFingerprint,
    entity: crate::base_model::entity::AgentEntity,
    start: u64,
) -> InvocationRef {
    InvocationRef::Entity(
        crate::base_model::entity::EntityInvocationRef::new(
            environment_id,
            agent_id,
            fingerprint,
            entity,
            OplogIndex::from_u64(start),
        )
        .unwrap(),
    )
}

#[test]
fn entity_invocation_refs_refuse_a_zero_start_index() {
    use crate::base_model::entity::{AgentEntity, EntityInvocationRef};
    use crate::base_model::environment::EnvironmentId;
    let environment_id = EnvironmentId(Uuid::from_u128(11));
    let agent_id = AgentId::from_parts(7, 19);
    let fingerprint = AgentFingerprint(Uuid::from_u128(37));
    assert!(
        EntityInvocationRef::new(
            environment_id,
            agent_id,
            fingerprint,
            tool("search"),
            OplogIndex::NONE
        )
        .is_err()
    );
    let valid = entity_invocation(environment_id, agent_id, fingerprint, tool("search"), 1);
    assert_json_and_binary_round_trip(&valid);

    let mut json = serde_json::to_value(&valid).unwrap();
    json["Entity"]["start_index"] = serde_json::json!(0);
    assert!(serde_json::from_value::<InvocationRef>(json).is_err());

    #[derive(desert_rust::BinaryCodec)]
    #[desert(evolution())]
    struct SameFields {
        environment_id: EnvironmentId,
        agent_id: AgentId,
        fingerprint: AgentFingerprint,
        entity: AgentEntity,
        start_index: OplogIndex,
    }
    let encode = |start| {
        desert_rust::serialize_to_byte_vec(&SameFields {
            environment_id,
            agent_id,
            fingerprint,
            entity: tool("search"),
            start_index: OplogIndex::from_u64(start),
        })
        .unwrap()
    };
    assert!(desert_rust::deserialize::<EntityInvocationRef>(&encode(1)).is_ok());
    assert!(desert_rust::deserialize::<EntityInvocationRef>(&encode(0)).is_err());

    // The start index is the last eight bytes before the four issuance bytes.
    let id = CardId::Creation {
        entity: EntityRef::Invocation(valid),
        issuance: 2,
    };
    let text = id.to_string();
    let payload = text.strip_prefix("card_c_").unwrap();
    let mut bytes = data_encoding::BASE32_NOPAD
        .decode(payload.to_ascii_uppercase().as_bytes())
        .unwrap();
    let start = bytes.len() - 12;
    assert_eq!(bytes[start..start + 8], 1_u64.to_be_bytes());
    bytes[start..start + 8].copy_from_slice(&0_u64.to_be_bytes());
    let zero = format!(
        "card_c_{}",
        data_encoding::BASE32_NOPAD
            .encode(&bytes)
            .to_ascii_lowercase()
    );
    assert_eq!(zero.parse::<CardId>(), Err(CardIdError::Payload));
}

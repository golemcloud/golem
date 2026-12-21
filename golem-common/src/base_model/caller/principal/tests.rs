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

use super::{
    AccountAuthentication, AccountPrincipal, AgentPrincipal, Caller, Claims, ClaimsError, Kind,
    Pair, Principal, PrincipalRef, TokenProvenance, ToolPrincipal, UserPrincipal,
};
use crate::base_model::account::AccountId;
use crate::base_model::agent::AgentTypeName;
use crate::base_model::environment::EnvironmentId;
use crate::base_model::tool::ToolName;
use crate::base_model::{AgentFingerprint, AgentId, Timestamp};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fmt::Write;
use test_r::test;
use uuid::Uuid;

const ISSUER: &str = "https://id.golem.acme.example";
const AGENT_ID: &str = "0f3a5c21-8d4e-8b6f-9a1c-2e7d4b6a9c10";
const FINGERPRINT: &str = "9b2d4e6f-1a3c-4d5e-8f70-6a8b9c0d1e2f";
const ENVIRONMENT: &str = "5e7f9a1b-2c3d-4e5f-8a6b-7c8d9e0f1a2b";
const ACCOUNT: &str = "3c4d5e6f-7a8b-4c9d-8e0f-1a2b3c4d5e6f";

fn uuid(text: &str) -> Uuid {
    Uuid::parse_str(text).unwrap()
}

fn claims(json: &str) -> Claims {
    Claims::from_json(json.to_string()).unwrap()
}

fn user_with(issuer: &str, subject: &str, claim_set: &str, authenticated_at: u64) -> Principal {
    Principal::User(UserPrincipal {
        pair: Pair::new(issuer, subject),
        claims: claims(claim_set),
        authenticated_at: Timestamp::from(authenticated_at),
    })
}

fn user(issuer: &str, subject: &str) -> Principal {
    user_with(issuer, subject, "{}", 1_794_230_000_000)
}

fn agent(fingerprint: &str) -> AgentPrincipal {
    AgentPrincipal {
        issuer: ISSUER.to_string(),
        agent_id: uuid(AGENT_ID),
        address: AgentId(uuid(AGENT_ID)),
        fingerprint: AgentFingerprint(uuid(fingerprint)),
        agent_type: AgentTypeName("Analyst".to_string()),
        environment_id: EnvironmentId(uuid(ENVIRONMENT)),
    }
}

fn account() -> AccountPrincipal {
    AccountPrincipal {
        issuer: ISSUER.to_string(),
        account_id: AccountId(uuid(ACCOUNT)),
        authentication: AccountAuthentication::ApiToken,
    }
}

fn tool(name: &str) -> ToolPrincipal {
    ToolPrincipal {
        issuer: ISSUER.to_string(),
        environment_id: EnvironmentId(uuid(ENVIRONMENT)),
        tool_name: ToolName::try_from(name).unwrap(),
    }
}

#[test]
fn starter_authority_distinguishes_users_of_the_same_tool() {
    let alice = Caller::entry(user(ISSUER, "alice"));
    let bob = Caller::entry(user(ISSUER, "bob"));
    let alice_tool = alice.propagate(Principal::Tool(tool("report")));
    assert!(alice_tool.is_same_starter(&alice_tool));
    assert!(!alice_tool.is_same_starter(&bob.propagate(Principal::Tool(tool("report")))));
    assert!(!alice_tool.is_same_starter(&alice.propagate(Principal::Tool(tool("audit")))));
    assert!(alice.is_same_starter(&Caller::entry(user_with(
        ISSUER,
        "alice",
        "{\"role\":\"new\"}",
        42
    ))));
    let anonymous_tool = Caller::anonymous().propagate(Principal::Tool(tool("report")));
    assert!(!anonymous_tool.is_same_starter(&anonymous_tool));
    assert!(!Caller::anonymous().is_same_starter(&Caller::anonymous()));
}

#[test]
fn pairs_that_differ_in_case_trailing_slash_or_normalization_are_different_principals() {
    let issuer = "https://login.acme.example";
    let subject = "\u{e9}l\u{e8}ve";
    let principal = user(issuer, subject);
    assert!(principal.equals(&user(issuer, subject)));
    let own_ref = principal.principal_ref().unwrap();
    assert!(principal.equals_ref(&own_ref));
    assert!(principal.equals_ref(&PrincipalRef::new(Pair::new(issuer, subject))));

    let variants = [
        user("https://Login.acme.example", subject),
        user("https://login.acme.example/", subject),
        user(issuer, "\u{c9}L\u{c8}VE"),
        user(issuer, "e\u{301}le\u{300}ve"),
    ];
    for variant in &variants {
        assert!(!principal.equals(variant), "{variant:?}");
        assert!(!variant.equals(&principal), "{variant:?}");
        assert_ne!(principal.principal_ref(), variant.principal_ref());
        // The comparison against a stored reference is as exact as the pair comparison.
        let variant_ref = variant.principal_ref().unwrap();
        assert!(!principal.equals_ref(&variant_ref), "{variant:?}");
        assert!(variant.equals_ref(&variant_ref), "{variant:?}");
        assert!(!variant.equals_ref(&own_ref), "{variant:?}");
        assert_ne!(
            principal.principal_ref().unwrap().to_string(),
            variant.principal_ref().unwrap().to_string()
        );
    }
}

#[test]
fn anonymous_equals_nothing_not_even_anonymous() {
    let anonymous = Principal::Anonymous;
    let someone = user("https://login.acme.example", "u-123");

    assert_eq!(anonymous.kind(), Kind::Anonymous);
    assert_eq!(anonymous.pair(), None);
    assert_eq!(anonymous.principal_ref(), None);
    assert!(!anonymous.equals(&anonymous));
    assert!(!anonymous.equals(&Principal::Anonymous));
    assert!(!anonymous.equals(&someone));
    assert!(!someone.equals(&anonymous));
    assert!(someone.equals(&someone));

    // No reference matches an anonymous principal, including one with empty parts.
    let references = [
        PrincipalRef::new(Pair::new("", "")),
        PrincipalRef::new(Pair::new("https://login.acme.example", "u-123")),
        PrincipalRef::new(Pair::new("https://login.acme.example", "")),
        PrincipalRef::new(Pair::new("", "u-123")),
        PrincipalRef::new(Pair::new("anonymous", "anonymous")),
    ];
    for reference in &references {
        assert!(!anonymous.equals_ref(reference), "{reference:?}");
    }
    assert!(someone.equals_ref(&references[1]));
    assert!(!someone.equals_ref(&references[0]));
}

#[test]
fn kind_claims_and_authentication_time_never_take_part_in_equality() {
    let agent = agent(FINGERPRINT);
    let pair = agent.pair();
    let agent = Principal::Agent(agent);
    let user_with_the_agent_pair = user_with(
        &pair.issuer,
        &pair.subject,
        r#"{"groups":["admins"]}"#,
        1_794_239_999_000,
    );
    assert!(agent.equals(&user_with_the_agent_pair));
    assert!(agent.equals_ref(&PrincipalRef::new(pair.clone())));
    assert!(!agent.equals_ref(&PrincipalRef::new(Pair::new(ISSUER, "account:x"))));

    let signed_in_once = user_with("https://login.acme.example", "u-1", "{}", 1);
    let signed_in_again = user_with(
        "https://login.acme.example",
        "u-1",
        r#"{"email":"new@acme.example"}"#,
        2,
    );
    assert!(signed_in_once.equals(&signed_in_again));
}

#[test]
fn each_golem_principal_has_its_kind_and_its_pair_under_its_issuer() {
    let account = Principal::Account(account());
    assert_eq!(account.kind(), Kind::Account);
    assert_eq!(
        account.pair(),
        Some(Pair::new(ISSUER, format!("account:{ACCOUNT}")))
    );

    let agent = Principal::Agent(agent(FINGERPRINT));
    assert_eq!(agent.kind(), Kind::Agent);
    assert_eq!(
        agent.principal_ref(),
        Some(PrincipalRef::new(Pair::new(
            ISSUER,
            format!("agent:{AGENT_ID}/{FINGERPRINT}")
        )))
    );

    let tool = Principal::Tool(tool("report"));
    assert_eq!(tool.kind(), Kind::Tool);
    assert_eq!(
        tool.pair(),
        Some(Pair::new(ISSUER, format!("tool:{ENVIRONMENT}/report")))
    );

    let person = user("https://login.acme.example", "u-123");
    assert_eq!(person.kind(), Kind::User);
    assert_eq!(
        person.pair(),
        Some(Pair::new("https://login.acme.example", "u-123"))
    );
}

/// A claim set of at least `min_len` bytes, with nested values and with spellings that a parsed
/// and re-encoded JSON value would change: key order, number forms, escapes and spaces.
fn large_claim_set(min_len: usize) -> String {
    let mut json = String::from(
        r#"{"sub":"u-123","z-first":1,"a-second":1.0,"big":123456789012345678901234567890,"exponent":1E3,"escaped":"\u00e9\/","spaced" : [ 1 , 2 ],"groups":["#,
    );
    let mut index = 0;
    while json.len() < min_len {
        if index > 0 {
            json.push(',');
        }
        write!(
            json,
            r#"{{"name":"group-{index}","nested":{{"level":[{index},{{"deep":[true,null,-0.5e-3,"\u0001"]}}]}}}}"#
        )
        .unwrap();
        index += 1;
    }
    json.push_str("]}");
    json
}

#[test]
fn a_512_kib_claim_set_with_nested_values_round_trips_byte_for_byte() {
    let claim_set = large_claim_set(512 * 1024);
    assert!(claim_set.len() >= 512 * 1024);
    let person = Principal::User(UserPrincipal {
        pair: Pair::new("https://login.acme.example", "u-123"),
        claims: Claims::from_json(claim_set.clone()).unwrap(),
        authenticated_at: Timestamp::from(1_794_230_000_000),
    });
    let caller = Caller {
        original: person.clone(),
        immediate: person,
        tokens: Vec::new(),
    };

    let serialized = serde_json::to_vec(&caller).unwrap();
    let read_back: Caller = serde_json::from_slice(&serialized).unwrap();
    for principal in [&read_back.original, &read_back.immediate] {
        match principal {
            Principal::User(user) => assert!(user.claims.as_json() == claim_set),
            other => panic!("expected a user, got {other:?}"),
        }
    }
    assert!(serde_json::to_vec(&read_back).unwrap() == serialized);
}

#[test]
fn a_claim_set_is_one_json_object() {
    for not_an_object in [
        "",
        "[]",
        "1",
        "\"text\"",
        "null",
        "{",
        "{}{}",
        "{\"a\":1} x",
    ] {
        assert!(
            Claims::from_json(not_an_object.to_string()).is_err(),
            "accepted {not_an_object:?}"
        );
    }
    assert_eq!(claims("{}").as_json(), "{}");
    assert_eq!(claims(r#"{"b":1,"a":2}"#).as_json(), r#"{"b":1,"a":2}"#);

    let user_with_list_claims = r#"{"user":{"pair":{"issuer":"i","subject":"s"},"claims":[1],"authenticatedAt":"2026-11-09T10:00:00Z"}}"#;
    assert!(serde_json::from_str::<Principal>(user_with_list_claims).is_err());
}

#[test]
fn a_claim_set_with_a_duplicate_member_name_is_refused() {
    for (duplicate, name) in [
        (r#"{"sub":"alice","sub":"mallory"}"#, "sub"),
        (r#"{"address":{"city":"Pune","city":"Oslo"}}"#, "city"),
        (r#"{"groups":[{"id":1},{"id":2,"id":3}]}"#, "id"),
        (r#"{"a/b":1,"a\/b":2}"#, "a/b"),
    ] {
        assert_eq!(
            Claims::from_json(duplicate.to_string()).unwrap_err(),
            ClaimsError::DuplicateName(name.to_string()),
            "{duplicate}"
        );
        let user = format!(
            r#"{{"user":{{"pair":{{"issuer":"i","subject":"s"}},"claims":{duplicate},"authenticatedAt":"2026-11-09T10:00:00Z"}}}}"#
        );
        assert!(
            serde_json::from_str::<Principal>(&user).is_err(),
            "{duplicate}"
        );
    }

    // One name in different objects is not a duplicate, and numbers are never read as numbers.
    for unique in [
        r#"{"a":{"x":1},"b":{"x":2},"c":[{"x":3},{"x":4}]}"#,
        r#"{"x":1e400,"y":123456789012345678901234567890}"#,
    ] {
        assert_eq!(claims(unique).as_json(), unique);
    }
}

#[test]
fn a_deeply_nested_claim_set_is_read_without_deep_recursion() {
    let depth = 100_000;
    let nested = format!("{{\"d\":{}1{}}}", "[".repeat(depth), "]".repeat(depth));
    let repeated = format!(
        "{{\"d\":{}{{\"a\":1,\"a\":2}}{}}}",
        "[".repeat(depth / 2),
        "]".repeat(depth / 2)
    );

    let (read, refused) = std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || {
            let read = Claims::from_json(nested.clone()).map(|claims| claims.as_json() == nested);
            let refused = Claims::from_json(repeated).unwrap_err();
            (read, refused)
        })
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(read, Ok(true));
    assert_eq!(refused, ClaimsError::DuplicateName("a".to_string()));
}

#[test]
fn a_lone_surrogate_is_refused_in_a_name_and_in_a_value() {
    let bs = '\\';
    let lone_high = format!("{bs}ud800");
    let lone_low = format!("{bs}udc00");
    for json in [
        format!("{{\"{lone_high}\":1}}"),
        format!("{{\"a\":\"{lone_high}\"}}"),
        format!("{{\"a\":[1,[\"{lone_high}\"]]}}"),
        format!("{{\"a\":[{{\"{lone_high}\":1}}]}}"),
        format!("{{\"{lone_low}\":1}}"),
        format!("{{\"a\":\"x{lone_low}\"}}"),
        format!("{{\"a\":\"{lone_high}x\"}}"),
    ] {
        assert_eq!(
            Claims::from_json(json.clone()).unwrap_err(),
            ClaimsError::LoneSurrogate,
            "{json}"
        );
    }

    let pair = format!("{bs}ud83d{bs}ude00");
    let accepted = format!("{{\"{pair}\":\"{pair}\",\"q\":\"{bs}{bs}\"}}");
    assert_eq!(claims(&accepted).as_json(), accepted);
}

fn collect_field_names(value: &Value, names: &mut BTreeSet<String>) {
    match value {
        Value::Object(fields) => {
            for (name, field) in fields {
                names.insert(name.clone());
                // A claim set is the provider's data, not a field of the model.
                if name != "claims" {
                    collect_field_names(field, names);
                }
            }
        }
        Value::Array(items) => items
            .iter()
            .for_each(|item| collect_field_names(item, names)),
        _ => {}
    }
}

/// Reads every field of every struct reachable from a `Caller`, with no `..` and no wildcard
/// arm. A new field or variant stops this from compiling: add it here, and extend the allow-list
/// of serialized names in the test below, only after checking that it holds no credential.
fn visit_every_field(caller: &Caller) {
    let Caller {
        original,
        immediate,
        tokens,
    } = caller;
    for principal in [original, immediate] {
        match principal {
            Principal::User(user) => {
                let UserPrincipal {
                    pair,
                    claims: _,
                    authenticated_at: _,
                } = user;
                let Pair {
                    issuer: _,
                    subject: _,
                } = pair;
            }
            Principal::Account(account) => {
                let AccountPrincipal {
                    issuer: _,
                    account_id: _,
                    authentication,
                } = account;
                match authentication {
                    AccountAuthentication::ApiToken
                    | AccountAuthentication::BootstrapToken
                    | AccountAuthentication::SignIn => {}
                }
            }
            Principal::Agent(agent) => {
                let AgentPrincipal {
                    issuer: _,
                    agent_id: _,
                    address: _,
                    fingerprint: _,
                    agent_type: _,
                    environment_id: _,
                } = agent;
            }
            Principal::Tool(tool) => {
                let ToolPrincipal {
                    issuer: _,
                    environment_id: _,
                    tool_name: _,
                } = tool;
            }
            Principal::Anonymous => {}
        }
    }
    for token in tokens {
        let TokenProvenance { id: _, maker } = token;
        // `PrincipalRef` wraps a private `Pair`, so it is read through its accessor, which
        // returns the same `Pair` that is destructured above.
        if let Some(maker) = maker {
            let Pair {
                issuer: _,
                subject: _,
            } = maker.pair();
        }
    }
}

#[test]
fn a_serialized_caller_has_no_token_value_cookie_key_or_proof_field() {
    let maker = PrincipalRef::new(Pair::new("https://login.acme.example", "u-456"));
    // Every `Option` is `Some` in at least one caller, so that a field that is skipped when
    // empty still shows up in the serialized form.
    let callers = [
        Caller {
            original: user_with(
                "https://login.acme.example",
                "u-123",
                r#"{"token":"claims are data"}"#,
                1,
            ),
            immediate: Principal::Agent(agent(FINGERPRINT)),
            tokens: vec![
                TokenProvenance {
                    id: uuid("1d2e3f4a-5b6c-4d7e-8f9a-0b1c2d3e4f5a"),
                    maker: Some(maker),
                },
                TokenProvenance {
                    id: uuid("2e3f4a5b-6c7d-4e8f-9a0b-1c2d3e4f5a6b"),
                    maker: None,
                },
            ],
        },
        Caller {
            original: Principal::Account(account()),
            immediate: Principal::Tool(tool("report")),
            tokens: Vec::new(),
        },
        Caller {
            original: Principal::Anonymous,
            immediate: Principal::Anonymous,
            tokens: Vec::new(),
        },
    ];
    for caller in &callers {
        visit_every_field(caller);
    }

    let mut names = BTreeSet::new();
    for caller in &callers {
        collect_field_names(&serde_json::to_value(caller).unwrap(), &mut names);
    }

    // Every field that a caller serializes. A new field fails this test, so that a credential
    // never joins the caller unnoticed.
    let expected: BTreeSet<String> = [
        "original",
        "immediate",
        "tokens",
        "id",
        "maker",
        "user",
        "account",
        "agent",
        "tool",
        "pair",
        "issuer",
        "subject",
        "claims",
        "authenticatedAt",
        "accountId",
        "authentication",
        "agentId",
        "address",
        "fingerprint",
        "agentType",
        "environmentId",
        "toolName",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert_eq!(names, expected);

    for name in &names {
        let name = name.to_lowercase();
        for credential in [
            "secret", "cookie", "key", "proof", "password", "bearer", "jwt",
        ] {
            assert!(!name.contains(credential), "field `{name}`");
        }
        assert!(
            name == "tokens" || !name.contains("token"),
            "field `{name}`"
        );
    }
}

#[test]
fn caller_digest_is_the_same_only_for_the_same_record() {
    let ana = Caller::entry(user("https://login.acme.example/", "ana"));
    assert_eq!(ana.digest(), ana.clone().digest());
    assert_ne!(
        ana.digest(),
        Caller::entry(user("https://login.acme.example/", "ben")).digest()
    );
    // A new sign-in of the same user has new claims, so it is another record.
    assert_ne!(
        ana.digest(),
        Caller::entry(user_with(
            "https://login.acme.example/",
            "ana",
            r#"{"iat":1794230000}"#,
            1_794_230_000_000
        ))
        .digest()
    );
    assert_ne!(ana.digest(), Caller::anonymous().digest());
}

#[test]
fn removing_claims_keeps_the_pair_and_the_authentication_time() {
    use crate::base_model::caller::test_support::{every_principal, sample_caller};

    for principal in every_principal() {
        let mut without = principal.clone();
        let removed = without.remove_claims();
        match (&principal, &without) {
            (Principal::User(before), Principal::User(after)) => {
                assert!(removed);
                assert_eq!(after.claims.as_json(), "{}");
                assert_eq!(after.pair, before.pair);
                assert_eq!(after.authenticated_at, before.authenticated_at);
                assert!(
                    !without.clone().remove_claims(),
                    "nothing is left to remove"
                );
            }
            _ => {
                assert!(!removed, "{principal:?} holds no claims");
                assert!(without.same_record(&principal));
            }
        }
    }

    let mut caller = sample_caller();
    assert!(caller.remove_claims());
    assert!(caller.original.same_record(&Principal::User(UserPrincipal {
        pair: Pair::new("https://idp.example/", "user-1"),
        claims: Claims::empty(),
        authenticated_at: "2026-01-02T03:04:05.678Z".parse::<Timestamp>().unwrap(),
    })));
    assert!(caller.immediate.same_record(&sample_caller().immediate));
    assert_eq!(caller.tokens, sample_caller().tokens);
}

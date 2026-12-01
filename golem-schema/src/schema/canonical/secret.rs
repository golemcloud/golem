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

//! Canonical encoding for [`SecretValuePayload`] (opaque snapshot only).
//!
//! - Text form: `secret:<json-snapshot>`. The `secret:` prefix is required on
//!   both encode and decode.
//! - JSON form includes `secretId`, `environmentId`, `owner` and `resolvedAt`
//!   with optional `configKey` and `category`. Both IDs are hyphenated UUID strings.

use crate::schema::canonical::error::ParseError;
use crate::schema::schema_value::{SecretOwner, SecretValuePayload};
use serde_json::{Map, Value};

const TEXT_PREFIX: &str = "secret:";

pub fn to_text(payload: &SecretValuePayload) -> Result<String, ParseError> {
    let json = to_json(payload)?;
    Ok(format!("{TEXT_PREFIX}{json}"))
}

pub fn from_text(s: &str) -> Result<SecretValuePayload, ParseError> {
    if s.is_empty() {
        return Err(ParseError::Empty);
    }
    let rest = s
        .strip_prefix(TEXT_PREFIX)
        .ok_or_else(|| ParseError::BadFormat("missing 'secret:' prefix".into()))?;
    if rest.is_empty() {
        return Err(ParseError::Empty);
    }
    let value = serde_json::from_str(rest).map_err(|e| ParseError::BadFormat(e.to_string()))?;
    from_json(&value)
}

pub fn to_json(payload: &SecretValuePayload) -> Result<Value, ParseError> {
    let mut obj = Map::new();
    obj.insert(
        "secretId".to_string(),
        Value::String(payload.secret_id.to_string()),
    );
    obj.insert(
        "environmentId".to_string(),
        Value::String(payload.environment_id.uuid.hyphenated().to_string()),
    );
    obj.insert(
        "owner".to_string(),
        serde_json::to_value(&payload.owner).map_err(|e| ParseError::BadFormat(e.to_string()))?,
    );
    if let Some(config_key) = &payload.config_key {
        obj.insert(
            "configKey".to_string(),
            Value::Array(config_key.iter().cloned().map(Value::String).collect()),
        );
    }
    obj.insert(
        "resolvedAt".to_string(),
        Value::String(payload.resolved_at.to_string()),
    );
    if let Some(category) = &payload.category {
        obj.insert("category".to_string(), Value::String(category.clone()));
    }
    Ok(Value::Object(obj))
}

pub fn from_json(value: &Value) -> Result<SecretValuePayload, ParseError> {
    let obj = value.as_object().ok_or(ParseError::TypeField {
        expected: "object",
        field: None,
    })?;
    let secret_id = obj
        .get("secretId")
        .ok_or(ParseError::MissingField("secretId"))?
        .as_str()
        .ok_or(ParseError::TypeField {
            expected: "string",
            field: Some("secretId"),
        })?
        .parse()
        .map_err(|e: uuid::Error| ParseError::BadFormat(e.to_string()))?;
    let environment_id = obj
        .get("environmentId")
        .ok_or(ParseError::MissingField("environmentId"))?
        .as_str()
        .ok_or(ParseError::TypeField {
            expected: "string",
            field: Some("environmentId"),
        })?
        .parse::<uuid::Uuid>()
        .map_err(|e| ParseError::BadFormat(e.to_string()))?
        .into();
    let owner_value = obj.get("owner").ok_or(ParseError::MissingField("owner"))?;
    let owner = serde_json::from_value(owner_value.clone())
        .map_err(|e| ParseError::BadFormat(e.to_string()))?;
    for key in owner_value
        .as_object()
        .ok_or(ParseError::TypeField {
            expected: "object",
            field: Some("owner"),
        })?
        .keys()
    {
        let allowed = match owner {
            SecretOwner::Environment => key == "kind",
            SecretOwner::Agent { .. } => {
                matches!(key.as_str(), "kind" | "agentId" | "fingerprint")
            }
            SecretOwner::Tool { .. } => matches!(key.as_str(), "kind" | "toolName"),
        };
        if !allowed {
            return Err(ParseError::ExtraField(format!("owner.{key}")));
        }
    }
    let config_key = match obj.get("configKey") {
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .map(|v| {
                    v.as_str().map(str::to_string).ok_or(ParseError::TypeField {
                        expected: "string",
                        field: Some("configKey"),
                    })
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Some(_) => {
            return Err(ParseError::TypeField {
                expected: "array",
                field: Some("configKey"),
            });
        }
        None => None,
    };
    let resolved_at = obj
        .get("resolvedAt")
        .ok_or(ParseError::MissingField("resolvedAt"))?
        .as_str()
        .ok_or(ParseError::TypeField {
            expected: "string",
            field: Some("resolvedAt"),
        })?
        .parse::<jiff::Timestamp>()
        .map_err(|e| ParseError::BadFormat(e.to_string()))?;
    let category = match obj.get("category") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(ParseError::TypeField {
                expected: "string",
                field: Some("category"),
            });
        }
        None => None,
    };
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "secretId" | "environmentId" | "owner" | "configKey" | "resolvedAt" | "category"
        ) {
            return Err(ParseError::ExtraField(key.clone()));
        }
    }
    Ok(SecretValuePayload {
        secret_id,
        environment_id,
        owner,
        config_key,
        resolved_at,
        category,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use test_r::test;

    fn payload_strategy() -> impl Strategy<Value = SecretValuePayload> {
        (
            any::<u128>(),
            prop::option::of(prop::collection::vec("[A-Za-z0-9_-]{1,12}", 0..3)),
            prop::option::of("[A-Za-z0-9_-]{1,12}"),
            0u8..3,
        )
            .prop_map(
                |(id, config_key, category, owner_kind)| SecretValuePayload {
                    secret_id: uuid::Uuid::from_u128(id),
                    environment_id: uuid::Uuid::from_u128(id.rotate_left(17)).into(),
                    owner: match owner_kind {
                        0 => crate::schema::schema_value::SecretOwner::Environment,
                        1 => crate::schema::schema_value::SecretOwner::Agent {
                            agent_id: uuid::Uuid::from_u128(id.rotate_left(7)),
                            fingerprint: uuid::Uuid::from_u128(id.rotate_left(31)),
                        },
                        _ => crate::schema::schema_value::SecretOwner::Tool {
                            tool_name: "audit".into(),
                        },
                    },
                    config_key,
                    resolved_at: jiff::Timestamp::new(1_700_000_000, 0).unwrap(),
                    category,
                },
            )
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn text_round_trip(p in payload_strategy()) {
            let s = to_text(&p).expect("to_text");
            let back = from_text(&s).expect("from_text");
            prop_assert_eq!(back, p);
        }

        #[test]
        fn json_round_trip(p in payload_strategy()) {
            let j = to_json(&p).expect("to_json");
            let back = from_json(&j).expect("from_json");
            prop_assert_eq!(back, p);
        }

        #[cfg(feature = "protobuf")]
        #[test]
        fn protobuf_round_trip(p in payload_strategy()) {
            let value = crate::schema::schema_value::SchemaValue::Secret(p);
            let encoded = crate::proto::golem::schema::SchemaValue::try_from(value.clone()).expect("to_proto");
            let decoded = crate::schema::schema_value::SchemaValue::try_from(encoded).expect("from_proto");
            prop_assert_eq!(decoded, value);
        }
    }

    #[test]
    fn empty_text_rejected() {
        assert_eq!(from_text(""), Err(ParseError::Empty));
    }

    #[test]
    fn missing_prefix_rejected() {
        assert!(matches!(from_text("plain"), Err(ParseError::BadFormat(_))));
    }

    #[test]
    fn prefix_only_rejected() {
        assert_eq!(from_text("secret:"), Err(ParseError::Empty));
    }

    #[test]
    fn json_wrong_type() {
        assert_eq!(
            from_json(&Value::String("x".into())),
            Err(ParseError::TypeField {
                expected: "object",
                field: None,
            })
        );
    }

    #[test]
    fn json_missing_field() {
        assert_eq!(
            from_json(&serde_json::json!({})),
            Err(ParseError::MissingField("secretId"))
        );
    }

    #[test]
    fn json_extra_field_rejected() {
        let v = serde_json::json!({
            "secretId": uuid::Uuid::nil().to_string(),
            "environmentId": uuid::Uuid::nil().to_string(),
            "owner": { "kind": "environment" },
            "resolvedAt": "1970-01-01T00:00:00Z",
            "extra": true
        });
        assert_eq!(from_json(&v), Err(ParseError::ExtraField("extra".into())));
    }

    #[test]
    fn json_wrong_secret_id_type_rejected() {
        let v = serde_json::json!({ "secretId": 42 });
        assert_eq!(
            from_json(&v),
            Err(ParseError::TypeField {
                expected: "string",
                field: Some("secretId"),
            })
        );
    }

    #[test]
    fn json_identity_shape_and_strict_nested_owner() {
        use crate::schema::schema_value::SecretOwner;
        let payload = SecretValuePayload {
            secret_id: uuid::Uuid::from_u128(1),
            environment_id: uuid::Uuid::from_u128(2).into(),
            owner: SecretOwner::Agent {
                agent_id: uuid::Uuid::from_u128(3),
                fingerprint: uuid::Uuid::from_u128(4),
            },
            config_key: None,
            resolved_at: jiff::Timestamp::UNIX_EPOCH,
            category: None,
        };
        let expected = serde_json::json!({
            "secretId": "00000000-0000-0000-0000-000000000001",
            "environmentId": "00000000-0000-0000-0000-000000000002",
            "owner": {
                "kind": "agent",
                "agentId": "00000000-0000-0000-0000-000000000003",
                "fingerprint": "00000000-0000-0000-0000-000000000004"
            },
            "resolvedAt": "1970-01-01T00:00:00Z"
        });
        assert_eq!(to_json(&payload).unwrap(), expected);
        assert_eq!(from_json(&expected).unwrap(), payload);
        assert_eq!(
            serde_json::to_value(&payload.owner).unwrap(),
            expected["owner"]
        );

        let tool = SecretValuePayload {
            owner: SecretOwner::Tool {
                tool_name: "audit".into(),
            },
            ..payload.clone()
        };
        let mut expected_tool = expected.clone();
        expected_tool["owner"] = serde_json::json!({"kind": "tool", "toolName": "audit"});
        assert_eq!(to_json(&tool).unwrap(), expected_tool);
        assert_eq!(from_json(&expected_tool).unwrap(), tool);
        assert_eq!(
            serde_json::to_value(&tool.owner).unwrap(),
            expected_tool["owner"]
        );

        let mut object_environment = expected.clone();
        object_environment["environmentId"] = serde_json::json!({
            "uuid": "00000000-0000-0000-0000-000000000002"
        });
        assert_eq!(
            from_json(&object_environment),
            Err(ParseError::TypeField {
                expected: "string",
                field: Some("environmentId"),
            })
        );
        for owner in [
            serde_json::json!({"kind": "environment", "toolName": "unexpected"}),
            serde_json::json!({"kind": "agent", "agentId": uuid::Uuid::nil(), "fingerprint": uuid::Uuid::nil(), "extra": true}),
            serde_json::json!({"kind": "tool", "toolName": "audit", "agentId": uuid::Uuid::nil()}),
            serde_json::json!({"kind": "agent", "agentId": uuid::Uuid::nil()}),
            serde_json::json!({"kind": "agent", "agent_id": uuid::Uuid::nil(), "fingerprint": uuid::Uuid::nil()}),
            serde_json::json!({"kind": "tool", "tool_name": "audit"}),
            serde_json::json!({"kind": "agent", "agentId": uuid::Uuid::nil(), "agent_id": uuid::Uuid::nil(), "fingerprint": uuid::Uuid::nil()}),
            serde_json::json!({"kind": "tool", "toolName": "audit", "tool_name": "audit"}),
        ] {
            let mut invalid = expected.clone();
            invalid["owner"] = owner;
            assert!(
                from_json(&invalid).is_err(),
                "accepted malformed owner: {invalid}"
            );
        }
    }
}

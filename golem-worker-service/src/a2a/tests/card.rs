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

use crate::a2a::card::agent_card;
use golem_a2a::wire;
use golem_common::base_model::agent::{A2aDetails, A2aSkill};
use golem_common::model::agent::{AgentMode, AgentTypeName, Snapshotting};
use golem_common::schema::agent::{
    AgentConstructorSchema, AgentMethodSchema, AgentTypeKind, AgentTypeSchema, InputSchema,
    NamedField, OutputSchema,
};
use golem_common::schema::graph::SchemaGraph;
use golem_common::schema::multimodal::standard_multimodal_schema_type;
use golem_schema::Empty;
use serde_json::{Value, json};
use std::sync::LazyLock;
use test_r::test;

const URL: &str = "https://app.example.com/a2a/support";

struct Offline;

impl jsonschema::Retrieve for Offline {
    fn retrieve(
        &self,
        _uri: &jsonschema::Uri<String>,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        Err("schema retrieval is disabled".into())
    }
}

/// The vendored A2A v1.0.1 schema of an Agent Card.
static CARD_SCHEMA: LazyLock<jsonschema::Validator> = LazyLock::new(|| {
    let mut schema: Value = serde_json::from_str(include_str!(
        "../../../../golem-a2a/tests/fixtures/a2a-inspector-v1.0.1-schema.json"
    ))
    .unwrap();
    schema["$ref"] = json!("#/$defs/lf.a2a.v1.AgentCard");
    jsonschema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .with_retriever(Offline)
        .build(&schema)
        .expect("the vendored Agent Card schema")
});

/// Checks that `card` is a valid A2A v1.0.1 Agent Card: the vendored schema, and the REQUIRED
/// fields and non-empty arrays of `a2a.proto`, which the schema does not check.
pub fn assert_valid_card(card: &Value) {
    let errors: Vec<String> = CARD_SCHEMA
        .iter_errors(card)
        .map(|error| error.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?} in {card}");
    let non_empty_string = |value: &Value, field: &str| {
        assert!(
            value[field].as_str().is_some_and(|text| !text.is_empty()),
            "REQUIRED `{field}` is empty in {value}"
        );
    };
    let non_empty_array = |value: &Value, field: &str| -> Vec<Value> {
        let items = value[field].as_array().cloned().unwrap_or_default();
        assert!(!items.is_empty(), "REQUIRED `{field}` is empty in {value}");
        items
    };
    for field in ["name", "description", "version"] {
        non_empty_string(card, field);
    }
    assert!(card["capabilities"].is_object(), "REQUIRED `capabilities`");
    for interface in non_empty_array(card, "supportedInterfaces") {
        for field in ["url", "protocolBinding", "protocolVersion"] {
            non_empty_string(&interface, field);
        }
    }
    non_empty_array(card, "defaultInputModes");
    non_empty_array(card, "defaultOutputModes");
    for skill in non_empty_array(card, "skills") {
        for field in ["id", "name", "description"] {
            non_empty_string(&skill, field);
        }
        non_empty_array(&skill, "tags");
    }
}

fn agent_type(description: &str, a2a: A2aDetails) -> AgentTypeSchema {
    AgentTypeSchema {
        type_name: AgentTypeName("Support".into()),
        kind: AgentTypeKind::Regular,
        description: description.into(),
        source_language: String::new(),
        schema: SchemaGraph::empty(),
        constructor: AgentConstructorSchema {
            name: Some("new".into()),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::Parameters(vec![]),
        },
        methods: vec![AgentMethodSchema {
            name: a2a.handler.clone(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::parameters([NamedField::user_supplied(
                "message",
                standard_multimodal_schema_type(),
            )]),
            output_schema: OutputSchema::Single(Box::new(standard_multimodal_schema_type())),
            http_endpoint: vec![],
            read_only: None,
        }],
        dependencies: vec![],
        mode: AgentMode::Durable,
        serial: true,
        http_mount: None,
        snapshotting: Snapshotting::Disabled(Empty {}),
        config: vec![],
        a2a: Some(a2a),
    }
}

fn card_json(agent_type: &AgentTypeSchema, version: &str) -> Value {
    let card = agent_card(agent_type, agent_type.a2a.as_ref().unwrap(), URL, version);
    let json = wire::to_value(&card).unwrap();
    assert_valid_card(&json);
    json
}

#[test]
fn the_card_lists_the_declared_skills_and_modes_and_both_bindings() {
    let agent_type = agent_type(
        "Answers support questions",
        A2aDetails {
            handler: "on-message".into(),
            accepts: vec!["text/plain".into(), "image/png".into()],
            produces: vec!["application/json".into()],
            skills: vec![
                A2aSkill {
                    id: "triage".into(),
                    name: "Triage".into(),
                    description: Some("Sorts incoming tickets".into()),
                    tags: vec!["support".into(), "tickets".into()],
                    examples: vec!["My order is late".into()],
                },
                A2aSkill {
                    id: "refund".into(),
                    name: "Refund".into(),
                    description: None,
                    tags: vec![],
                    examples: vec![],
                },
            ],
        },
    );

    assert_eq!(
        card_json(&agent_type, "7"),
        json!({
            "name": "Support",
            "description": "Answers support questions",
            "version": "7",
            "supportedInterfaces": [
                {"url": URL, "protocolBinding": "JSONRPC", "protocolVersion": "1.0"},
                {"url": URL, "protocolBinding": "HTTP+JSON", "protocolVersion": "1.0"},
            ],
            "capabilities": {"streaming": false, "pushNotifications": false},
            "defaultInputModes": ["text/plain", "image/png"],
            "defaultOutputModes": ["application/json"],
            "skills": [
                {
                    "id": "triage",
                    "name": "Triage",
                    "description": "Sorts incoming tickets",
                    "tags": ["support", "tickets"],
                    "examples": ["My order is late"],
                },
                {
                    "id": "refund",
                    "name": "Refund",
                    "description": "Answers support questions",
                    "tags": ["refund"],
                },
            ],
        })
    );
}

#[test]
fn a_card_without_declared_skills_or_modes_fills_every_required_field() {
    let agent_type = agent_type(
        "",
        A2aDetails {
            handler: "on-message".into(),
            accepts: vec![],
            produces: vec![],
            skills: vec![],
        },
    );

    assert_eq!(
        card_json(&agent_type, "0"),
        json!({
            "name": "Support",
            "description": "Support",
            "version": "0",
            "supportedInterfaces": [
                {"url": URL, "protocolBinding": "JSONRPC", "protocolVersion": "1.0"},
                {"url": URL, "protocolBinding": "HTTP+JSON", "protocolVersion": "1.0"},
            ],
            "capabilities": {"streaming": false, "pushNotifications": false},
            "defaultInputModes": ["text/plain", "application/json"],
            "defaultOutputModes": ["text/plain", "application/json"],
            "skills": [{
                "id": "on-message",
                "name": "Support",
                "description": "Support",
                "tags": ["Support"],
            }],
        })
    );
}

#[test]
fn the_vendored_schema_checks_the_card_and_its_nested_types() {
    assert!(!CARD_SCHEMA.is_valid(&json!({"skills": "triage"})));
    assert!(!CARD_SCHEMA.is_valid(&json!({"supportedInterfaces": [{"bogus": 1}]})));
    assert!(!CARD_SCHEMA.is_valid(&json!({"capabilities": {"streaming": "no"}})));
}

#[test]
fn the_required_field_checks_reject_each_empty_required_field() {
    let agent_type = agent_type(
        "Answers support questions",
        A2aDetails {
            handler: "on-message".into(),
            accepts: vec![],
            produces: vec![],
            skills: vec![],
        },
    );
    let card = card_json(&agent_type, "1");
    for (path, empty) in [
        ("/name", json!("")),
        ("/description", json!("")),
        ("/version", json!("")),
        ("/supportedInterfaces", json!([])),
        ("/supportedInterfaces/1/url", json!("")),
        ("/supportedInterfaces/0/protocolBinding", json!("")),
        ("/supportedInterfaces/1/protocolVersion", json!("")),
        ("/defaultInputModes", json!([])),
        ("/defaultOutputModes", json!([])),
        ("/skills", json!([])),
        ("/skills/0/id", json!("")),
        ("/skills/0/name", json!("")),
        ("/skills/0/description", json!("")),
        ("/skills/0/tags", json!([])),
    ] {
        let mut broken = card.clone();
        *broken.pointer_mut(path).unwrap() = empty;
        assert!(
            std::panic::catch_unwind(|| assert_valid_card(&broken)).is_err(),
            "a card with an empty {path} passed"
        );
    }
    let mut without_capabilities = card.clone();
    without_capabilities
        .as_object_mut()
        .unwrap()
        .remove("capabilities");
    assert!(std::panic::catch_unwind(|| assert_valid_card(&without_capabilities)).is_err());
}

#[test]
fn the_required_field_checks_reject_a_card_that_the_schema_accepts() {
    let empty: golem_a2a::a2a::AgentCard = wire::from_value(json!({})).unwrap();
    let empty = wire::to_value(&empty).unwrap();
    assert!(
        CARD_SCHEMA.is_valid(&empty),
        "the schema has no REQUIRED fields"
    );
    assert!(std::panic::catch_unwind(|| assert_valid_card(&empty)).is_err());
}

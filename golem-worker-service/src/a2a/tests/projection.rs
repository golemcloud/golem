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

use crate::a2a::projection::{message_parts, multimodal_parts};
use golem_common::schema::graph::SchemaGraph;
use golem_common::schema::metadata::Role;
use golem_common::schema::multimodal::{
    BinaryPartContent, PartAnnotations, StandardPart, standard_multimodal_schema_type,
    standard_multimodal_value,
};
use golem_common::schema::schema_type::{BinaryRestrictions, SchemaType, VariantCaseType};
use golem_common::schema::schema_value::{
    BinaryValuePayload, SchemaValue, TextValuePayload, VariantValuePayload,
};
use golem_common::schema::unstructured::{
    unstructured_binary_schema_type, unstructured_text_schema_type,
};
use serde_json::{Value, json};
use test_r::test;

const UNREACHABLE_TEXT_URL: &str = "https://unreachable.invalid/notes.txt";
const UNREACHABLE_IMAGE_URL: &str = "https://unreachable.invalid/chart.png";

fn case(name: &str, payload: Option<SchemaType>) -> VariantCaseType {
    VariantCaseType {
        name: name.into(),
        payload,
        metadata: Default::default(),
    }
}

fn variant(case: u32, payload: Option<SchemaValue>) -> SchemaValue {
    SchemaValue::Variant(VariantValuePayload {
        case,
        payload: payload.map(Box::new),
    })
}

/// A custom multimodal type with a text case, a second text case, a PNG image case, a record
/// case and a case without a payload.
fn custom_multimodal() -> SchemaType {
    let mut ty = SchemaType::list(SchemaType::variant(vec![
        case(
            "note",
            Some(unstructured_text_schema_type(Default::default())),
        ),
        case(
            "link",
            Some(unstructured_text_schema_type(Default::default())),
        ),
        case(
            "chart",
            Some(unstructured_binary_schema_type(BinaryRestrictions {
                mime_types: Some(vec!["image/png".into()]),
                ..Default::default()
            })),
        ),
        case(
            "summary",
            Some(SchemaType::record_from_fields([
                ("status", SchemaType::string()),
                ("count", SchemaType::u32()),
            ])),
        ),
        case("done", None),
    ]));
    ty.metadata_mut().role = Some(Role::Multimodal);
    ty
}

fn inline(value: SchemaValue) -> Option<SchemaValue> {
    Some(variant(0, Some(value)))
}

fn url(url: &str) -> Option<SchemaValue> {
    Some(variant(1, Some(SchemaValue::Url { url: url.into() })))
}

/// A `data` part of `json`. Its text has the key order of the produced part when `json` lists
/// keys in declaration order, whether or not `serde_json` preserves order.
fn data(json: Value) -> StandardPart {
    StandardPart::Data {
        data: json.to_string(),
        annotations: PartAnnotations {
            media_type: Some("application/json".into()),
            ..Default::default()
        },
    }
}

fn url_part(url: &str, media_type: &str) -> StandardPart {
    StandardPart::Binary {
        content: BinaryPartContent::Url(url.into()),
        annotations: PartAnnotations {
            media_type: Some(media_type.into()),
            ..Default::default()
        },
    }
}

#[test]
fn a_custom_multimodal_maps_one_part_per_element_in_order_and_keeps_case_names() {
    let ty = custom_multimodal();
    let graph = SchemaGraph::anonymous(ty.clone());
    let value = SchemaValue::List {
        elements: vec![
            variant(
                3,
                Some(SchemaValue::Record {
                    fields: vec![SchemaValue::String("ok".into()), SchemaValue::U32(3)],
                }),
            ),
            variant(
                0,
                inline(SchemaValue::Text(TextValuePayload {
                    text: "Hallo".into(),
                    language: Some("de".into()),
                })),
            ),
            variant(1, url(UNREACHABLE_TEXT_URL)),
            variant(2, url(UNREACHABLE_IMAGE_URL)),
            variant(4, None),
        ],
    };

    let parts = multimodal_parts(&graph, &ty, &value).unwrap();

    assert_eq!(
        parts,
        Some(vec![
            data(json!({"summary": {"status": "ok", "count": 3}})),
            StandardPart::text("Hallo"),
            url_part(UNREACHABLE_TEXT_URL, "text/plain"),
            url_part(UNREACHABLE_IMAGE_URL, "image/png"),
            data(json!({"done": null})),
        ])
    );
}

#[test]
fn inline_binary_keeps_its_own_media_type_before_the_restricted_one() {
    let ty = custom_multimodal();
    let graph = SchemaGraph::anonymous(ty.clone());
    let value = |mime_type: Option<&str>| SchemaValue::List {
        elements: vec![variant(
            2,
            inline(SchemaValue::Binary(BinaryValuePayload {
                bytes: vec![1, 2, 3],
                mime_type: mime_type.map(str::to_string),
            })),
        )],
    };

    assert_eq!(
        multimodal_parts(&graph, &ty, &value(None)).unwrap(),
        Some(vec![StandardPart::binary(vec![1, 2, 3], "image/png")])
    );
    assert_eq!(
        multimodal_parts(&graph, &ty, &value(Some("image/x-raw"))).unwrap(),
        Some(vec![StandardPart::binary(vec![1, 2, 3], "image/x-raw")])
    );
}

#[test]
fn a_standard_multimodal_maps_part_by_part() {
    let ty = standard_multimodal_schema_type();
    let graph = SchemaGraph::anonymous(ty.clone());
    let parts = vec![
        StandardPart::text("first"),
        StandardPart::url(UNREACHABLE_IMAGE_URL),
        StandardPart::data(r#"{"b":1,"a":2}"#),
    ];

    assert_eq!(
        multimodal_parts(&graph, &ty, &standard_multimodal_value(&parts)).unwrap(),
        Some(parts.clone())
    );
    assert_eq!(
        message_parts(
            &graph,
            Some("rejected"),
            &ty,
            &standard_multimodal_value(&parts)
        )
        .unwrap(),
        parts
    );
}

#[test]
fn a_value_that_is_not_multimodal_is_one_data_part() {
    let ty = SchemaType::record_from_fields([("reason", SchemaType::string())]);
    let graph = SchemaGraph::anonymous(ty.clone());
    let value = SchemaValue::Record {
        fields: vec![SchemaValue::String("quota".into())],
    };

    assert_eq!(multimodal_parts(&graph, &ty, &value).unwrap(), None);
    assert_eq!(
        message_parts(&graph, Some("invalid"), &ty, &value).unwrap(),
        vec![data(json!({"invalid": {"reason": "quota"}}))]
    );
    assert_eq!(
        message_parts(&graph, None, &ty, &value).unwrap(),
        vec![data(json!({"reason": "quota"}))]
    );
}

#[test]
fn bare_text_and_binary_cases_are_text_and_file_parts_and_several_allowed_types_name_none() {
    let mut ty = SchemaType::list(SchemaType::variant(vec![
        case("plain", Some(SchemaType::text(Default::default()))),
        case(
            "attachment",
            Some(unstructured_binary_schema_type(BinaryRestrictions {
                mime_types: Some(vec!["image/png".into(), "image/jpeg".into()]),
                ..Default::default()
            })),
        ),
    ]));
    ty.metadata_mut().role = Some(Role::Multimodal);
    let graph = SchemaGraph::anonymous(ty.clone());
    let value = SchemaValue::List {
        elements: vec![
            variant(
                0,
                Some(SchemaValue::Text(TextValuePayload {
                    text: "bare".into(),
                    language: Some("en".into()),
                })),
            ),
            variant(1, url(UNREACHABLE_IMAGE_URL)),
        ],
    };

    assert_eq!(
        multimodal_parts(&graph, &ty, &value).unwrap(),
        Some(vec![
            StandardPart::text("bare"),
            StandardPart::url(UNREACHABLE_IMAGE_URL),
        ])
    );
}

#[test]
fn an_element_that_does_not_match_its_case_is_an_error() {
    let ty = custom_multimodal();
    let graph = SchemaGraph::anonymous(ty.clone());
    for element in [
        variant(3, None),
        variant(4, Some(SchemaValue::String("unexpected".into()))),
        variant(5, None),
    ] {
        let value = SchemaValue::List {
            elements: vec![element.clone()],
        };
        assert!(
            multimodal_parts(&graph, &ty, &value).is_err(),
            "{element:?}"
        );
    }
}

#[test]
fn the_projection_has_no_http_client() {
    let source = include_str!("../projection.rs");
    let imports: Vec<&str> = source
        .lines()
        .filter(|line| line.starts_with("use "))
        .collect();
    assert!(
        imports.iter().all(|line| {
            [
                "use golem_common::",
                "use golem_schema::",
                "use serde_json::",
            ]
            .iter()
            .any(|allowed| line.starts_with(allowed))
        }),
        "the projection imports only schema and JSON helpers: {imports:?}"
    );
    for forbidden in ["reqwest", "hyper", "ureq", "async ", ".await"] {
        assert!(
            !source.contains(forbidden),
            "the projection never fetches: it contains `{forbidden}`"
        );
    }
}

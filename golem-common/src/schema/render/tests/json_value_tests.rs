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

use crate::schema::graph::SchemaGraph;
use crate::schema::metadata::Role;
use crate::schema::proptest_strategies::schema_values_eq;
use crate::schema::render::tests::paired_strategy::paired_strategy;
use crate::schema::schema_type::{
    DiscriminatorRule, FieldDiscriminator, NamedFieldType, PermissionCardSpec, QuotaTokenSpec,
    ResultSpec, SchemaType, SecretSpec, TextRestrictions, UnionBranch, UnionSpec, VariantCaseType,
};
use crate::schema::schema_value::{
    PermissionCardValuePayload, QuotaTokenValuePayload, ResultValuePayload, SchemaValue,
    SecretValuePayload, TextValuePayload, UnionValuePayload, VariantValuePayload,
};
use crate::schema::validation::validate_graph;
use golem_schema::schema::render::error::RenderError;
use golem_schema::schema::render::json_value::{
    from_json_value, from_untrusted_json_value, to_json_value, to_json_value_redacted,
};
use jiff::Timestamp as JiffTimestamp;
use proptest::prelude::*;
use serde_json::json;
use test_r::test;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Round-trip property: a value built from `paired_strategy` survives
    /// `to_json_value` → `from_json_value` unchanged (modulo NaN-equality).
    /// The strategy is constructed so ambiguous option-nesting is never
    /// generated; no `prop_assume!` filter is needed.
    #[test]
    fn paired_value_json_round_trip((ty, value) in paired_strategy()) {
        let graph = SchemaGraph::anonymous(ty.clone());
        let json = to_json_value(&graph, &ty, &value).expect("to_json_value");
        let back = from_json_value(&graph, &ty, &json).expect("from_json_value");
        prop_assert!(
            schema_values_eq(&value, &back),
            "round-trip mismatch:\n  ty: {ty:?}\n  value: {value:?}\n  json: {json}\n  back: {back:?}"
        );
    }

    /// The JSON value produced by `to_json_value` validates against the
    /// JSON Schema produced by `to_json_schema` for the same type.
    #[test]
    fn json_value_validates_against_json_schema((ty, value) in paired_strategy()) {
        let graph = SchemaGraph::anonymous(ty.clone());
        let json = to_json_value(&graph, &ty, &value).expect("to_json_value");
        let schema = golem_schema::schema::render::json_schema::to_json_schema(&graph, &ty).unwrap();
        let compiled = jsonschema::draft202012::new(&schema).expect("compile schema");
        prop_assert!(
            compiled.is_valid(&json),
            "value did not validate against produced schema:\n  ty: {ty:?}\n  value: {value:?}\n  json: {json}\n  schema: {schema}"
        );
    }

    /// Multi-branch union round-trip with `FieldEquals` discriminators.
    #[test]
    fn multi_branch_field_equals_union_round_trip(
        which in 0u8..3u8,
        rest in 0u32..100u32,
    ) {
        let ty = SchemaType::union(UnionSpec {
            branches: vec![
                make_field_equals_branch("alpha", "a", "kind"),
                make_field_equals_branch("beta", "b", "kind"),
                make_field_equals_branch("gamma", "c", "kind"),
            ],
        });
        let (tag, literal) = match which % 3 {
            0 => ("alpha", "a"),
            1 => ("beta", "b"),
            _ => ("gamma", "c"),
        };
        let value = SchemaValue::Union(UnionValuePayload {
            tag: tag.to_string(),
            body: Box::new(SchemaValue::Record {
                fields: vec![
                    SchemaValue::String(literal.to_string()),
                    SchemaValue::U32(rest),
                ],
            }),
        });
        let graph = SchemaGraph::anonymous(ty.clone());
        let json = to_json_value(&graph, &ty, &value).expect("to_json_value");
        let back = from_json_value(&graph, &ty, &json).expect("from_json_value");
        prop_assert!(schema_values_eq(&value, &back));
    }

    /// The core multimodal invariant: an arbitrary multimodal value
    /// (`list<variant<… Role::Multimodal>>` with one element per part case)
    /// survives `to_json_value` → `from_json_value` unchanged. This holds even
    /// when two parts share the same payload shape, because the canonical
    /// variant JSON keys off the case name rather than a discriminator.
    #[test]
    fn multimodal_list_value_json_round_trip(parts in prop::collection::vec(paired_strategy(), 1..4)) {
        // Build the multimodal variant type: one case per generated part,
        // each carrying a payload (multimodal parts are never payload-less).
        let cases: Vec<VariantCaseType> = parts
            .iter()
            .enumerate()
            .map(|(i, (part_ty, _))| VariantCaseType {
                name: format!("p{i}"),
                payload: Some(part_ty.clone()),
                metadata: Default::default(),
            })
            .collect();
        let mut variant = SchemaType::variant(cases);
        variant.metadata_mut().role = Some(Role::Multimodal);
        let ty = SchemaType::list(variant);

        // One list element per part, each selecting its own case.
        let elements: Vec<SchemaValue> = parts
            .iter()
            .enumerate()
            .map(|(i, (_, part_value))| {
                SchemaValue::Variant(VariantValuePayload {
                    case: i as u32,
                    payload: Some(Box::new(part_value.clone())),
                })
            })
            .collect();
        let value = SchemaValue::List { elements };

        let graph = SchemaGraph::anonymous(ty.clone());
        let json = to_json_value(&graph, &ty, &value).expect("to_json_value");
        let back = from_json_value(&graph, &ty, &json).expect("from_json_value");
        prop_assert!(
            schema_values_eq(&value, &back),
            "multimodal round-trip mismatch:\n  ty: {ty:?}\n  value: {value:?}\n  json: {json}\n  back: {back:?}"
        );
    }
}

fn make_field_equals_branch(tag: &str, literal: &str, field_name: &str) -> UnionBranch {
    UnionBranch {
        tag: tag.to_string(),
        body: SchemaType::record(vec![
            NamedFieldType {
                name: field_name.to_string(),
                body: SchemaType::string(),
                metadata: Default::default(),
            },
            NamedFieldType {
                name: "value".to_string(),
                body: SchemaType::u32(),
                metadata: Default::default(),
            },
        ]),
        discriminator: DiscriminatorRule::FieldEquals(FieldDiscriminator {
            field_name: field_name.to_string(),
            literal: Some(literal.to_string()),
        }),
        metadata: Default::default(),
    }
}

#[test]
fn record_renders_as_json_object() {
    let ty = SchemaType::record(vec![
        NamedFieldType {
            name: "id".to_string(),
            body: SchemaType::u32(),
            metadata: Default::default(),
        },
        NamedFieldType {
            name: "name".to_string(),
            body: SchemaType::text(TextRestrictions::default()),
            metadata: Default::default(),
        },
    ]);
    let graph = SchemaGraph::anonymous(ty.clone());
    let value = SchemaValue::Record {
        fields: vec![
            SchemaValue::U32(7),
            SchemaValue::Text(TextValuePayload {
                text: "Ada".to_string(),
                language: None,
            }),
        ],
    };
    let json = to_json_value(&graph, &ty, &value).expect("to_json_value");
    assert_eq!(json, json!({ "id": 7, "name": { "text": "Ada" } }));
    let back = from_json_value(&graph, &ty, &json).expect("from_json_value");
    assert_eq!(back, value);
}

#[test]
fn application_json_preserves_reserved_record_names_and_nested_option_result_shapes() {
    let ty = SchemaType::record(vec![
        NamedFieldType {
            name: "kind".to_string(),
            body: SchemaType::string(),
            metadata: Default::default(),
        },
        NamedFieldType {
            name: "value".to_string(),
            body: SchemaType::option(SchemaType::result(ResultSpec {
                ok: Some(Box::new(SchemaType::string())),
                err: None,
            })),
            metadata: Default::default(),
        },
        NamedFieldType {
            name: "$option".to_string(),
            body: SchemaType::string(),
            metadata: Default::default(),
        },
        NamedFieldType {
            name: "$result".to_string(),
            body: SchemaType::string(),
            metadata: Default::default(),
        },
    ]);
    let graph = SchemaGraph::anonymous(ty.clone());
    let value = SchemaValue::Record {
        fields: vec![
            SchemaValue::String("application-field".to_string()),
            SchemaValue::Option {
                inner: Some(Box::new(SchemaValue::Result(ResultValuePayload::Ok {
                    value: Some(Box::new(SchemaValue::String("nested".to_string()))),
                }))),
            },
            SchemaValue::String("ordinary-option-field".to_string()),
            SchemaValue::String("ordinary-result-field".to_string()),
        ],
    };

    let json = to_json_value(&graph, &ty, &value).expect("to_json_value");
    assert_eq!(
        json,
        json!({
            "kind": "application-field",
            "value": { "ok": "nested" },
            "$option": "ordinary-option-field",
            "$result": "ordinary-result-field"
        })
    );
    assert_eq!(from_json_value(&graph, &ty, &json).unwrap(), value);
}

#[test]
fn variant_unit_case_renders_as_bare_string() {
    let ty = SchemaType::variant(vec![crate::schema::schema_type::VariantCaseType {
        name: "ready".to_string(),
        payload: None,
        metadata: Default::default(),
    }]);
    let graph = SchemaGraph::anonymous(ty.clone());
    let value = SchemaValue::Variant(crate::schema::schema_value::VariantValuePayload {
        case: 0,
        payload: None,
    });
    let json = to_json_value(&graph, &ty, &value).expect("to_json_value");
    assert_eq!(json, json!("ready"));
    let back = from_json_value(&graph, &ty, &json).expect("from_json_value");
    assert_eq!(back, value);
}

#[test]
fn shape_mismatch_is_reported() {
    let graph = SchemaGraph::anonymous(SchemaType::s32());
    let err = to_json_value(&graph, &SchemaType::s32(), &SchemaValue::Bool(true))
        .expect_err("should fail");
    assert!(matches!(err, RenderError::ValueMismatch { .. }));
}

// ----- Decoder strict-mode tests -----

#[test]
fn record_decoder_rejects_extra_fields() {
    let ty = SchemaType::record(vec![NamedFieldType {
        name: "id".to_string(),
        body: SchemaType::u32(),
        metadata: Default::default(),
    }]);
    let graph = SchemaGraph::anonymous(ty.clone());
    let json = json!({ "id": 1, "extra": "nope" });
    let err = from_json_value(&graph, &ty, &json).expect_err("should fail");
    assert!(matches!(err, RenderError::UnexpectedField { .. }));
}

#[test]
fn f32_decoder_rejects_out_of_range() {
    let ty = SchemaType::f32();
    let graph = SchemaGraph::anonymous(ty.clone());
    // 1e39 exceeds f32::MAX (~3.4e38); `as f32` would saturate to inf.
    let err = from_json_value(&graph, &ty, &json!(1e39)).expect_err("should fail");
    assert!(
        matches!(err, RenderError::ValueMismatch { ref reason, .. } if reason.contains("f32 out of range")),
        "unexpected error: {err:?}"
    );
    // Negative overflow.
    let err = from_json_value(&graph, &ty, &json!(-1e39)).expect_err("should fail");
    assert!(
        matches!(err, RenderError::ValueMismatch { ref reason, .. } if reason.contains("f32 out of range")),
        "unexpected error: {err:?}"
    );
}

#[test]
fn f32_decoder_accepts_in_range_values() {
    let ty = SchemaType::f32();
    let graph = SchemaGraph::anonymous(ty.clone());
    let v = from_json_value(&graph, &ty, &json!(1.5)).expect("from_json_value");
    assert!(matches!(v, SchemaValue::F32(f) if (f - 1.5_f32).abs() < f32::EPSILON));
    // f32::MAX itself is in range.
    let v = from_json_value(&graph, &ty, &json!(f32::MAX as f64)).expect("from_json_value");
    assert!(matches!(v, SchemaValue::F32(f) if f == f32::MAX));
}

#[test]
fn flags_decoder_rejects_duplicates() {
    let ty = SchemaType::flags(vec!["a".to_string(), "b".to_string()]);
    let graph = SchemaGraph::anonymous(ty.clone());
    let json = json!(["a", "a"]);
    let err = from_json_value(&graph, &ty, &json).expect_err("should fail");
    assert!(matches!(err, RenderError::DuplicateFlag { .. }));
}

#[test]
fn tuple_arity_mismatch_is_rejected() {
    let ty = SchemaType::tuple(vec![SchemaType::u32(), SchemaType::string()]);
    let graph = SchemaGraph::anonymous(ty.clone());
    let too_few = json!([1]);
    let too_many = json!([1, "x", true]);
    assert!(from_json_value(&graph, &ty, &too_few).is_err());
    assert!(from_json_value(&graph, &ty, &too_many).is_err());
}

#[test]
fn union_no_match_is_reported() {
    let ty = SchemaType::union(UnionSpec {
        branches: vec![UnionBranch {
            tag: "t".to_string(),
            body: SchemaType::string(),
            discriminator: DiscriminatorRule::Prefix {
                prefix: "x:".to_string(),
            },
            metadata: Default::default(),
        }],
    });
    let graph = SchemaGraph::anonymous(ty.clone());
    let json = json!("y:hello");
    let err = from_json_value(&graph, &ty, &json).expect_err("should fail");
    assert!(matches!(err, RenderError::UnionNoMatch));
}

#[test]
fn union_ambiguous_match_is_reported() {
    // Two branches with the same `FieldEquals` rule overlap: validation
    // should normally catch this, but the runtime safety net activates here
    // because we build the graph directly.
    let body_ty = SchemaType::record(vec![NamedFieldType {
        name: "k".to_string(),
        body: SchemaType::string(),
        metadata: Default::default(),
    }]);
    let ty = SchemaType::union(UnionSpec {
        branches: vec![
            UnionBranch {
                tag: "a".to_string(),
                body: body_ty.clone(),
                discriminator: DiscriminatorRule::FieldEquals(FieldDiscriminator {
                    field_name: "k".to_string(),
                    literal: None,
                }),
                metadata: Default::default(),
            },
            UnionBranch {
                tag: "b".to_string(),
                body: body_ty,
                discriminator: DiscriminatorRule::FieldEquals(FieldDiscriminator {
                    field_name: "k".to_string(),
                    literal: None,
                }),
                metadata: Default::default(),
            },
        ],
    });
    let graph = SchemaGraph::anonymous(ty.clone());
    let json = json!({ "k": "v" });
    let err = from_json_value(&graph, &ty, &json).expect_err("should fail");
    assert!(matches!(err, RenderError::UnionAmbiguous { .. }));
}

#[test]
fn union_distinct_regexes_pass_validation_but_can_decode_as_ambiguous() {
    let ty = SchemaType::union(UnionSpec {
        branches: vec![
            UnionBranch {
                tag: "starts-with-a".to_string(),
                body: SchemaType::string(),
                discriminator: DiscriminatorRule::Regex {
                    regex: "^a".to_string(),
                },
                metadata: Default::default(),
            },
            UnionBranch {
                tag: "ends-with-a".to_string(),
                body: SchemaType::string(),
                discriminator: DiscriminatorRule::Regex {
                    regex: "a$".to_string(),
                },
                metadata: Default::default(),
            },
        ],
    });
    let graph = SchemaGraph::anonymous(ty.clone());
    validate_graph(&graph).expect("distinct regexes are Indeterminate at construction");

    let err = from_json_value(&graph, &ty, &json!("a"))
        .expect_err("runtime must reject a value matching both regexes");
    assert!(matches!(err, RenderError::UnionAmbiguous { .. }));
}

#[test]
fn union_encode_validates_branch_body() {
    // The encoded body of the chosen branch must satisfy the branch's
    // discriminator rule; constructing a value where it doesn't is an
    // encode error.
    let ty = SchemaType::union(UnionSpec {
        branches: vec![UnionBranch {
            tag: "p".to_string(),
            body: SchemaType::string(),
            discriminator: DiscriminatorRule::Prefix {
                prefix: "expected:".to_string(),
            },
            metadata: Default::default(),
        }],
    });
    let graph = SchemaGraph::anonymous(ty.clone());
    let value = SchemaValue::Union(UnionValuePayload {
        tag: "p".to_string(),
        body: Box::new(SchemaValue::String("wrong".to_string())),
    });
    let err = to_json_value(&graph, &ty, &value).expect_err("should fail");
    assert!(matches!(err, RenderError::UnionTagMismatch { .. }));
}

#[test]
fn union_decode_picks_prefix_branch() {
    let ty = SchemaType::union(UnionSpec {
        branches: vec![
            UnionBranch {
                tag: "ssh".to_string(),
                body: SchemaType::string(),
                discriminator: DiscriminatorRule::Prefix {
                    prefix: "ssh://".to_string(),
                },
                metadata: Default::default(),
            },
            UnionBranch {
                tag: "https".to_string(),
                body: SchemaType::string(),
                discriminator: DiscriminatorRule::Prefix {
                    prefix: "https://".to_string(),
                },
                metadata: Default::default(),
            },
        ],
    });
    let graph = SchemaGraph::anonymous(ty.clone());
    let json = json!("ssh://example.com");
    let decoded = from_json_value(&graph, &ty, &json).expect("from_json_value");
    if let SchemaValue::Union(payload) = decoded {
        assert_eq!(payload.tag, "ssh");
    } else {
        panic!("expected union");
    }
}

#[test]
fn union_decode_picks_suffix_branch() {
    let ty = SchemaType::union(UnionSpec {
        branches: vec![
            UnionBranch {
                tag: "tar".to_string(),
                body: SchemaType::string(),
                discriminator: DiscriminatorRule::Suffix {
                    suffix: ".tar.gz".to_string(),
                },
                metadata: Default::default(),
            },
            UnionBranch {
                tag: "zip".to_string(),
                body: SchemaType::string(),
                discriminator: DiscriminatorRule::Suffix {
                    suffix: ".zip".to_string(),
                },
                metadata: Default::default(),
            },
        ],
    });
    let graph = SchemaGraph::anonymous(ty.clone());
    let json = json!("file.tar.gz");
    let decoded = from_json_value(&graph, &ty, &json).expect("from_json_value");
    if let SchemaValue::Union(payload) = decoded {
        assert_eq!(payload.tag, "tar");
    } else {
        panic!("expected union");
    }
}

#[test]
fn union_decode_picks_contains_branch() {
    let ty = SchemaType::union(UnionSpec {
        branches: vec![UnionBranch {
            tag: "marker".to_string(),
            body: SchemaType::string(),
            discriminator: DiscriminatorRule::Contains {
                substring: "@@".to_string(),
            },
            metadata: Default::default(),
        }],
    });
    let graph = SchemaGraph::anonymous(ty.clone());
    let json = json!("hello@@world");
    let decoded = from_json_value(&graph, &ty, &json).expect("from_json_value");
    if let SchemaValue::Union(payload) = decoded {
        assert_eq!(payload.tag, "marker");
    } else {
        panic!("expected union");
    }
}

#[test]
fn union_decode_picks_regex_branch() {
    let ty = SchemaType::union(UnionSpec {
        branches: vec![UnionBranch {
            tag: "num".to_string(),
            body: SchemaType::string(),
            discriminator: DiscriminatorRule::Regex {
                regex: "^[0-9]+$".to_string(),
            },
            metadata: Default::default(),
        }],
    });
    let graph = SchemaGraph::anonymous(ty.clone());
    let json = json!("12345");
    let decoded = from_json_value(&graph, &ty, &json).expect("from_json_value");
    if let SchemaValue::Union(payload) = decoded {
        assert_eq!(payload.tag, "num");
    } else {
        panic!("expected union");
    }
}

#[test]
fn union_decode_picks_field_equals_with_literal() {
    let body = SchemaType::record(vec![NamedFieldType {
        name: "kind".to_string(),
        body: SchemaType::string(),
        metadata: Default::default(),
    }]);
    let ty = SchemaType::union(UnionSpec {
        branches: vec![
            UnionBranch {
                tag: "left".to_string(),
                body: body.clone(),
                discriminator: DiscriminatorRule::FieldEquals(FieldDiscriminator {
                    field_name: "kind".to_string(),
                    literal: Some("L".to_string()),
                }),
                metadata: Default::default(),
            },
            UnionBranch {
                tag: "right".to_string(),
                body: body.clone(),
                discriminator: DiscriminatorRule::FieldEquals(FieldDiscriminator {
                    field_name: "kind".to_string(),
                    literal: Some("R".to_string()),
                }),
                metadata: Default::default(),
            },
        ],
    });
    let graph = SchemaGraph::anonymous(ty.clone());
    let json = json!({ "kind": "R" });
    let decoded = from_json_value(&graph, &ty, &json).expect("from_json_value");
    if let SchemaValue::Union(payload) = decoded {
        assert_eq!(payload.tag, "right");
    } else {
        panic!("expected union");
    }
}

#[test]
fn union_decode_picks_field_equals_without_literal() {
    // Two branches discriminated by presence of distinct fields (no
    // literals).
    let ty = SchemaType::union(UnionSpec {
        branches: vec![
            UnionBranch {
                tag: "left".to_string(),
                body: SchemaType::record(vec![NamedFieldType {
                    name: "left_only".to_string(),
                    body: SchemaType::string(),
                    metadata: Default::default(),
                }]),
                discriminator: DiscriminatorRule::FieldEquals(FieldDiscriminator {
                    field_name: "left_only".to_string(),
                    literal: None,
                }),
                metadata: Default::default(),
            },
            UnionBranch {
                tag: "right".to_string(),
                body: SchemaType::record(vec![NamedFieldType {
                    name: "right_only".to_string(),
                    body: SchemaType::string(),
                    metadata: Default::default(),
                }]),
                discriminator: DiscriminatorRule::FieldEquals(FieldDiscriminator {
                    field_name: "right_only".to_string(),
                    literal: None,
                }),
                metadata: Default::default(),
            },
        ],
    });
    let graph = SchemaGraph::anonymous(ty.clone());
    let json = json!({ "right_only": "ok" });
    let decoded = from_json_value(&graph, &ty, &json).expect("from_json_value");
    if let SchemaValue::Union(payload) = decoded {
        assert_eq!(payload.tag, "right");
    } else {
        panic!("expected union");
    }
}

#[test]
fn union_decode_picks_field_absent_branch() {
    let ty = SchemaType::union(UnionSpec {
        branches: vec![
            UnionBranch {
                tag: "with_kind".to_string(),
                body: SchemaType::record(vec![NamedFieldType {
                    name: "kind".to_string(),
                    body: SchemaType::string(),
                    metadata: Default::default(),
                }]),
                discriminator: DiscriminatorRule::FieldEquals(FieldDiscriminator {
                    field_name: "kind".to_string(),
                    literal: None,
                }),
                metadata: Default::default(),
            },
            UnionBranch {
                tag: "without_kind".to_string(),
                body: SchemaType::record(vec![]),
                discriminator: DiscriminatorRule::FieldAbsent {
                    field_name: "kind".to_string(),
                },
                metadata: Default::default(),
            },
        ],
    });
    let graph = SchemaGraph::anonymous(ty.clone());
    let json = json!({});
    let decoded = from_json_value(&graph, &ty, &json).expect("from_json_value");
    if let SchemaValue::Union(payload) = decoded {
        assert_eq!(payload.tag, "without_kind");
    } else {
        panic!("expected union");
    }
}

// --- Multimodal variants ---
//
// Multimodal is modelled as a tagged `variant` (`Role::Multimodal`), so its
// JSON value form is the generic, self-contained variant encoding: a
// single-entry object `{ "<case>": <body> }`. Unlike the previous
// union-based modelling, this round-trips through `to_json_value` /
// `from_json_value` for any payload type without an external envelope.

fn multimodal_caption_image_variant() -> SchemaType {
    let mut variant = SchemaType::variant(vec![
        crate::schema::schema_type::VariantCaseType {
            name: "caption".to_string(),
            payload: Some(SchemaType::string()),
            metadata: Default::default(),
        },
        crate::schema::schema_type::VariantCaseType {
            name: "image_url".to_string(),
            payload: Some(SchemaType::string()),
            metadata: Default::default(),
        },
    ]);
    variant.metadata_mut().role = Some(crate::schema::metadata::Role::Multimodal);
    variant
}

#[test]
fn multimodal_variant_encodes_as_tagged_object() {
    // A multimodal `caption: string` case encodes to the self-contained
    // tagged-object form `{ "caption": "hello world" }`.
    let ty = multimodal_caption_image_variant();
    let graph = SchemaGraph::anonymous(ty.clone());
    let value = SchemaValue::Variant(crate::schema::schema_value::VariantValuePayload {
        case: 0,
        payload: Some(Box::new(SchemaValue::String("hello world".to_string()))),
    });
    let json = to_json_value(&graph, &ty, &value).expect("encode must succeed");
    assert_eq!(json, json!({ "caption": "hello world" }));
}

#[test]
fn multimodal_variant_round_trips_through_json() {
    // The tagged form decodes back to the same value: multimodal no longer
    // requires an external envelope to recover the alternative.
    let ty = multimodal_caption_image_variant();
    let graph = SchemaGraph::anonymous(ty.clone());
    let value = SchemaValue::Variant(crate::schema::schema_value::VariantValuePayload {
        case: 1,
        payload: Some(Box::new(SchemaValue::String("http://img".to_string()))),
    });
    let json = to_json_value(&graph, &ty, &value).expect("encode must succeed");
    assert_eq!(json, json!({ "image_url": "http://img" }));
    let decoded = from_json_value(&graph, &ty, &json).expect("decode must succeed");
    assert!(schema_values_eq(&decoded, &value));
}

#[test]
fn multimodal_variant_list_round_trips_through_json() {
    // The real multimodal shape is `list<variant<… Role::Multimodal>>`; an
    // ordered list of mixed parts round-trips as a JSON array of tagged
    // objects.
    let list_ty = SchemaType::list(multimodal_caption_image_variant());
    let graph = SchemaGraph::anonymous(list_ty.clone());
    let value = SchemaValue::List {
        elements: vec![
            SchemaValue::Variant(crate::schema::schema_value::VariantValuePayload {
                case: 0,
                payload: Some(Box::new(SchemaValue::String("a caption".to_string()))),
            }),
            SchemaValue::Variant(crate::schema::schema_value::VariantValuePayload {
                case: 1,
                payload: Some(Box::new(SchemaValue::String("http://img".to_string()))),
            }),
        ],
    };
    let json = to_json_value(&graph, &list_ty, &value).expect("encode must succeed");
    assert_eq!(
        json,
        json!([{ "caption": "a caption" }, { "image_url": "http://img" }])
    );
    let decoded = from_json_value(&graph, &list_ty, &json).expect("decode must succeed");
    assert!(schema_values_eq(&decoded, &value));
}

// ------------------------------------------------------------------ redaction

fn secret_value() -> SchemaValue {
    SchemaValue::Secret(SecretValuePayload {
        secret_id: uuid::Uuid::nil(),
        environment_id: uuid::Uuid::nil().into(),
        owner: golem_schema::schema::schema_value::SecretOwner::Environment,
        config_key: None,
        resolved_at: JiffTimestamp::new(0, 0).unwrap(),
        category: None,
    })
}

fn quota_token_value() -> SchemaValue {
    SchemaValue::QuotaToken(QuotaTokenValuePayload {
        environment_id: golem_schema::model::EnvironmentId::new(uuid::Uuid::nil()),
        resource_name: "gpu-quota".to_string(),
        expected_use: 1,
        last_credit: 0,
        last_credit_at: JiffTimestamp::new(0, 0).unwrap(),
        transfer_id: None,
    })
}

/// `to_json_value` is the lossless codec: capability material is emitted in its
/// canonical form. This is the contract internal, trusted callers rely on,
/// and the baseline the redacted variant must depart from.
#[test]
fn to_json_value_emits_canonical_capability_form() {
    let ty = SchemaType::secret(SecretSpec::default());
    let graph = SchemaGraph::anonymous(ty.clone());
    let value = secret_value();
    let json = to_json_value(&graph, &ty, &value).expect("to_json_value");
    let SchemaValue::Secret(secret) = value else {
        panic!("secret_value must construct a secret")
    };
    let mut expected = serde_json::Map::new();
    expected.insert("secretId".to_string(), json!(secret.secret_id.to_string()));
    expected.insert(
        "environmentId".to_string(),
        json!(secret.environment_id.uuid.to_string()),
    );
    expected.insert("owner".to_string(), json!({"kind": "environment"}));
    if let Some(config_key) = secret.config_key {
        expected.insert("configKey".to_string(), json!(config_key));
    }
    expected.insert(
        "resolvedAt".to_string(),
        json!(secret.resolved_at.to_string()),
    );
    if let Some(category) = secret.category {
        expected.insert("category".to_string(), json!(category));
    }
    assert_eq!(json, serde_json::Value::Object(expected));
}

#[test]
fn to_json_value_redacted_replaces_secret_with_placeholder() {
    let ty = SchemaType::secret(SecretSpec::default());
    let graph = SchemaGraph::anonymous(ty.clone());
    let json = to_json_value_redacted(&graph, &ty, &secret_value()).expect("redacted encode");
    assert_eq!(json, json!("<redacted: secret>"));
}

#[test]
fn to_json_value_redacted_replaces_quota_token_with_placeholder() {
    let ty = SchemaType::quota_token(QuotaTokenSpec::default());
    let graph = SchemaGraph::anonymous(ty.clone());
    let json = to_json_value_redacted(&graph, &ty, &quota_token_value()).expect("redacted encode");
    assert_eq!(json, json!("<redacted: quota-token>"));
}

#[test]
fn permission_card_json_round_trip_matches_schema_and_redacts() {
    let ty = SchemaType::permission_card(PermissionCardSpec { polymorphic: true });
    let graph = SchemaGraph::anonymous(ty.clone());
    let value = SchemaValue::PermissionCard(PermissionCardValuePayload {
        card_id: uuid::Uuid::from_u128(1),
        parent_ids: vec![uuid::Uuid::from_u128(2)],
        expires_at: Some(JiffTimestamp::new(1_700_000_000, 0).unwrap()),
        polymorphic: true,
    });

    let json = to_json_value(&graph, &ty, &value).expect("encode permission-card");
    let decoded = from_json_value(&graph, &ty, &json).expect("decode permission-card");
    assert_eq!(decoded, value);

    let schema = golem_schema::schema::render::json_schema::to_json_schema(&graph, &ty).unwrap();
    let compiled = jsonschema::draft202012::new(&schema).expect("compile permission-card schema");
    assert!(
        compiled.is_valid(&json),
        "permission-card JSON did not match rendered schema: {schema}"
    );

    let redacted =
        to_json_value_redacted(&graph, &ty, &value).expect("redact permission-card JSON value");
    assert_eq!(redacted, json!("<redacted: permission-card>"));
}

/// A quota-token value always carries `transferId`, as `null` or as a UUID. The rendered schema
/// accepts both, and the schema and the reader both reject the value when the key is missing.
#[test]
fn quota_token_json_round_trip_matches_schema_and_requires_transfer_id() {
    let ty = SchemaType::quota_token(QuotaTokenSpec::default());
    let graph = SchemaGraph::anonymous(ty.clone());
    let schema = golem_schema::schema::render::json_schema::to_json_schema(&graph, &ty).unwrap();
    let compiled = jsonschema::draft202012::new(&schema).expect("compile quota-token schema");
    let SchemaValue::QuotaToken(base) = quota_token_value() else {
        panic!("quota_token_value must construct a quota token")
    };
    let transfer_id = uuid::Uuid::from_u128(7);

    for (transfer, expected) in [
        (None, json!(null)),
        (Some(transfer_id), json!(transfer_id.to_string())),
    ] {
        let value = SchemaValue::QuotaToken(QuotaTokenValuePayload {
            transfer_id: transfer,
            ..base.clone()
        });
        let json = to_json_value(&graph, &ty, &value).expect("encode quota-token");
        assert_eq!(json["transferId"], expected);
        assert!(
            compiled.is_valid(&json),
            "quota-token JSON with transferId {expected} did not match rendered schema: {schema}"
        );
        let decoded = from_json_value(&graph, &ty, &json).expect("decode quota-token");
        assert_eq!(decoded, value);

        let mut missing = json.clone();
        missing
            .as_object_mut()
            .expect("quota-token JSON is an object")
            .remove("transferId");
        assert!(
            !compiled.is_valid(&missing),
            "rendered schema must reject a quota token without transferId: {missing}"
        );
        assert_eq!(
            from_json_value(&graph, &ty, &missing),
            Err(RenderError::Canonical(
                golem_schema::schema::canonical::ParseError::MissingField("transferId")
            ))
        );
    }
}

#[test]
fn untrusted_json_rejects_every_host_managed_capability_without_changing_trusted_decode() {
    let cases = vec![
        (
            SchemaType::secret(SecretSpec::default()),
            secret_value(),
            "secret",
        ),
        (
            SchemaType::quota_token(QuotaTokenSpec::default()),
            quota_token_value(),
            "quota-token",
        ),
        (
            SchemaType::permission_card(PermissionCardSpec { polymorphic: false }),
            SchemaValue::PermissionCard(PermissionCardValuePayload {
                card_id: uuid::Uuid::from_u128(1),
                parent_ids: Vec::new(),
                expires_at: None,
                polymorphic: false,
            }),
            "permission-card",
        ),
    ];

    for (ty, value, kind) in cases {
        let graph = SchemaGraph::anonymous(ty.clone());
        let json = to_json_value(&graph, &ty, &value).expect("trusted encode");
        assert_eq!(
            from_json_value(&graph, &ty, &json).expect("trusted decode"),
            value
        );

        let error = from_untrusted_json_value(&graph, &ty, &json)
            .expect_err("external JSON must not construct a capability");
        assert_eq!(
            error,
            RenderError::ValueMismatch {
                path: "$".to_string(),
                reason: format!(
                    "host-managed capability `{kind}` cannot be constructed from external JSON"
                ),
            }
        );
    }
}

#[test]
fn untrusted_json_rejects_nested_capability_at_the_selected_value_path() {
    let ty = SchemaType::record(vec![NamedFieldType {
        name: "items".to_string(),
        body: SchemaType::list(SchemaType::secret(SecretSpec::default())),
        metadata: Default::default(),
    }]);
    let graph = SchemaGraph::anonymous(ty.clone());
    let secret_json = to_json_value(
        &SchemaGraph::anonymous(SchemaType::secret(SecretSpec::default())),
        &SchemaType::secret(SecretSpec::default()),
        &secret_value(),
    )
    .expect("trusted secret encode");

    let error = from_untrusted_json_value(&graph, &ty, &json!({ "items": [secret_json] }))
        .expect_err("nested secret must be rejected");
    assert!(matches!(
        error,
        RenderError::ValueMismatch { path, reason }
            if path == ".items[0]" && reason.contains("`secret`")
    ));
}

#[test]
fn untrusted_json_accepts_absent_and_unselected_capability_branches() {
    let optional = SchemaType::option(SchemaType::secret(SecretSpec::default()));
    let optional_graph = SchemaGraph::anonymous(optional.clone());
    assert_eq!(
        from_untrusted_json_value(&optional_graph, &optional, &json!(null)).unwrap(),
        SchemaValue::Option { inner: None }
    );

    let variant = SchemaType::variant(vec![
        VariantCaseType {
            name: "safe".to_string(),
            payload: None,
            metadata: Default::default(),
        },
        VariantCaseType {
            name: "capability".to_string(),
            payload: Some(SchemaType::quota_token(QuotaTokenSpec::default())),
            metadata: Default::default(),
        },
    ]);
    let variant_graph = SchemaGraph::anonymous(variant.clone());
    assert_eq!(
        from_untrusted_json_value(&variant_graph, &variant, &json!("safe")).unwrap(),
        SchemaValue::Variant(VariantValuePayload {
            case: 0,
            payload: None,
        })
    );

    let result = SchemaType::result(ResultSpec {
        ok: Some(Box::new(SchemaType::string())),
        err: Some(Box::new(SchemaType::permission_card(
            PermissionCardSpec::default(),
        ))),
    });
    let result_graph = SchemaGraph::anonymous(result.clone());
    assert_eq!(
        from_untrusted_json_value(&result_graph, &result, &json!({ "ok": "safe" })).unwrap(),
        SchemaValue::Result(crate::schema::ResultValuePayload::Ok {
            value: Some(Box::new(SchemaValue::String("safe".to_string()))),
        })
    );

    let union = SchemaType::union(UnionSpec {
        branches: vec![
            UnionBranch {
                tag: "safe".to_string(),
                body: SchemaType::string(),
                discriminator: DiscriminatorRule::Prefix {
                    prefix: "safe:".to_string(),
                },
                metadata: Default::default(),
            },
            UnionBranch {
                tag: "capability".to_string(),
                body: SchemaType::secret(SecretSpec::default()),
                discriminator: DiscriminatorRule::FieldEquals(FieldDiscriminator {
                    field_name: "secretId".to_string(),
                    literal: None,
                }),
                metadata: Default::default(),
            },
        ],
    });
    let union_graph = SchemaGraph::anonymous(union.clone());
    assert!(matches!(
        from_untrusted_json_value(&union_graph, &union, &json!("safe:value")).unwrap(),
        SchemaValue::Union(UnionValuePayload { tag, body })
            if tag == "safe" && *body == SchemaValue::String("safe:value".to_string())
    ));
}

/// Redaction recurses through every container kind the walker descends into,
/// mirroring `redacted_schema_value_debug`. One representative value per
/// container path; the assertion checks the capability never leaks and the
/// placeholder always appears.
#[test]
fn to_json_value_redacted_recurses_through_containers() {
    let secret_ty = SchemaType::secret(SecretSpec::default());
    let quota_ty = SchemaType::quota_token(QuotaTokenSpec::default());

    let record_ty = SchemaType::record(vec![
        NamedFieldType {
            name: "label".to_string(),
            body: SchemaType::string(),
            metadata: Default::default(),
        },
        NamedFieldType {
            name: "key".to_string(),
            body: secret_ty.clone(),
            metadata: Default::default(),
        },
        NamedFieldType {
            name: "tokens".to_string(),
            body: SchemaType::list(quota_ty.clone()),
            metadata: Default::default(),
        },
        NamedFieldType {
            name: "maybe".to_string(),
            body: SchemaType::option(secret_ty.clone()),
            metadata: Default::default(),
        },
    ]);
    let graph = SchemaGraph::anonymous(record_ty.clone());
    let value = SchemaValue::Record {
        fields: vec![
            SchemaValue::String("svc".to_string()),
            secret_value(),
            SchemaValue::List {
                elements: vec![quota_token_value()],
            },
            SchemaValue::Option {
                inner: Some(Box::new(secret_value())),
            },
        ],
    };

    let json = to_json_value_redacted(&graph, &record_ty, &value).expect("redacted encode");
    let rendered = json.to_string();
    assert!(
        !rendered.contains("shhh-do-not-log"),
        "secret leaked: {rendered}"
    );
    assert!(
        !rendered.contains("gpu-quota"),
        "quota token leaked: {rendered}"
    );
    assert!(
        rendered.contains("<redacted: secret>"),
        "missing secret placeholder: {rendered}"
    );
    assert!(
        rendered.contains("<redacted: quota-token>"),
        "missing quota-token placeholder: {rendered}"
    );
    // Non-capability material is preserved.
    assert!(
        rendered.contains("svc"),
        "non-capability field dropped: {rendered}"
    );
}

/// A `result<secret, quota-token>` redacts both arms.
#[test]
fn to_json_value_redacted_recurses_through_result_arms() {
    let ty = SchemaType::result(ResultSpec {
        ok: Some(Box::new(SchemaType::secret(SecretSpec::default()))),
        err: Some(Box::new(SchemaType::quota_token(QuotaTokenSpec::default()))),
    });
    let graph = SchemaGraph::anonymous(ty.clone());

    let ok = SchemaValue::Result(crate::schema::schema_value::ResultValuePayload::Ok {
        value: Some(Box::new(secret_value())),
    });
    let ok_json = to_json_value_redacted(&graph, &ty, &ok).expect("redacted encode");
    assert_eq!(ok_json, json!({ "ok": "<redacted: secret>" }));

    let err = SchemaValue::Result(crate::schema::schema_value::ResultValuePayload::Err {
        value: Some(Box::new(quota_token_value())),
    });
    let err_json = to_json_value_redacted(&graph, &ty, &err).expect("redacted encode");
    assert_eq!(err_json, json!({ "err": "<redacted: quota-token>" }));
}

/// A capability value nested in a variant payload is redacted.
#[test]
fn to_json_value_redacted_recurses_through_variant_payload() {
    let ty = SchemaType::variant(vec![VariantCaseType {
        name: "with_secret".to_string(),
        payload: Some(SchemaType::secret(SecretSpec::default())),
        metadata: Default::default(),
    }]);
    let graph = SchemaGraph::anonymous(ty.clone());
    let value = SchemaValue::Variant(VariantValuePayload {
        case: 0,
        payload: Some(Box::new(secret_value())),
    });
    let json = to_json_value_redacted(&graph, &ty, &value).expect("redacted encode");
    assert_eq!(json, json!({ "with_secret": "<redacted: secret>" }));
}

/// A capability value nested in a union body's record field is redacted while
/// the discriminator (which keys off a plain string field) still matches, so
/// the union's sanity check does not reject the redacted encoding.
#[test]
fn to_json_value_redacted_recurses_through_union_body() {
    let branch_body = SchemaType::record(vec![
        NamedFieldType {
            name: "kind".to_string(),
            body: SchemaType::string(),
            metadata: Default::default(),
        },
        NamedFieldType {
            name: "credential".to_string(),
            body: SchemaType::secret(SecretSpec::default()),
            metadata: Default::default(),
        },
    ]);
    let ty = SchemaType::union(UnionSpec {
        branches: vec![UnionBranch {
            tag: "secret_branch".to_string(),
            body: branch_body,
            discriminator: DiscriminatorRule::FieldEquals(FieldDiscriminator {
                field_name: "kind".to_string(),
                literal: Some("secret".to_string()),
            }),
            metadata: Default::default(),
        }],
    });
    let graph = SchemaGraph::anonymous(ty.clone());
    let value = SchemaValue::Union(UnionValuePayload {
        tag: "secret_branch".to_string(),
        body: Box::new(SchemaValue::Record {
            fields: vec![SchemaValue::String("secret".to_string()), secret_value()],
        }),
    });
    let json = to_json_value_redacted(&graph, &ty, &value).expect("redacted encode");
    assert_eq!(
        json,
        json!({ "kind": "secret", "credential": "<redacted: secret>" })
    );
}

/// A type/value kind mismatch (e.g. a `Secret` value under a `String` type)
/// still surfaces the normal mismatch error from the redacted renderer — the
/// redaction guard only fires when type and value agree on the capability
/// kind, so it never masks a real shape error.
#[test]
fn to_json_value_redacted_preserves_mismatch_error_for_wrong_kind() {
    let ty = SchemaType::string();
    let graph = SchemaGraph::anonymous(ty.clone());
    let result = to_json_value_redacted(&graph, &ty, &secret_value());
    assert!(
        result.is_err(),
        "expected a mismatch error, got: {result:?}"
    );
}

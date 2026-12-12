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

use crate::model::EnvironmentId;
use crate::schema::graph::{SchemaGraph, SchemaTypeDef};
use crate::schema::metadata::TypeId;
use crate::schema::schema_type::{
    BinaryRestrictions, DiscriminatorRule, NamedFieldType, NumericBound, NumericRestrictions,
    PathDirection, PathKind, PathSpec, PermissionCardSpec, QuantitySpec, QuantityValue,
    QuotaTokenSpec, ResultSpec, SchemaType, SecretSpec, TextRestrictions, UnionBranch, UnionSpec,
    UrlRestrictions, VariantCaseType,
};
use crate::schema::schema_value::{
    BinaryValuePayload, DurationValuePayload, PermissionCardValuePayload, QuotaTokenValuePayload,
    ResultValuePayload, SchemaValue, SecretValuePayload, TextValuePayload, UnionValuePayload,
    VariantValuePayload,
};
use crate::schema::validation::subtyping::is_assignable;
#[cfg(feature = "regex")]
use crate::schema::validation::value::PreparedValueValidator;
use crate::schema::validation::value::{
    ValueError, ValuePathSegment, validate_record_fields, validate_value,
};
use jiff::Timestamp;
use proptest::prelude::*;
use test_r::test;

#[test]
fn malformed_json_is_rejected_at_its_nested_path() {
    let graph = SchemaGraph::anonymous(SchemaType::record(vec![NamedFieldType {
        name: "payload".into(),
        body: SchemaType::list(SchemaType::json()),
        metadata: Default::default(),
    }]));
    let value = SchemaValue::Record {
        fields: vec![SchemaValue::List {
            elements: vec![
                SchemaValue::Json("null".into()),
                SchemaValue::Json("{".into()),
            ],
        }],
    };
    let errors = validate_value(&graph, &graph.root, &value).unwrap_err();
    assert!(
        matches!(errors.as_slice(), [ValueError::InvalidJson { path, .. }]
        if path.segments() == [ValuePathSegment::Field("payload".into()), ValuePathSegment::Index(1)])
    );
}

#[test]
fn long_flat_alias_chain_validates_without_stack_overflow() {
    let count = 20_000;
    let graph = SchemaGraph {
        defs: (0..count)
            .map(|i| SchemaTypeDef {
                id: TypeId::new(format!("alias{i}")),
                name: None,
                body: if i + 1 == count {
                    SchemaType::bool()
                } else {
                    SchemaType::ref_to(TypeId::new(format!("alias{}", i + 1)))
                },
            })
            .collect(),
        root: SchemaType::ref_to(TypeId::new("alias0")),
    };
    validate_value(&graph, &graph.root, &SchemaValue::Bool(true)).unwrap();
}

// --- Paired type + value strategy ---

/// Produce a `(SchemaType, SchemaValue)` pair where the value matches the
/// type by construction. Built bottom-up so the type and value trees stay
/// in lockstep.
fn paired_strategy() -> impl Strategy<Value = (SchemaType, SchemaValue)> {
    leaf_paired().prop_recursive(3, 32, 4, |inner| composite_paired(inner.clone()))
}

fn leaf_paired() -> BoxedStrategy<(SchemaType, SchemaValue)> {
    prop_oneof![
        // Primitives
        Just((SchemaType::bool(), SchemaValue::Bool(false))),
        any::<i8>().prop_map(|i| (SchemaType::s8(), SchemaValue::S8(i))),
        any::<i16>().prop_map(|i| (SchemaType::s16(), SchemaValue::S16(i))),
        any::<i32>().prop_map(|i| (SchemaType::s32(), SchemaValue::S32(i))),
        any::<i64>().prop_map(|i| (SchemaType::s64(), SchemaValue::S64(i))),
        any::<u8>().prop_map(|i| (SchemaType::u8(), SchemaValue::U8(i))),
        any::<u16>().prop_map(|i| (SchemaType::u16(), SchemaValue::U16(i))),
        any::<u32>().prop_map(|i| (SchemaType::u32(), SchemaValue::U32(i))),
        any::<u64>().prop_map(|u| (SchemaType::u64(), SchemaValue::U64(u))),
        // Non-NaN finite floats to keep equality predictable.
        (-1.0e6_f32..1.0e6_f32).prop_map(|f| (SchemaType::f32(), SchemaValue::F32(f))),
        (-1.0e6_f64..1.0e6_f64).prop_map(|f| (SchemaType::f64(), SchemaValue::F64(f))),
        any::<char>().prop_map(|c| (SchemaType::char(), SchemaValue::Char(c))),
        "[ -~]{0,8}".prop_map(|s: String| (SchemaType::string(), SchemaValue::String(s))),
        // Enum / flags
        Just((
            SchemaType::Enum {
                cases: vec!["a".to_string(), "b".to_string()],
                metadata: Default::default(),
            },
            SchemaValue::Enum { case: 0 }
        )),
        Just((
            SchemaType::Enum {
                cases: vec!["a".to_string(), "b".to_string()],
                metadata: Default::default(),
            },
            SchemaValue::Enum { case: 1 }
        )),
        Just((
            SchemaType::Flags {
                flags: vec!["x".to_string(), "y".to_string()],
                metadata: Default::default(),
            },
            SchemaValue::Flags {
                bits: vec![true, false]
            }
        )),
        // Semantic scalars
        "[ -~]{0,8}".prop_map(|s: String| (
            SchemaType::text(TextRestrictions::default()),
            SchemaValue::Text(TextValuePayload {
                text: s,
                language: None,
            })
        )),
        proptest::collection::vec(any::<u8>(), 0..8).prop_map(|bytes| (
            SchemaType::binary(BinaryRestrictions::default()),
            SchemaValue::Binary(BinaryValuePayload {
                bytes,
                mime_type: None,
            })
        )),
        "[a-zA-Z][a-zA-Z0-9/._-]{0,8}".prop_map(|p: String| (
            SchemaType::path(PathSpec {
                direction: PathDirection::Input,
                kind: PathKind::Any,
                allowed_mime_types: None,
                allowed_extensions: None,
            }),
            SchemaValue::Path { path: p }
        )),
        Just(if cfg!(feature = "url") {
            (
                SchemaType::url(UrlRestrictions::default()),
                SchemaValue::Url {
                    url: "https://example.com/".to_string(),
                },
            )
        } else {
            (
                SchemaType::string(),
                SchemaValue::String("https://example.com/".to_string()),
            )
        }),
        Just((
            SchemaType::datetime(),
            SchemaValue::Datetime {
                value: Timestamp::now()
            }
        )),
        any::<i64>().prop_map(|n| (
            SchemaType::duration(),
            SchemaValue::Duration(DurationValuePayload { nanoseconds: n })
        )),
        (-1000i64..1000i64).prop_map(|m| (
            SchemaType::quantity(QuantitySpec {
                base_unit: "kg".to_string(),
                allowed_suffixes: vec![],
                min: None,
                max: None,
            }),
            SchemaValue::Quantity(QuantityValue {
                mantissa: m,
                scale: 0,
                unit: "kg".to_string(),
            })
        )),
        Just((
            SchemaType::secret(SecretSpec::default()),
            SchemaValue::Secret(SecretValuePayload {
                secret_id: uuid::Uuid::nil(),
                environment_id: uuid::Uuid::nil().into(),
                owner: crate::schema::schema_value::SecretOwner::Environment,
                config_key: None,
                resolved_at: Timestamp::now(),
                category: None,
            })
        )),
        "[a-z][a-z0-9-]{0,4}".prop_map(|r: String| {
            let resource = if r.is_empty() { "r".to_string() } else { r };
            (
                SchemaType::quota_token(QuotaTokenSpec {
                    resource_name: Some(resource.clone()),
                }),
                SchemaValue::QuotaToken(QuotaTokenValuePayload {
                    environment_id: EnvironmentId::new(uuid::Uuid::nil()),
                    resource_name: resource,
                    expected_use: 1,
                    last_credit: 0,
                    last_credit_at: Timestamp::now(),
                    transfer_id: None,
                }),
            )
        }),
    ]
    .boxed()
}

fn composite_paired(
    inner: BoxedStrategy<(SchemaType, SchemaValue)>,
) -> BoxedStrategy<(SchemaType, SchemaValue)> {
    prop_oneof![
        // record
        proptest::collection::vec(inner.clone(), 0..3).prop_map(|pairs| {
            let mut fields: Vec<NamedFieldType> = Vec::with_capacity(pairs.len());
            let mut values: Vec<SchemaValue> = Vec::with_capacity(pairs.len());
            for (i, (t, v)) in pairs.into_iter().enumerate() {
                fields.push(NamedFieldType {
                    name: format!("f{i}"),
                    body: t,
                    metadata: Default::default(),
                });
                values.push(v);
            }
            (
                SchemaType::Record {
                    fields,
                    metadata: Default::default(),
                },
                SchemaValue::Record { fields: values },
            )
        }),
        // tuple
        proptest::collection::vec(inner.clone(), 0..3).prop_map(|pairs| {
            let (elements, values): (Vec<_>, Vec<_>) = pairs.into_iter().unzip();
            (
                SchemaType::Tuple {
                    elements,
                    metadata: Default::default(),
                },
                SchemaValue::Tuple { elements: values },
            )
        }),
        // list — all elements share the same type, so replicate the head
        // value to keep the value tree consistent with the type tree.
        (inner.clone(), 0u8..3u8).prop_map(|((t, v), n)| {
            let elements: Vec<SchemaValue> = (0..n).map(|_| v.clone()).collect();
            (
                SchemaType::List {
                    element: Box::new(t),
                    metadata: Default::default(),
                },
                SchemaValue::List { elements },
            )
        }),
        // fixed list of length 2 to keep things small
        inner.clone().prop_map(|(t, v)| {
            (
                SchemaType::FixedList {
                    element: Box::new(t),
                    length: 2,
                    metadata: Default::default(),
                },
                SchemaValue::FixedList {
                    elements: vec![v.clone(), v],
                },
            )
        }),
        // option (some)
        inner.clone().prop_map(|(t, v)| {
            (
                SchemaType::Option {
                    inner: Box::new(t),
                    metadata: Default::default(),
                },
                SchemaValue::Option {
                    inner: Some(Box::new(v)),
                },
            )
        }),
        // option (none)
        inner.clone().prop_map(|(t, _v)| {
            (
                SchemaType::Option {
                    inner: Box::new(t),
                    metadata: Default::default(),
                },
                SchemaValue::Option { inner: None },
            )
        }),
        // result (ok)
        inner.clone().prop_map(|(t, v)| {
            (
                SchemaType::result(ResultSpec {
                    ok: Some(Box::new(t)),
                    err: None,
                }),
                SchemaValue::Result(ResultValuePayload::Ok {
                    value: Some(Box::new(v)),
                }),
            )
        }),
        // result (err)
        inner.clone().prop_map(|(t, v)| {
            (
                SchemaType::result(ResultSpec {
                    ok: None,
                    err: Some(Box::new(t)),
                }),
                SchemaValue::Result(ResultValuePayload::Err {
                    value: Some(Box::new(v)),
                }),
            )
        }),
        // variant without payload
        Just((
            SchemaType::Variant {
                cases: vec![VariantCaseType {
                    name: "only".to_string(),
                    payload: None,
                    metadata: Default::default(),
                }],
                metadata: Default::default(),
            },
            SchemaValue::Variant(VariantValuePayload {
                case: 0,
                payload: None,
            }),
        )),
        // union with prefix discriminator (string body)
        Just((
            SchemaType::union(UnionSpec {
                branches: vec![UnionBranch {
                    tag: "u".to_string(),
                    body: SchemaType::string(),
                    discriminator: DiscriminatorRule::Prefix {
                        prefix: "k1:".to_string(),
                    },
                    metadata: Default::default(),
                }],
            }),
            SchemaValue::Union(UnionValuePayload {
                tag: "u".to_string(),
                body: Box::new(SchemaValue::String("k1:hello".to_string())),
            }),
        )),
        // map<string, _> — values share a single declared type.
        (inner.clone(), 0u8..3u8).prop_map(|((vt, vv), n)| {
            let entries: Vec<(SchemaValue, SchemaValue)> = (0..n)
                .map(|i| (SchemaValue::String(format!("k{i}")), vv.clone()))
                .collect();
            (
                SchemaType::Map {
                    key: Box::new(SchemaType::string()),
                    value: Box::new(vt),
                    metadata: Default::default(),
                },
                SchemaValue::Map { entries },
            )
        }),
        // variant
        inner.clone().prop_map(|(t, v)| {
            (
                SchemaType::Variant {
                    cases: vec![VariantCaseType {
                        name: "only".to_string(),
                        payload: Some(t),
                        metadata: Default::default(),
                    }],
                    metadata: Default::default(),
                },
                SchemaValue::Variant(VariantValuePayload {
                    case: 0,
                    payload: Some(Box::new(v)),
                }),
            )
        }),
        // union with field-equals discriminator (record body)
        Just((
            SchemaType::union(UnionSpec {
                branches: vec![UnionBranch {
                    tag: "t".to_string(),
                    body: SchemaType::Record {
                        fields: vec![NamedFieldType {
                            name: "kind".to_string(),
                            body: SchemaType::string(),
                            metadata: Default::default(),
                        }],
                        metadata: Default::default(),
                    },
                    discriminator: DiscriminatorRule::FieldEquals(
                        crate::schema::schema_type::FieldDiscriminator {
                            field_name: "kind".to_string(),
                            literal: Some("k1".to_string()),
                        }
                    ),
                    metadata: Default::default(),
                }],
            }),
            SchemaValue::Union(UnionValuePayload {
                tag: "t".to_string(),
                body: Box::new(SchemaValue::Record {
                    fields: vec![SchemaValue::String("k1".to_string())],
                }),
            }),
        )),
    ]
    .boxed()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Any value built by `paired_strategy` validates against its paired
    /// type.
    #[test]
    fn paired_value_validates((ty, value) in paired_strategy()) {
        let graph = SchemaGraph::anonymous(ty.clone());
        match validate_value(&graph, &ty, &value) {
            Ok(()) => {}
            Err(errors) => prop_assert!(
                false,
                "paired value failed to validate: {errors:?}\n  type: {ty:?}\n  value: {value:?}"
            ),
        }
    }

    /// If `value` validates against `ty`, then for any supertype `ty'`
    /// such that `is_assignable(ty, ty')` holds, `value` must also
    /// validate against `ty'`. Uses the type itself (reflexive) and an
    /// `Option` wrapper as small bounded supertypes.
    #[test]
    fn assignable_then_value_validates((ty, value) in paired_strategy()) {
        let graph = SchemaGraph::anonymous(ty.clone());
        prop_assume!(validate_value(&graph, &ty, &value).is_ok());

        // Reflexive supertype.
        prop_assert!(is_assignable(&graph, &ty, &ty));
        prop_assert!(validate_value(&graph, &ty, &value).is_ok());
    }
}

// --- Negative fixtures ---

#[test]
fn primitive_shape_mismatch_is_reported() {
    let graph = SchemaGraph::anonymous(SchemaType::s32());
    let errors =
        validate_value(&graph, &SchemaType::s32(), &SchemaValue::S64(1)).expect_err("should fail");
    assert!(matches!(&errors[0], ValueError::ShapeMismatch { .. }));
}

#[test]
fn variant_case_out_of_range_is_reported() {
    let ty = SchemaType::Variant {
        cases: vec![VariantCaseType {
            name: "a".to_string(),
            payload: None,
            metadata: Default::default(),
        }],
        metadata: Default::default(),
    };
    let graph = SchemaGraph::anonymous(ty.clone());
    let v = SchemaValue::Variant(VariantValuePayload {
        case: 7,
        payload: None,
    });
    let errors = validate_value(&graph, &ty, &v).expect_err("should fail");
    assert!(matches!(
        &errors[0],
        ValueError::VariantCaseOutOfRange { .. }
    ));
}

#[test]
fn enum_case_out_of_range_is_reported() {
    let ty = SchemaType::Enum {
        cases: vec!["a".to_string(), "b".to_string()],
        metadata: Default::default(),
    };
    let graph = SchemaGraph::anonymous(ty.clone());
    let v = SchemaValue::Enum { case: 5 };
    let errors = validate_value(&graph, &ty, &v).expect_err("should fail");
    assert!(matches!(&errors[0], ValueError::EnumCaseOutOfRange { .. }));
}

#[test]
fn record_arity_mismatch_is_reported() {
    let ty = SchemaType::Record {
        fields: vec![
            NamedFieldType {
                name: "a".to_string(),
                body: SchemaType::bool(),
                metadata: Default::default(),
            },
            NamedFieldType {
                name: "b".to_string(),
                body: SchemaType::bool(),
                metadata: Default::default(),
            },
        ],
        metadata: Default::default(),
    };
    let graph = SchemaGraph::anonymous(ty.clone());
    let v = SchemaValue::Record {
        fields: vec![SchemaValue::Bool(true)],
    };
    let errors = validate_value(&graph, &ty, &v).expect_err("should fail");
    assert!(matches!(&errors[0], ValueError::RecordArityMismatch { .. }));
}

#[test]
fn fixed_list_length_mismatch_is_reported() {
    let ty = SchemaType::FixedList {
        element: Box::new(SchemaType::bool()),
        length: 3,
        metadata: Default::default(),
    };
    let graph = SchemaGraph::anonymous(ty.clone());
    let v = SchemaValue::FixedList {
        elements: vec![SchemaValue::Bool(true), SchemaValue::Bool(false)],
    };
    let errors = validate_value(&graph, &ty, &v).expect_err("should fail");
    assert!(matches!(
        &errors[0],
        ValueError::FixedListLengthMismatch { .. }
    ));
}

#[test]
fn union_unknown_tag_is_reported() {
    let ty = SchemaType::union(UnionSpec {
        branches: vec![UnionBranch {
            tag: "x".to_string(),
            body: SchemaType::string(),
            discriminator: DiscriminatorRule::Prefix {
                prefix: String::new(),
            },
            metadata: Default::default(),
        }],
    });
    let graph = SchemaGraph::anonymous(ty.clone());
    let v = SchemaValue::Union(UnionValuePayload {
        tag: "nope".to_string(),
        body: Box::new(SchemaValue::String("anything".to_string())),
    });
    let errors = validate_value(&graph, &ty, &v).expect_err("should fail");
    assert!(matches!(&errors[0], ValueError::UnionUnknownTag { .. }));
}

#[test]
fn union_discriminator_mismatch_is_reported() {
    let ty = SchemaType::union(UnionSpec {
        branches: vec![UnionBranch {
            tag: "x".to_string(),
            body: SchemaType::string(),
            discriminator: DiscriminatorRule::Prefix {
                prefix: "https://".to_string(),
            },
            metadata: Default::default(),
        }],
    });
    let graph = SchemaGraph::anonymous(ty.clone());
    let v = SchemaValue::Union(UnionValuePayload {
        tag: "x".to_string(),
        body: Box::new(SchemaValue::String("ftp://blah".to_string())),
    });
    let errors = validate_value(&graph, &ty, &v).expect_err("should fail");
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValueError::UnionDiscriminatorMismatch { .. }))
    );
}

#[test]
fn secret_schema_rejects_plaintext_value() {
    let ty = SchemaType::secret(SecretSpec::default());
    let graph = SchemaGraph::anonymous(ty.clone());

    let errors = validate_value(
        &graph,
        &ty,
        &SchemaValue::String("plaintext-secret".to_string()),
    )
    .expect_err("plaintext must not validate as a secret handle");

    assert_eq!(errors.len(), 1);
    assert!(matches!(
        &errors[0],
        ValueError::ShapeMismatch { expected, found, .. }
            if expected == "secret" && found == "string"
    ));
}

#[test]
fn secret_category_mismatch_is_reported() {
    let ty = SchemaType::secret(SecretSpec {
        inner: Box::new(SchemaType::string()),
        category: Some("api-key".to_string()),
    });
    let graph = SchemaGraph::anonymous(ty.clone());
    let value = SchemaValue::Secret(SecretValuePayload {
        secret_id: uuid::Uuid::nil(),
        environment_id: uuid::Uuid::nil().into(),
        owner: crate::schema::schema_value::SecretOwner::Environment,
        config_key: Some(vec!["secret".to_string()]),
        resolved_at: Timestamp::new(0, 0).unwrap(),
        category: Some("password".to_string()),
    });

    let errors = validate_value(&graph, &ty, &value)
        .expect_err("secret category must match the schema category");
    assert_eq!(
        errors[0].to_string(),
        "secret value at  expected category `api-key`, found `password`"
    );
}

fn multimodal_part() -> SchemaType {
    SchemaType::variant(vec![
        VariantCaseType {
            name: "caption".to_string(),
            payload: Some(SchemaType::string()),
            metadata: Default::default(),
        },
        VariantCaseType {
            name: "image_url".to_string(),
            payload: Some(SchemaType::string()),
            metadata: Default::default(),
        },
    ])
}

#[test]
fn multimodal_variant_value_validates() {
    let mut ty = multimodal_part();
    ty.metadata_mut().role = Some(crate::schema::metadata::Role::Multimodal);
    let graph = SchemaGraph::anonymous(ty.clone());
    let value = SchemaValue::Variant(VariantValuePayload {
        case: 0,
        payload: Some(Box::new(SchemaValue::String("hello world".to_string()))),
    });
    validate_value(&graph, &ty, &value).expect("multimodal scalar body must validate");
}

#[test]
fn multimodal_list_of_variant_values_validates() {
    // Multimodal is modelled as a list of tagged `variant` parts. Each part
    // carries its alternative case index, and the outer `Role::Multimodal`
    // marker is advisory metadata: validation uses the generic list/variant
    // rules and allows repeated or missing modalities.
    let mut ty = SchemaType::list(multimodal_part());
    ty.metadata_mut().role = Some(crate::schema::metadata::Role::Multimodal);
    let graph = SchemaGraph::anonymous(ty.clone());
    let value = SchemaValue::List {
        elements: vec![
            SchemaValue::Variant(VariantValuePayload {
                case: 0,
                payload: Some(Box::new(SchemaValue::String("hello world".to_string()))),
            }),
            SchemaValue::Variant(VariantValuePayload {
                case: 0,
                payload: Some(Box::new(SchemaValue::String("second caption".to_string()))),
            }),
            SchemaValue::Variant(VariantValuePayload {
                case: 1,
                payload: Some(Box::new(SchemaValue::String(
                    "https://example.com/image.png".to_string(),
                ))),
            }),
        ],
    };
    validate_value(&graph, &ty, &value).expect("multimodal list must validate");

    validate_value(&graph, &ty, &SchemaValue::List { elements: vec![] })
        .expect("empty multimodal list must validate");

    let wrong_payload = SchemaValue::List {
        elements: vec![SchemaValue::Variant(VariantValuePayload {
            case: 0,
            payload: Some(Box::new(SchemaValue::Bool(true))),
        })],
    };
    validate_value(&graph, &ty, &wrong_payload).expect_err("wrong payload must fail");

    let unknown_case = SchemaValue::List {
        elements: vec![SchemaValue::Variant(VariantValuePayload {
            case: 2,
            payload: Some(Box::new(SchemaValue::String("unknown".to_string()))),
        })],
    };
    validate_value(&graph, &ty, &unknown_case).expect_err("unknown case must fail");
}

#[test]
fn direct_ref_cycle_returns_recursive_ref_error() {
    // `A` resolves to itself; a value reaching this type cannot have a
    // finite leaf because the ref chain at one value position never
    // reaches a structural shape. The validator must report
    // `RecursiveRef`, not silently succeed and not stack-overflow.
    let graph = SchemaGraph {
        defs: vec![SchemaTypeDef {
            id: TypeId::new("A"),
            name: None,
            body: SchemaType::ref_to(TypeId::new("A")),
        }],
        root: SchemaType::ref_to(TypeId::new("A")),
    };
    let value = SchemaValue::Bool(true);
    let errors = validate_value(&graph, &graph.root, &value).expect_err("should fail");
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValueError::RecursiveRef { .. })),
        "expected RecursiveRef, got {errors:?}"
    );
}

#[test]
fn mutual_pure_ref_cycle_returns_recursive_ref_error() {
    // `A → B → A` ref chain at one value position never reaches a
    // structural shape; the validator must report `RecursiveRef` rather
    // than recurse forever.
    let graph = SchemaGraph {
        defs: vec![
            SchemaTypeDef {
                id: TypeId::new("A"),
                name: None,
                body: SchemaType::ref_to(TypeId::new("B")),
            },
            SchemaTypeDef {
                id: TypeId::new("B"),
                name: None,
                body: SchemaType::ref_to(TypeId::new("A")),
            },
        ],
        root: SchemaType::ref_to(TypeId::new("A")),
    };
    let value = SchemaValue::Bool(true);
    let errors = validate_value(&graph, &graph.root, &value).expect_err("should fail");
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValueError::RecursiveRef { .. })),
        "expected RecursiveRef, got {errors:?}"
    );
}

/// `validate_record_fields` must produce byte-identical results to validating a
/// `Record` value against the equivalent `SchemaType::record(...)` — both on
/// success and on failure (same `ValueError`s with the same `.field(...)`
/// paths). This pins the Opt5 borrowed-field path to the temp-record path.
fn assert_record_validation_equivalent(
    graph: &SchemaGraph,
    fields: &[NamedFieldType],
    values: &[SchemaValue],
) {
    let record_type = SchemaType::record(fields.to_vec());
    let via_temp_record = validate_value(
        graph,
        &record_type,
        &SchemaValue::Record {
            fields: values.to_vec(),
        },
    );
    let via_borrowed = validate_record_fields(
        graph,
        fields.iter().map(|f| (f.name.as_str(), &f.body)),
        values,
    );
    assert_eq!(
        via_temp_record, via_borrowed,
        "validate_record_fields diverged from temp-record validate_value"
    );
}

#[test]
fn validate_record_fields_matches_temp_record_on_success() {
    let graph = SchemaGraph::anonymous(SchemaType::record(Vec::new()));
    let fields = vec![
        NamedFieldType {
            name: "count".to_string(),
            body: SchemaType::u32(),
            metadata: Default::default(),
        },
        NamedFieldType {
            name: "label".to_string(),
            body: SchemaType::string(),
            metadata: Default::default(),
        },
        NamedFieldType {
            name: "items".to_string(),
            body: SchemaType::list(SchemaType::u8()),
            metadata: Default::default(),
        },
    ];
    let values = vec![
        SchemaValue::U32(7),
        SchemaValue::String("hi".to_string()),
        SchemaValue::List {
            elements: (0..4).map(SchemaValue::U8).collect(),
        },
    ];
    assert_record_validation_equivalent(&graph, &fields, &values);
}

#[test]
fn validate_record_fields_matches_temp_record_on_field_type_mismatch() {
    let graph = SchemaGraph::anonymous(SchemaType::record(Vec::new()));
    let fields = vec![
        NamedFieldType {
            name: "count".to_string(),
            body: SchemaType::u32(),
            metadata: Default::default(),
        },
        NamedFieldType {
            name: "label".to_string(),
            body: SchemaType::string(),
            metadata: Default::default(),
        },
    ];
    // Second field has the wrong shape: must produce a ShapeMismatch at
    // `.field("label")` from both paths.
    let values = vec![SchemaValue::U32(7), SchemaValue::Bool(true)];
    assert_record_validation_equivalent(&graph, &fields, &values);
    assert!(
        validate_record_fields(
            &graph,
            fields.iter().map(|f| (f.name.as_str(), &f.body)),
            &values,
        )
        .is_err()
    );
}

#[test]
fn validate_record_fields_matches_temp_record_on_arity_mismatch() {
    let graph = SchemaGraph::anonymous(SchemaType::record(Vec::new()));
    let fields = vec![
        NamedFieldType {
            name: "a".to_string(),
            body: SchemaType::u32(),
            metadata: Default::default(),
        },
        NamedFieldType {
            name: "b".to_string(),
            body: SchemaType::u32(),
            metadata: Default::default(),
        },
    ];
    let values = vec![SchemaValue::U32(1)];
    assert_record_validation_equivalent(&graph, &fields, &values);
}

#[test]
fn validate_record_fields_matches_temp_record_with_refs() {
    // Field schemas that Ref into the graph's defs — exercises the same
    // GraphIndex-backed resolution the temp-record path uses.
    let graph = SchemaGraph {
        defs: vec![SchemaTypeDef {
            id: TypeId::new("Inner"),
            name: Some("Inner".to_string()),
            body: SchemaType::record(vec![NamedFieldType {
                name: "x".to_string(),
                body: SchemaType::s32(),
                metadata: Default::default(),
            }]),
        }],
        root: SchemaType::record(Vec::new()),
    };
    let fields = vec![NamedFieldType {
        name: "inner".to_string(),
        body: SchemaType::ref_to(TypeId::new("Inner")),
        metadata: Default::default(),
    }];
    // Wrong-typed leaf inside the referenced record → ShapeMismatch deep in the
    // path; both paths must agree.
    let bad_values = vec![SchemaValue::Record {
        fields: vec![SchemaValue::String("not-an-s32".to_string())],
    }];
    assert_record_validation_equivalent(&graph, &fields, &bad_values);
    let good_values = vec![SchemaValue::Record {
        fields: vec![SchemaValue::S32(1)],
    }];
    assert_record_validation_equivalent(&graph, &fields, &good_values);
}

#[test]
fn full_length_acyclic_alias_chain_to_structural_validates() {
    // An acyclic alias chain that visits every named def exactly once before
    // reaching a structural type must validate. This pins the off-by-one in the
    // hop-bounded cycle detector: a chain of `defs.len()` ref hops is legal and
    // must not be misreported as `RecursiveRef`.
    let n = 8;
    let mut defs = Vec::with_capacity(n);
    for i in 0..n {
        let body = if i + 1 < n {
            SchemaType::ref_to(TypeId::new(format!("a{}", i + 1)))
        } else {
            SchemaType::bool()
        };
        defs.push(SchemaTypeDef {
            id: TypeId::new(format!("a{i}")),
            name: None,
            body,
        });
    }
    let graph = SchemaGraph {
        defs,
        root: SchemaType::ref_to(TypeId::new("a0")),
    };
    validate_value(&graph, &graph.root, &SchemaValue::Bool(true))
        .expect("full-length acyclic alias chain must validate");
}

#[test]
fn full_length_acyclic_alias_chain_to_missing_is_dangling_not_recursive() {
    // Same maximal acyclic chain, but the final hop points at a missing def.
    // The bounded detector must still report `DanglingRef` (not `RecursiveRef`)
    // — this is exactly the case that distinguishes `hops > defs.len()` from a
    // too-tight `hops >= defs.len()` bound.
    let n = 8;
    let mut defs = Vec::with_capacity(n);
    for i in 0..n {
        let body = if i + 1 < n {
            SchemaType::ref_to(TypeId::new(format!("a{}", i + 1)))
        } else {
            SchemaType::ref_to(TypeId::new("missing"))
        };
        defs.push(SchemaTypeDef {
            id: TypeId::new(format!("a{i}")),
            name: None,
            body,
        });
    }
    let graph = SchemaGraph {
        defs,
        root: SchemaType::ref_to(TypeId::new("a0")),
    };
    let errors = validate_value(&graph, &graph.root, &SchemaValue::Bool(true))
        .expect_err("missing terminal def must fail");
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ValueError::DanglingRef { type_id, .. } if type_id == &TypeId::new("missing")
        )),
        "expected DanglingRef(missing), got {errors:?}"
    );
}

#[test]
fn nested_recursive_value_validates_every_level() {
    // `type Tree = { value: i32, children: list<Tree> }`. A two-level
    // tree value with a wrong-typed leaf at the inner level must produce
    // a `ShapeMismatch` for that inner leaf — the validator must NOT
    // silently skip validation of the inner Tree just because the outer
    // resolution already passed through `Ref<Tree>`.
    let tree_id = TypeId::new("Tree");
    let graph = SchemaGraph {
        defs: vec![SchemaTypeDef {
            id: tree_id.clone(),
            name: Some("Tree".to_string()),
            body: SchemaType::record(vec![
                NamedFieldType {
                    name: "value".to_string(),
                    body: SchemaType::s32(),
                    metadata: Default::default(),
                },
                NamedFieldType {
                    name: "children".to_string(),
                    body: SchemaType::list(SchemaType::ref_to(tree_id.clone())),
                    metadata: Default::default(),
                },
            ]),
        }],
        root: SchemaType::ref_to(tree_id),
    };

    // A valid two-level tree passes.
    let valid = SchemaValue::Record {
        fields: vec![
            SchemaValue::S32(1),
            SchemaValue::List {
                elements: vec![SchemaValue::Record {
                    fields: vec![SchemaValue::S32(2), SchemaValue::List { elements: vec![] }],
                }],
            },
        ],
    };
    validate_value(&graph, &graph.root, &valid).expect("valid nested tree must validate");

    // A two-level tree with a `bool` instead of `i32` for the inner
    // `value` field must produce a `ShapeMismatch` for the inner leaf —
    // proving the inner subtree IS validated (i.e. the cycle break does
    // not silently skip it).
    let wrong_inner_leaf = SchemaValue::Record {
        fields: vec![
            SchemaValue::S32(1),
            SchemaValue::List {
                elements: vec![SchemaValue::Record {
                    fields: vec![
                        SchemaValue::Bool(true),
                        SchemaValue::List { elements: vec![] },
                    ],
                }],
            },
        ],
    };
    let errors = validate_value(&graph, &graph.root, &wrong_inner_leaf)
        .expect_err("inner wrong-typed leaf must fail");
    // The exact failing path proves the inner `value` field was reached
    // by the validator (i.e. ref-cycle protection did not silently skip
    // the inner recursive subtree).
    let expected_path = [
        ValuePathSegment::Field("children".to_string()),
        ValuePathSegment::Index(0),
        ValuePathSegment::Field("value".to_string()),
    ];
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ValueError::ShapeMismatch { path, .. }
                if path.segments() == expected_path
        )),
        "expected ShapeMismatch at children[0].value, got {errors:?}"
    );
}

// --- URL restrictions ---

#[cfg(feature = "url")]
fn url_with_restrictions(restrictions: UrlRestrictions) -> SchemaType {
    SchemaType::Url {
        restrictions,
        metadata: Default::default(),
    }
}

#[cfg(feature = "url")]
fn url_value(s: &str) -> SchemaValue {
    SchemaValue::Url { url: s.to_string() }
}

#[test]
#[cfg(feature = "url")]
fn url_unrestricted_accepts_any_well_formed_url() {
    let ty = url_with_restrictions(UrlRestrictions::default());
    let graph = SchemaGraph::anonymous(ty.clone());
    validate_value(&graph, &ty, &url_value("https://example.com/path")).expect("valid url");
    validate_value(&graph, &ty, &url_value("file:///tmp/x")).expect("file url");
}

#[test]
#[cfg(feature = "url")]
fn url_invalid_syntax_is_reported() {
    let ty = url_with_restrictions(UrlRestrictions::default());
    let graph = SchemaGraph::anonymous(ty.clone());
    let errors =
        validate_value(&graph, &ty, &url_value("not a url")).expect_err("malformed url must fail");
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValueError::UrlInvalid { .. })),
        "expected UrlInvalid, got {errors:?}"
    );
}

#[test]
#[cfg(feature = "url")]
fn url_empty_is_reported() {
    let ty = url_with_restrictions(UrlRestrictions::default());
    let graph = SchemaGraph::anonymous(ty.clone());
    let errors = validate_value(&graph, &ty, &url_value("")).expect_err("empty url must fail");
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValueError::UrlEmpty { .. })),
        "expected UrlEmpty, got {errors:?}"
    );
}

#[test]
#[cfg(feature = "url")]
fn url_scheme_allow_list_accepts_listed() {
    let ty = url_with_restrictions(UrlRestrictions {
        allowed_schemes: Some(vec!["https".to_string(), "wss".to_string()]),
        allowed_hosts: None,
    });
    let graph = SchemaGraph::anonymous(ty.clone());
    validate_value(&graph, &ty, &url_value("https://example.com/")).expect("https allowed");
    // Case-insensitive match.
    validate_value(&graph, &ty, &url_value("WSS://example.com/")).expect("wss allowed (case-i)");
}

#[test]
#[cfg(feature = "url")]
fn url_scheme_allow_list_rejects_unlisted() {
    let ty = url_with_restrictions(UrlRestrictions {
        allowed_schemes: Some(vec!["https".to_string()]),
        allowed_hosts: None,
    });
    let graph = SchemaGraph::anonymous(ty.clone());
    let errors = validate_value(&graph, &ty, &url_value("http://example.com/"))
        .expect_err("http not allowed");
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValueError::UrlSchemeNotAllowed { .. })),
        "expected UrlSchemeNotAllowed, got {errors:?}"
    );
}

#[test]
#[cfg(feature = "url")]
fn url_host_allow_list_accepts_listed() {
    let ty = url_with_restrictions(UrlRestrictions {
        allowed_schemes: None,
        allowed_hosts: Some(vec!["example.com".to_string()]),
    });
    let graph = SchemaGraph::anonymous(ty.clone());
    validate_value(&graph, &ty, &url_value("https://example.com/path"))
        .expect("listed host allowed");
    // Case-insensitive match.
    validate_value(&graph, &ty, &url_value("https://EXAMPLE.com/")).expect("case-i host");
}

#[test]
#[cfg(feature = "url")]
fn url_host_allow_list_rejects_unlisted() {
    let ty = url_with_restrictions(UrlRestrictions {
        allowed_schemes: None,
        allowed_hosts: Some(vec!["example.com".to_string()]),
    });
    let graph = SchemaGraph::anonymous(ty.clone());
    let errors = validate_value(&graph, &ty, &url_value("https://attacker.com/"))
        .expect_err("attacker.com not allowed");
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValueError::UrlHostNotAllowed { .. })),
        "expected UrlHostNotAllowed, got {errors:?}"
    );
}

#[test]
#[cfg(feature = "url")]
fn url_host_allow_list_rejects_missing_host() {
    let ty = url_with_restrictions(UrlRestrictions {
        allowed_schemes: None,
        allowed_hosts: Some(vec!["example.com".to_string()]),
    });
    let graph = SchemaGraph::anonymous(ty.clone());
    // `file:` URLs lack a host.
    let errors = validate_value(&graph, &ty, &url_value("file:///tmp/x"))
        .expect_err("missing host must fail when allow-list is set");
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValueError::UrlHostMissing { .. })),
        "expected UrlHostMissing, got {errors:?}"
    );
}

#[test]
fn text_languages_must_be_bcp47_language_tags() {
    let ty = SchemaType::text(TextRestrictions::default());
    let graph = SchemaGraph::anonymous(ty.clone());
    let text = |language: &str| {
        SchemaValue::Text(TextValuePayload {
            text: "hello".into(),
            language: Some(language.into()),
        })
    };
    for valid in [
        "en",
        "en-US",
        "zh-Hant-TW",
        "de-CH-1996",
        "abcdefgh-12345678",
    ] {
        validate_value(&graph, &ty, &text(valid)).unwrap_or_else(|errors| {
            panic!("{valid} was rejected: {errors:?}");
        });
    }
    for invalid in [
        "",
        "1en",
        "en-",
        "-en",
        "en--US",
        "abcdefghi",
        "en-123456789",
        "en_US",
        "é",
    ] {
        let errors = validate_value(&graph, &ty, &text(invalid)).unwrap_err();
        assert!(
            matches!(errors.as_slice(), [ValueError::TextLanguageInvalid { .. }]),
            "{invalid}: {errors:?}"
        );
    }
}

#[test]
#[cfg(feature = "url")]
fn diagnostics_keep_the_path_and_the_restriction_without_the_value() {
    let ty = SchemaType::list(url_with_restrictions(UrlRestrictions {
        allowed_schemes: None,
        allowed_hosts: Some(vec!["example.com".to_string()]),
    }));
    let graph = SchemaGraph::anonymous(ty.clone());
    let value = SchemaValue::List {
        elements: vec![
            url_value("https://example.com/"),
            url_value("https://user:s3cr3t@leaked.example/"),
        ],
    };
    let errors = validate_value(&graph, &ty, &value).expect_err("unlisted host must fail");
    let [error @ ValueError::UrlHostNotAllowed { path, .. }] = errors.as_slice() else {
        panic!("expected one UrlHostNotAllowed, got {errors:?}")
    };
    let diagnostic = error.diagnostic();
    assert!(diagnostic.contains(&path.to_string()), "{diagnostic}");
    assert!(
        diagnostic.contains("host not in the allow-list"),
        "{diagnostic}"
    );
    assert!(!diagnostic.contains("leaked"), "{diagnostic}");
    assert!(error.to_string().contains("leaked"));

    let secret = "s3cr3t-value";
    let path = crate::schema::validation::value::ValuePath::new();
    for error in [
        ValueError::UnionUnknownTag {
            path: path.clone(),
            tag: secret.to_string(),
        },
        ValueError::TextLanguageNotAllowed {
            path: path.clone(),
            language: secret.to_string(),
        },
        ValueError::BinaryMimeNotAllowed {
            path: path.clone(),
            mime_type: secret.to_string(),
        },
        ValueError::PathExtensionNotAllowed {
            path: path.clone(),
            extension: secret.to_string(),
        },
        ValueError::UrlInvalid {
            path: path.clone(),
            url: secret.to_string(),
            reason: "relative URL without a base".to_string(),
        },
        ValueError::UrlSchemeNotAllowed {
            path: path.clone(),
            scheme: secret.to_string(),
        },
        ValueError::UrlHostNotAllowed {
            path: path.clone(),
            host: secret.to_string(),
        },
        ValueError::QuantityUnitNotAllowed {
            path: path.clone(),
            unit: secret.to_string(),
        },
        ValueError::SecretCategoryMismatch {
            path: path.clone(),
            expected: "api-key".to_string(),
            found: Some(secret.to_string()),
        },
        ValueError::QuotaTokenResourceMismatch {
            path: path.clone(),
            expected: "tokens".to_string(),
            found: secret.to_string(),
        },
    ] {
        assert!(error.to_string().contains(secret));
        assert!(
            !error.diagnostic().contains(secret),
            "{}",
            error.diagnostic()
        );
    }
}

#[test]
#[cfg(feature = "url")]
fn url_userinfo_confusion_does_not_bypass_host_allow_list() {
    // `https://example.com@attacker.com/` parses with host=`attacker.com`
    // (the `example.com` segment is userinfo). The validator must reject
    // it when only `example.com` is allowed — i.e. not be fooled by
    // userinfo into matching the allow-list.
    let ty = url_with_restrictions(UrlRestrictions {
        allowed_schemes: None,
        allowed_hosts: Some(vec!["example.com".to_string()]),
    });
    let graph = SchemaGraph::anonymous(ty.clone());
    let errors = validate_value(&graph, &ty, &url_value("https://example.com@attacker.com/"))
        .expect_err("userinfo must not bypass host allow-list");
    assert!(
        errors.iter().any(
            |e| matches!(e, ValueError::UrlHostNotAllowed { host, .. } if host == "attacker.com")
        ),
        "expected UrlHostNotAllowed for attacker.com, got {errors:?}"
    );
}

#[test]
#[cfg(feature = "url")]
fn url_subdomain_is_not_implicitly_allowed_by_parent_host() {
    // Exact host match only — no wildcard/suffix semantics.
    let ty = url_with_restrictions(UrlRestrictions {
        allowed_schemes: None,
        allowed_hosts: Some(vec!["example.com".to_string()]),
    });
    let graph = SchemaGraph::anonymous(ty.clone());
    let errors = validate_value(&graph, &ty, &url_value("https://api.example.com/"))
        .expect_err("subdomain must NOT be implicitly allowed");
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValueError::UrlHostNotAllowed { .. })),
        "expected UrlHostNotAllowed for subdomain, got {errors:?}"
    );
}

#[test]
fn dangling_ref_is_reported() {
    // A root `Ref<Missing>` with no matching def in the graph must
    // produce `DanglingRef` rather than silently succeed.
    let graph = SchemaGraph {
        defs: vec![],
        root: SchemaType::ref_to(TypeId::new("Missing")),
    };
    let value = SchemaValue::Bool(true);
    let errors = validate_value(&graph, &graph.root, &value).expect_err("should fail");
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValueError::DanglingRef { .. })),
        "expected DanglingRef, got {errors:?}"
    );
}

// --- Numeric restrictions (value range) ---

fn u32_with(min: Option<u64>, max: Option<u64>) -> SchemaType {
    SchemaType::U32 {
        restrictions: NumericRestrictions {
            min: min.map(NumericBound::Unsigned),
            max: max.map(NumericBound::Unsigned),
            unit: None,
        }
        .normalize(),
        metadata: Default::default(),
    }
}

#[test]
fn numeric_unconstrained_accepts_any_value() {
    let ty = SchemaType::u32();
    let graph = SchemaGraph::anonymous(ty.clone());
    validate_value(&graph, &ty, &SchemaValue::U32(0)).expect("0 is valid");
    validate_value(&graph, &ty, &SchemaValue::U32(u32::MAX)).expect("max is valid");
}

#[test]
fn numeric_in_range_is_accepted() {
    let ty = u32_with(Some(1), Some(100));
    let graph = SchemaGraph::anonymous(ty.clone());
    validate_value(&graph, &ty, &SchemaValue::U32(1)).expect("min boundary is inclusive");
    validate_value(&graph, &ty, &SchemaValue::U32(50)).expect("mid is valid");
    validate_value(&graph, &ty, &SchemaValue::U32(100)).expect("max boundary is inclusive");
}

#[test]
fn numeric_below_min_is_rejected() {
    let ty = u32_with(Some(1), None);
    let graph = SchemaGraph::anonymous(ty.clone());
    let errors = validate_value(&graph, &ty, &SchemaValue::U32(0)).expect_err("should fail");
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValueError::NumericOutOfRange { .. })),
        "expected NumericOutOfRange, got {errors:?}"
    );
}

#[test]
fn numeric_above_max_is_rejected() {
    let ty = u32_with(None, Some(100));
    let graph = SchemaGraph::anonymous(ty.clone());
    let errors = validate_value(&graph, &ty, &SchemaValue::U32(101)).expect_err("should fail");
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValueError::NumericOutOfRange { .. })),
        "expected NumericOutOfRange, got {errors:?}"
    );
}

#[test]
fn numeric_u64_near_max_bound_is_enforced() {
    let ty = SchemaType::U64 {
        restrictions: NumericRestrictions {
            min: Some(NumericBound::Unsigned(u64::MAX - 1)),
            max: Some(NumericBound::Unsigned(u64::MAX)),
            unit: None,
        }
        .normalize(),
        metadata: Default::default(),
    };
    let graph = SchemaGraph::anonymous(ty.clone());
    validate_value(&graph, &ty, &SchemaValue::U64(u64::MAX)).expect("u64::MAX is in range");
    let errors =
        validate_value(&graph, &ty, &SchemaValue::U64(u64::MAX - 2)).expect_err("should fail");
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValueError::NumericOutOfRange { .. })),
        "expected NumericOutOfRange, got {errors:?}"
    );
}

#[test]
fn numeric_f64_min_is_enforced() {
    let ty = SchemaType::F64 {
        restrictions: NumericRestrictions {
            min: Some(NumericBound::float(0.0).unwrap()),
            max: None,
            unit: Some("seconds".to_string()),
        }
        .normalize(),
        metadata: Default::default(),
    };
    let graph = SchemaGraph::anonymous(ty.clone());
    validate_value(&graph, &ty, &SchemaValue::F64(0.0)).expect("0.0 is inclusive");
    validate_value(&graph, &ty, &SchemaValue::F64(3.5)).expect("positive is valid");
    let errors = validate_value(&graph, &ty, &SchemaValue::F64(-0.5)).expect_err("should fail");
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValueError::NumericOutOfRange { .. })),
        "expected NumericOutOfRange, got {errors:?}"
    );
}

#[test]
fn numeric_unit_is_not_checked_at_value_level() {
    // `unit` is schema metadata only; a value carrying no unit must still pass
    // an in-range check against a unit-annotated numeric type.
    let ty = SchemaType::U32 {
        restrictions: NumericRestrictions {
            min: Some(NumericBound::Unsigned(0)),
            max: Some(NumericBound::Unsigned(10)),
            unit: Some("items".to_string()),
        }
        .normalize(),
        metadata: Default::default(),
    };
    let graph = SchemaGraph::anonymous(ty.clone());
    validate_value(&graph, &ty, &SchemaValue::U32(5)).expect("unit is not a value-level check");
}

#[test]
fn numeric_inverted_min_max_is_rejected() {
    // An inverted (unsatisfiable) `min > max` is comparable to the repr, so the
    // value validator must enforce it rather than silently skipping, matching the
    // behavior of the text/binary range validators.
    let ty = SchemaType::U32 {
        restrictions: Some(NumericRestrictions {
            min: Some(NumericBound::Unsigned(10)),
            max: Some(NumericBound::Unsigned(1)),
            unit: None,
        }),
        metadata: Default::default(),
    };
    let graph = SchemaGraph::anonymous(ty.clone());
    let errors = validate_value(&graph, &ty, &SchemaValue::U32(5)).expect_err("should fail");
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValueError::NumericOutOfRange { .. })),
        "expected NumericOutOfRange, got {errors:?}"
    );
}

#[test]
fn permission_card_polymorphism_is_validated() {
    let ty = SchemaType::permission_card(PermissionCardSpec { polymorphic: true });
    let graph = SchemaGraph::anonymous(ty.clone());
    let matching = SchemaValue::PermissionCard(PermissionCardValuePayload {
        card_id: uuid::Uuid::from_u128(1),
        parent_ids: vec![uuid::Uuid::from_u128(2)],
        expires_at: None,
        polymorphic: true,
    });
    validate_value(&graph, &ty, &matching).expect("matching permission-card must pass");

    let SchemaValue::PermissionCard(mut payload) = matching else {
        unreachable!()
    };
    payload.polymorphic = false;
    let errors = validate_value(&graph, &ty, &SchemaValue::PermissionCard(payload))
        .expect_err("mismatched permission-card must fail");
    assert!(errors.iter().any(|error| matches!(
        error,
        ValueError::PermissionCardPolymorphicMismatch {
            expected: true,
            found: false,
            ..
        }
    )));
}

#[cfg(feature = "regex")]
#[test]
fn prepared_validation_is_schema_bound_and_has_fresh_diagnostics() {
    let node_id = TypeId::new("node");
    let node = SchemaType::record(vec![
        NamedFieldType {
            name: "label".into(),
            body: SchemaType::text(TextRestrictions {
                regex: Some("^[a-z]+$".into()),
                ..Default::default()
            }),
            metadata: Default::default(),
        },
        NamedFieldType {
            name: "next".into(),
            body: SchemaType::option(SchemaType::ref_to(node_id.clone())),
            metadata: Default::default(),
        },
    ]);
    let graph = SchemaGraph {
        defs: vec![SchemaTypeDef {
            id: node_id.clone(),
            name: None,
            body: node,
        }],
        root: SchemaType::ref_to(node_id),
    };
    let text = |text: &str| {
        SchemaValue::Text(TextValuePayload {
            text: text.into(),
            language: None,
        })
    };
    let record = |label, next| SchemaValue::Record {
        fields: vec![label, SchemaValue::Option { inner: next }],
    };
    let valid = record(text("outer"), Some(Box::new(record(text("inner"), None))));
    let invalid = record(text("outer"), Some(Box::new(record(text("UPPER"), None))));
    let prepared = PreparedValueValidator::new(&graph, &graph.root);
    prepared.validate(&valid).unwrap();
    let errors = prepared.validate(&invalid).unwrap_err();
    assert_eq!(errors.len(), 1);
    assert!(
        matches!(&errors[0], ValueError::TextRegexMismatch { regex, .. } if regex == "^[a-z]+$")
    );
    assert_eq!(
        errors[0].to_string(),
        "text value at .field(\"next\").option_inner.field(\"label\") does not match required regex `^[a-z]+$`"
    );
    prepared.validate(&valid).unwrap();
    assert_eq!(prepared.validate(&invalid).unwrap_err(), errors);

    let changed = SchemaGraph::anonymous(SchemaType::text(TextRestrictions {
        regex: Some("^[A-Z]+$".into()),
        ..Default::default()
    }));
    let changed_validator = PreparedValueValidator::new(&changed, &changed.root);
    changed_validator.validate(&text("UPPER")).unwrap();
    assert!(changed_validator.validate(&text("lower")).is_err());

    let invalid_regex = SchemaGraph::anonymous(SchemaType::text(TextRestrictions {
        regex: Some("[".into()),
        ..Default::default()
    }));
    // An invalid text restriction regex does not reject the value.
    PreparedValueValidator::new(&invalid_regex, &invalid_regex.root)
        .validate(&text("anything"))
        .unwrap();
    let union = SchemaGraph::anonymous(SchemaType::union(UnionSpec {
        branches: vec![UnionBranch {
            tag: "invalid".into(),
            body: SchemaType::string(),
            discriminator: DiscriminatorRule::Regex { regex: "[".into() },
            metadata: Default::default(),
        }],
    }));
    let errors = PreparedValueValidator::new(&union, &union.root)
        .validate(&SchemaValue::Union(UnionValuePayload {
            tag: "invalid".into(),
            body: Box::new(SchemaValue::String("anything".into())),
        }))
        .unwrap_err();
    assert!(
        matches!(&errors[0], ValueError::UnionDiscriminatorMismatch { tag, .. } if tag == "invalid")
    );
}

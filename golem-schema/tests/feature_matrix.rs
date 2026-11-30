use golem_schema::schema::canonical::{binary, quantity};
use golem_schema::schema::render::{from_json_value, to_json_value};
use golem_schema::schema::tool::validation::is_valid_identifier;
use golem_schema::schema::validation::{validate_graph, validate_value};
use golem_schema::schema::*;
use test_r::test;

test_r::enable!();

#[test]
fn json_depth_is_consistent_across_validation_and_native_projection() {
    let graph = SchemaGraph::anonymous(SchemaType::json());
    for depth in [126, 127, 128, 200] {
        for empty in [false, true] {
            let mut native = if empty {
                serde_json::json!([])
            } else {
                serde_json::json!("quoted \\\" [{}] \\ brackets".repeat(200))
            };
            for index in usize::from(empty)..depth {
                native = if index % 2 == 0 {
                    serde_json::json!([native])
                } else {
                    serde_json::json!({"child": native})
                };
            }
            let text = native.to_string();
            let raw = SchemaValue::Json(text.clone());
            let accepted = depth <= 127;
            assert_eq!(validate_value(&graph, &graph.root, &raw).is_ok(), accepted);
            assert_eq!(
                from_json_value(&graph, &graph.root, &native).is_ok(),
                accepted
            );
            let rendered = to_json_value(&graph, &graph.root, &raw);
            assert_eq!(rendered.is_ok(), accepted);
            if accepted {
                assert_eq!(rendered.unwrap(), native);
            } else {
                assert!(
                    rendered
                        .unwrap_err()
                        .to_string()
                        .contains("maximum depth of 127")
                );
            }
            #[cfg(feature = "serde_json_types")]
            assert_eq!(serde_json::Value::from_value(&raw).is_ok(), accepted);
            // Raw carriers preserve text without accepting it as native JSON.
            assert_eq!(
                serde_json::from_str::<SchemaValue>(&serde_json::to_string(&raw).unwrap()).unwrap(),
                raw
            );
        }
    }
}

#[test]
fn plain_values_and_constraints_work_without_rich_features() {
    let graph = SchemaGraph::anonymous(SchemaType::Text {
        restrictions: TextRestrictions {
            min_length: Some(2),
            max_length: Some(3),
            ..Default::default()
        },
        metadata: Default::default(),
    });
    validate_graph(&graph).unwrap();
    for (text, valid) in [
        ("é", false),
        ("é中", true),
        ("é中x", true),
        ("é中xy", false),
    ] {
        let value = SchemaValue::Text(TextValuePayload {
            text: text.into(),
            language: None,
        });
        assert_eq!(validate_value(&graph, &graph.root, &value).is_ok(), valid);
    }
}

fn text_regex_graph(pattern: &str) -> SchemaGraph {
    SchemaGraph::anonymous(SchemaType::Text {
        restrictions: TextRestrictions {
            min_length: Some(2),
            regex: Some(pattern.into()),
            ..Default::default()
        },
        metadata: Default::default(),
    })
}

fn text_value(text: &str) -> SchemaValue {
    SchemaValue::Text(TextValuePayload {
        text: text.into(),
        language: None,
    })
}

#[cfg(feature = "regex")]
#[test]
fn text_regex_is_checked_with_the_regex_feature() {
    let graph = text_regex_graph(r"\p{Greek}+");
    validate_graph(&graph).unwrap();
    validate_value(&graph, &graph.root, &text_value("prefix αβ suffix")).unwrap();
    let errors = validate_value(&graph, &graph.root, &text_value("abc")).unwrap_err();
    assert!(matches!(
        errors.as_slice(),
        [validation::ValueError::TextRegexMismatch { .. }]
    ));
}

#[cfg(feature = "regex")]
#[test]
fn invalid_text_regex_is_ill_formed_with_the_regex_feature() {
    let errors = validate_graph(&text_regex_graph("[")).unwrap_err();
    assert!(matches!(
        errors.as_slice(),
        [validation::SchemaError::InvalidTextRegex { .. }]
    ));
}

#[cfg(not(feature = "regex"))]
#[test]
fn text_regex_is_an_unsupported_feature_without_the_regex_feature() {
    for pattern in [r"\p{Greek}+", "["] {
        let graph = text_regex_graph(pattern);
        assert!(matches!(
            validate_graph(&graph).unwrap_err().as_slice(),
            [validation::SchemaError::UnsupportedFeature("regex")]
        ));
        for text in ["prefix αβ suffix", "abc"] {
            let errors = validate_value(&graph, &graph.root, &text_value(text)).unwrap_err();
            assert!(matches!(
                errors.as_slice(),
                [validation::ValueError::UnsupportedFeature {
                    feature: "regex",
                    ..
                }]
            ));
        }
    }
}

#[test]
fn url_validation_preserves_idna_and_scheme_contract() {
    let graph = SchemaGraph::anonymous(SchemaType::Url {
        restrictions: UrlRestrictions {
            allowed_schemes: Some(vec!["HTTPS".into()]),
            allowed_hosts: Some(vec!["xn--bcher-kva.example".into()]),
        },
        metadata: Default::default(),
    });
    validate_graph(&graph).unwrap();
    for (url, valid) in [
        ("https://bücher.example/path", true),
        ("http://bücher.example/path", false),
        ("https://other.example/path", false),
        ("not a URL", false),
    ] {
        let value = SchemaValue::Url { url: url.into() };
        let result = validate_value(&graph, &graph.root, &value);
        assert_eq!(result.is_ok(), cfg!(feature = "url") && valid);
        #[cfg(not(feature = "url"))]
        assert!(matches!(
            &result.unwrap_err()[0],
            validation::ValueError::UnsupportedFeature { feature: "url", .. }
        ));
    }
}

#[test]
fn regex_union_cannot_fall_through_when_disabled() {
    let mut graph = SchemaGraph::anonymous(SchemaType::union(UnionSpec {
        branches: vec![UnionBranch {
            tag: "greek".into(),
            body: SchemaType::string(),
            discriminator: DiscriminatorRule::Regex {
                regex: r"^\p{Greek}+$".into(),
            },
            metadata: Default::default(),
        }],
    }));
    let value = SchemaValue::Union(UnionValuePayload {
        tag: "greek".into(),
        body: Box::new(SchemaValue::String("αβ".into())),
    });
    assert_eq!(validate_graph(&graph).is_ok(), cfg!(feature = "regex"));
    assert_eq!(
        validate_value(&graph, &graph.root, &value).is_ok(),
        cfg!(feature = "regex")
    );
    let json = serde_json::json!("αβ");
    assert_eq!(
        to_json_value(&graph, &graph.root, &value).is_ok(),
        cfg!(feature = "regex")
    );
    assert_eq!(
        from_json_value(&graph, &graph.root, &json).is_ok(),
        cfg!(feature = "regex")
    );
    assert!(from_json_value(&graph, &graph.root, &serde_json::json!("abc")).is_err());

    // An unavailable regex must not be treated as a non-matching branch when
    // another discriminator matches, which could select the wrong branch.
    let SchemaType::Union { spec, .. } = &mut graph.root else {
        unreachable!()
    };
    spec.branches.push(UnionBranch {
        tag: "latin".into(),
        body: SchemaType::string(),
        discriminator: DiscriminatorRule::Prefix {
            prefix: "abc".into(),
        },
        metadata: Default::default(),
    });
    let decoded = from_json_value(&graph, &graph.root, &serde_json::json!("abcdef"));
    #[cfg(not(feature = "regex"))]
    assert!(matches!(decoded, Err(render::RenderError::Unsupported(_))));
    #[cfg(feature = "regex")]
    assert_eq!(
        decoded.unwrap(),
        SchemaValue::Union(UnionValuePayload {
            tag: "latin".into(),
            body: Box::new(SchemaValue::String("abcdef".into())),
        })
    );
}

#[test]
fn fixed_grammars_keep_their_character_sets() {
    for (mime, valid) in [
        ("A0/x!#$&^_.+-", true),
        ("a/b/c", false),
        ("a/", false),
        ("/b", false),
        ("a/b\n", false),
        ("é/b", false),
        ("a/b;c=d", false),
    ] {
        assert_eq!(
            binary::to_text(&BinaryValuePayload {
                bytes: vec![1],
                mime_type: Some(mime.into())
            })
            .is_ok(),
            valid,
            "{mime:?}"
        );
    }
    for (unit, valid) in [
        ("", true),
        ("AZ09%°µμ_/-^", true),
        ("Ω", false),
        ("²", false),
        ("kg\n", false),
        ("kg m", false),
    ] {
        assert_eq!(
            quantity::to_text(&QuantityValue {
                mantissa: 123,
                scale: 2,
                unit: unit.into()
            })
            .is_ok(),
            valid,
            "{unit:?}"
        );
    }
    for (name, valid) in [
        ("a", true),
        ("a0-9b", true),
        ("0a", false),
        ("a--b", false),
        ("a-", false),
        ("a\n", false),
        ("a-é", false),
    ] {
        assert_eq!(is_valid_identifier(name), valid, "{name:?}");
    }
}

#[cfg(feature = "regex")]
mod differential {
    use super::*;
    use proptest::prelude::*;
    use test_r::test;

    proptest! {
        #[test]
        fn fixed_grammars_match_original_regexes(
            token in "[A-Za-z0-9!#$&^_.+\\-]{1,12}",
            unit in "[A-Za-z0-9%°µμ_/\\-^]{0,12}",
            name in "[a-z][a-z0-9]{0,6}(-[a-z0-9]{1,6}){0,3}",
            inserted in any::<char>(),
        ) {
            let mime_re = regex::Regex::new(r"^[A-Za-z0-9!#$&^_.+\-]+/[A-Za-z0-9!#$&^_.+\-]+$").unwrap();
            let unit_re = regex::Regex::new(r"^[A-Za-z0-9%°µμ_/\-^]+$").unwrap();
            let name_re = regex::Regex::new(r"^[a-z][a-z0-9]*(-[a-z0-9]+)*$").unwrap();
            for mime in [format!("{token}/x"), format!("{token}{inserted}/x"), format!("x/{inserted}{token}")] {
                prop_assert_eq!(binary::to_text(&BinaryValuePayload { bytes: vec![], mime_type: Some(mime.clone()) }).is_ok(), mime_re.is_match(&mime));
            }
            for unit in [unit.clone(), format!("{unit}{inserted}")] {
                prop_assert_eq!(quantity::to_text(&QuantityValue { mantissa: 1, scale: 0, unit: unit.clone() }).is_ok(), unit.is_empty() || unit_re.is_match(&unit));
            }
            for name in [name.clone(), format!("{name}{inserted}"), format!("{inserted}{name}")] {
                prop_assert_eq!(is_valid_identifier(&name), name_re.is_match(&name));
            }
        }
    }
}

mod json_contract {
    use super::*;
    use test_r::test;

    #[test]
    fn json_syntax_and_transport_round_trips() {
        let graph = SchemaGraph::anonymous(SchemaType::json());
        validate_graph(&graph).unwrap();
        for text in ["null", "false", "1.5", "\"text\"", "[]", "{}", "1e308"] {
            let value = SchemaValue::Json(text.into());
            validate_value(&graph, &graph.root, &value).unwrap();
        }
        for text in ["", "NaN", "Infinity", "01", "1e", "{} garbage"] {
            assert!(validate_value(&graph, &graph.root, &SchemaValue::Json(text.into())).is_err());
        }
        for text in ["1e400", "-1e400", "{\"nested\":[1e400]}"] {
            // RawValue verifies JSON syntax without interpreting numeric payloads.
            serde_json::from_str::<Box<serde_json::value::RawValue>>(text).unwrap();
            let value = SchemaValue::Json(text.into());
            assert!(validate_value(&graph, &graph.root, &value).is_err());
            assert!(to_json_value(&graph, &graph.root, &value).is_err());
            #[cfg(feature = "protobuf")]
            {
                let wire = golem_schema::proto::golem::schema::SchemaValue::try_from(value.clone())
                    .unwrap();
                assert_eq!(SchemaValue::try_from(wire).unwrap(), value);
            }
            #[cfg(feature = "full")]
            {
                let mut bytes = Vec::new();
                desert_rust::serialize(&value, &mut bytes).unwrap();
                assert_eq!(
                    desert_rust::deserialize::<SchemaValue>(&bytes).unwrap(),
                    value
                );
            }
            #[cfg(all(feature = "guest", not(feature = "host")))]
            {
                use golem_schema::schema::wit::{decode_typed_owned, encode_typed_owned};
                let typed = TypedSchemaValue::new(graph.clone(), value.clone());
                assert_eq!(
                    decode_typed_owned(encode_typed_owned(typed.clone()).unwrap()).unwrap(),
                    typed
                );
            }
        }
    }

    #[test]
    fn json_numbers_follow_native_precision() {
        let graph = SchemaGraph::anonymous(SchemaType::json());
        for text in [
            "9007199254740991",
            "9007199254740992",
            "9007199254740993",
            "18446744073709551615",
            "1.5",
        ] {
            let value = SchemaValue::Json(text.into());
            validate_value(&graph, &graph.root, &value).unwrap();
            assert_eq!(
                to_json_value(&graph, &graph.root, &value)
                    .unwrap()
                    .to_string(),
                text
            );
        }
    }

    #[test]
    fn json_objects_preserve_reserved_looking_keys() {
        let graph = SchemaGraph::anonymous(SchemaType::json());
        for text in [
            r#"{"$serde_json::private::Number":"1"}"#,
            r#"{"$serde_json::private::Number":"not a number"}"#,
            r#"{"nested":[{"$serde_json::private::Number":"1"}]}"#,
        ] {
            let value = SchemaValue::Json(text.into());
            validate_value(&graph, &graph.root, &value).unwrap();
            let json = to_json_value(&graph, &graph.root, &value).unwrap();
            assert!(json.is_object());
            assert_eq!(json.to_string(), text);
            assert_eq!(
                from_json_value(&graph, &graph.root, &json).unwrap(),
                SchemaValue::Json(json.to_string())
            );
        }
    }
}

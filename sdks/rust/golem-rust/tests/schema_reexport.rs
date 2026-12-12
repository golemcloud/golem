test_r::enable!();

use golem_rust::{
    FromSchema, IntoSchema, IntoTypedSchemaValue, Quantity, QuantityUnit, Schema, SchemaValue,
    decode_typed_schema_value, encode_typed_schema_value, schema::try_into_schema_graph,
    schema_fingerprint_v1,
};
use test_r::test;

// Every golem:permissions function is available through the typed permissions API.
#[test]
fn every_permission_operation_is_exposed_through_the_typed_api() {
    use golem_rust::permissions::{
        self, Bounds, CardId, CardView, Holder, KernelModule, Lifespan, PatternGrant,
        PermissionCard, PermissionError, PersistentCard, PolymorphicPermissionCard, ScopeCard,
        ScopeParent, Timestamp, WalletCard, WalletVersionToken,
    };

    let _ = async |card: &PermissionCard| {
        let _: CardId = card.id().await;
        let _: Vec<CardId> = card.parents().await;
        let _: Option<Timestamp> = card.expires_at().await;
        let _: Result<CardView, PermissionError> = card.inspect().await;
    };
    let _ = async |card: &PermissionCard, bounds: &Bounds, lifespan: Option<&Lifespan>| {
        let _: Result<PersistentCard, PermissionError> = card.derive(bounds, lifespan).await;
    };
    let _ = async |card: PermissionCard| {
        let _: Result<u32, PermissionError> = card.revoke().await;
    };
    let _ = async |card: PermissionCard, target: &Holder| {
        let _: Result<(), PermissionError> = card.install(target).await;
    };
    let _ = async |card: &PolymorphicPermissionCard| {
        let _: CardId = card.id().await;
        let _: Vec<CardId> = card.parents().await;
        let _: Option<Timestamp> = card.expires_at().await;
        let _: Result<CardView, PermissionError> = card.inspect().await;
    };
    let _ =
        async |card: &PolymorphicPermissionCard, bounds: &Bounds, lifespan: Option<&Lifespan>| {
            let _: Result<PersistentCard, PermissionError> = card.derive(bounds, lifespan).await;
        };
    let _ = async |card: PolymorphicPermissionCard| {
        let _: Result<u32, PermissionError> = card.revoke().await;
    };
    let _ = async |card: PolymorphicPermissionCard, target: &Holder| {
        let _: Result<(), PermissionError> = card.install(target).await;
    };
    let _ = async || {
        let _: Vec<WalletCard> = permissions::wallet().await;
        let _: WalletVersionToken = permissions::wallet_version().await;
    };
    let _ = async |card: &WalletCard| {
        let _: CardId = card.id().await;
    };
    fn scope_parent(card: &WalletCard) -> ScopeParent<'_> {
        match card {
            WalletCard::Concrete(card) => ScopeParent::from(card),
            WalletCard::Template(card) => ScopeParent::from(card),
            WalletCard::Scope(card) => ScopeParent::from(card),
        }
    }
    let _: for<'a> fn(&'a WalletCard) -> ScopeParent<'a> = scope_parent;
    let _ = |card: &WalletCard| {
        let _: ScopeParent<'_> = card.into();
    };
    let _ = async |bounds: &Bounds, lifespan: Option<&Lifespan>| {
        let _: Result<PersistentCard, PermissionError> =
            permissions::derive_from_wallet(bounds, lifespan).await;
    };
    let _ = async |card: &PersistentCard| {
        let _: CardId = card.id().await;
        let _: Vec<CardId> = card.parents().await;
        let _: Option<Timestamp> = card.expires_at().await;
        let _: Result<CardView, PermissionError> = card.inspect().await;
    };
    let _ = async |card: &PersistentCard, bounds: &Bounds, lifespan: Option<&Lifespan>| {
        let _: Result<PersistentCard, PermissionError> = card.derive(bounds, lifespan).await;
    };
    let _ = async |card: PersistentCard| {
        let _: Result<u32, PermissionError> = card.revoke().await;
    };
    let _ = async |card: PersistentCard, target: &Holder| {
        let _: Result<(), PermissionError> = card.install(target).await;
    };
    let _ = |card: &PersistentCard| {
        let _: ScopeParent<'_> = card.into();
        match card {
            PersistentCard::Concrete(card) => {
                let _: &PermissionCard = card;
            }
            PersistentCard::Template(card) => {
                let _: &PolymorphicPermissionCard = card;
            }
        }
    };
    let _ = async |parents: &[ScopeParent<'_>], bounds: &Bounds| {
        let _: Result<ScopeCard, PermissionError> =
            permissions::derive_scope(parents, bounds).await;
    };
    let _ = async |card: &ScopeCard| {
        let _: CardId = card.id().await;
        let _: Vec<CardId> = card.parents().await;
        let _: Option<Timestamp> = card.expires_at().await;
        let _: Result<CardView, PermissionError> = card.inspect().await;
    };
    let _: fn() -> Vec<KernelModule> = permissions::list_modules;
    let _: fn(&PatternGrant) -> Result<(), PermissionError> = permissions::validate_grant;
}

#[derive(Clone, Debug, PartialEq, IntoSchema, FromSchema)]
struct ReexportedSchemaType {
    name: String,
    count: u32,
}

#[derive(Clone, Debug, PartialEq, Schema)]
struct ConvenienceSchemaType {
    name: String,
    count: u32,
    choice: ConvenienceChoice<String>,
}

#[derive(Clone, Debug, PartialEq, Schema)]
#[schema(named = "test.ConvenienceChoice")]
enum ConvenienceChoice<T> {
    Empty,
    Value(T),
    Retry { delay: u32, reason: Option<T> },
}

#[test]
fn derive_schema_through_golem_rust_reexports() {
    let graph = try_into_schema_graph::<ReexportedSchemaType>().expect("schema graph is valid");
    assert_eq!(graph.defs.len(), 1);

    let value = ReexportedSchemaType {
        name: "test".to_string(),
        count: 42,
    };
    let encoded = value.to_value();
    assert!(matches!(encoded, SchemaValue::Record { .. }));

    let decoded = ReexportedSchemaType::from_value(&encoded).expect("value decodes");
    assert_eq!(decoded, value);

    let typed = value
        .into_typed_schema_value()
        .expect("typed schema value is valid");
    let wire = encode_typed_schema_value(&typed).expect("typed value encodes to WIT");
    let decoded_wire = decode_typed_schema_value(&wire).expect("typed value decodes from WIT");
    assert_eq!(decoded_wire, typed);
}

#[test]
fn derive_schema_convenience_through_golem_rust_reexport() {
    let graph = try_into_schema_graph::<ConvenienceSchemaType>().expect("schema graph is valid");
    let mut wire_graph =
        golem_rust::decode_schema_graph(&golem_rust::schema::wit::direct::schema::<
            ConvenienceSchemaType,
        >())
        .unwrap();
    let mut graph = graph;
    graph.defs.sort_by(|a, b| a.id.cmp(&b.id));
    wire_graph.defs.sort_by(|a, b| a.id.cmp(&b.id));
    assert_eq!(wire_graph, graph);

    for choice in [
        ConvenienceChoice::Empty,
        ConvenienceChoice::Value("selected".into()),
        ConvenienceChoice::Retry {
            delay: 19,
            reason: None,
        },
        ConvenienceChoice::Retry {
            delay: 7,
            reason: Some("busy".into()),
        },
    ] {
        let value = ConvenienceSchemaType {
            name: "test".to_string(),
            count: 42,
            choice,
        };
        let encoded = value.to_value();
        let decoded = ConvenienceSchemaType::from_value(&encoded).expect("value decodes");
        assert_eq!(decoded, value);
        let wire = golem_rust::schema::wit::direct::encode(&value).unwrap();
        assert_eq!(golem_rust::decode_schema_value(wire).unwrap(), encoded);
        let wire = golem_rust::schema::wit::direct::encode(&value).unwrap();
        assert_eq!(
            golem_rust::schema::wit::direct::decode::<ConvenienceSchemaType>(wire).unwrap(),
            value
        );
    }
}

#[test]
fn schema_fingerprint_golden_vectors_through_golem_rust_reexport() {
    let graph = golem_rust::SchemaGraph::empty();
    assert_eq!(
        schema_fingerprint_v1(&graph, None).unwrap().to_hex(),
        "b50494cf0f33961c703d5f6e6af3d3159e528c4d09c1d801172cdf8f022dcafa"
    );
    assert_eq!(
        schema_fingerprint_v1(&graph, Some(&golem_rust::SchemaType::string()))
            .unwrap()
            .to_hex(),
        "61c50c0a3c6ffd63529621ada78afc0d4d8e5fe691f8b0993035f847c660a307"
    );
    assert_eq!(
        schema_fingerprint_v1(
            &graph,
            Some(&golem_rust::SchemaType::list(
                golem_rust::SchemaType::string()
            ))
        )
        .unwrap()
        .to_hex(),
        "4939707f8ef97e9d4b31b568332eaf5a3011f2be7c358f7546966fadfb9416d4"
    );
}

#[cfg(feature = "bytes")]
#[test]
fn bytes_schema_round_trip() {
    let value = bytes::Bytes::from(vec![1, 2, 3]);
    assert_eq!(bytes::Bytes::from_value(&value.to_value()).unwrap(), value);
}

#[cfg(feature = "bit_vec")]
#[test]
fn bit_vec_schema_round_trip() {
    use golem_rust::schema::wit::direct::{decode, encode};

    for value in [
        bit_vec::BitVec::new(),
        bit_vec::BitVec::from_iter([true, false, true, true, false, false, true, false, true]),
    ] {
        let encoded = value.to_value();
        assert_eq!(bit_vec::BitVec::from_value(&encoded).unwrap(), value);
        assert_eq!(
            decode::<bit_vec::BitVec>(encode(&value).unwrap()).unwrap(),
            value
        );
    }
}

#[cfg(feature = "mac_address")]
#[test]
fn mac_address_schema_round_trip() {
    let value = mac_address::MacAddress::new([1, 2, 3, 4, 5, 6]);
    assert_eq!(
        mac_address::MacAddress::from_value(&value.to_value()).unwrap(),
        value
    );
}

#[cfg(feature = "num_bigint")]
#[test]
fn bigint_schema_round_trip() {
    let value = num_bigint::BigInt::from(-1234567890i64);
    assert_eq!(
        num_bigint::BigInt::from_value(&value.to_value()).unwrap(),
        value
    );
}

#[cfg(feature = "rust_decimal")]
#[test]
fn decimal_schema_round_trip() {
    let value = rust_decimal::Decimal::new(-12345, 2);
    assert_eq!(
        rust_decimal::Decimal::from_value(&value.to_value()).unwrap(),
        value
    );
}

#[cfg(feature = "nonempty_collections")]
#[test]
fn nonempty_vec_schema_round_trip() {
    let value = nonempty_collections::NEVec::try_from_vec(vec![1u32, 2, 3]).unwrap();
    assert_eq!(
        nonempty_collections::NEVec::<u32>::from_value(&value.to_value()).unwrap(),
        value
    );
}

#[cfg(feature = "url")]
#[test]
fn url_schema_round_trip() {
    let value = url::Url::parse("https://example.com/path").unwrap();
    let encoded = value.to_value();
    assert!(
        matches!(encoded, SchemaValue::Url { .. }),
        "url::Url must encode to the rich Url schema value, got {encoded:?}"
    );
    assert_eq!(url::Url::from_value(&encoded).unwrap(), value);
}

#[test]
fn path_schema_round_trip() {
    let value = std::path::PathBuf::from("/tmp/golem/α.txt");
    let encoded = value.to_value();
    assert!(
        matches!(encoded, SchemaValue::Path { .. }),
        "PathBuf must encode to the rich Path schema value, got {encoded:?}"
    );
    assert_eq!(std::path::PathBuf::from_value(&encoded).unwrap(), value);
}

struct TestBytes;

impl QuantityUnit for TestBytes {
    fn type_id() -> golem_rust::schema::TypeId {
        golem_rust::schema::TypeId::new("golem.it.test.TestBytes")
    }
    fn base_unit() -> &'static str {
        "B"
    }
}

#[test]
fn quantity_schema_round_trip() {
    let value = Quantity::<TestBytes>::new(123, 1, "B").unwrap();
    let encoded = value.to_value();
    assert!(
        matches!(encoded, SchemaValue::Quantity(_)),
        "Quantity must encode to the rich Quantity schema value, got {encoded:?}"
    );
    assert_eq!(Quantity::<TestBytes>::from_value(&encoded).unwrap(), value);
}

#[test]
fn quantity_rejects_disallowed_unit() {
    assert!(Quantity::<TestBytes>::new(1, 0, "kg").is_err());
}

mod schema_type_conformance {
    use super::{
        FromSchema, IntoSchema, Schema, decode_typed_schema_value, encode_typed_schema_value,
        try_into_schema_graph,
    };
    use golem_rust::schema::render::{from_untrusted_json_value, to_json_value};
    use golem_rust::schema::validation::{is_equivalent_cross_graph, validate_value};
    use golem_rust::schema::wit::direct::{self, FromWire, IntoWire, WireSchema};
    use golem_rust::{SchemaGraph, SchemaType, SchemaValue};
    use serde::Deserialize;
    use serde_json::Value;
    use std::collections::{BTreeMap, BTreeSet};
    use test_r::test;

    #[derive(Debug, PartialEq, Schema)]
    #[schema(rename_all = "camelCase")]
    enum Delivery {
        Disabled,
        Mail { address: String },
        Retry(u32),
    }

    #[derive(Debug, PartialEq, Schema)]
    struct Mail {
        kind: String,
        address: String,
    }

    #[derive(Debug, PartialEq, Schema)]
    #[schema(rename_all = "camelCase")]
    struct Queue {
        kind: String,
        queue_name: String,
    }

    #[derive(Debug, PartialEq, Schema)]
    #[schema(union, rename_all = "camelCase")]
    enum DeliveryUnion {
        #[schema(field_equals(field = "kind", literal = "mail"))]
        Mail(Mail),
        #[schema(field_equals(field = "kind", literal = "queue"))]
        Queue(Queue),
    }

    #[derive(Debug, PartialEq, Schema)]
    #[schema(rename_all = "camelCase")]
    enum Enabled {
        Disabled,
        Enabled,
    }

    #[derive(Debug, PartialEq, Schema)]
    #[schema(kind = "variant", rename_all = "camelCase")]
    enum UnitVariant {
        Disabled,
        Enabled,
    }

    #[derive(Debug, PartialEq, Schema)]
    #[schema(rename_all = "camelCase")]
    enum PayloadVariant {
        None,
        Scalar(i32),
        Record { value: i32 },
        EmptyRecord {},
        EmptyTuple(()),
        Tuple((i32,)),
        Pair(i32, String),
        Other(i32),
    }

    #[derive(Debug, PartialEq, Schema)]
    struct NestedMail {
        kind: String,
        delivery: Delivery,
    }

    #[derive(Debug, PartialEq, Schema)]
    #[schema(union, rename_all = "camelCase")]
    enum NestedUnion {
        #[schema(field_equals(field = "kind", literal = "mail"))]
        Mail(NestedMail),
    }

    #[derive(Debug, PartialEq, Schema)]
    #[schema(rename_all = "camelCase")]
    struct Node {
        display_name: String,
        next: Option<Box<Node>>,
    }

    #[derive(Debug, PartialEq, Schema)]
    #[schema(rename_all = "camelCase")]
    struct Settings {
        display_name: String,
        delivery: Delivery,
        fallback: Option<DeliveryUnion>,
    }

    #[derive(Debug, PartialEq, Schema)]
    #[schema(union, rename_all = "camelCase")]
    enum Prefix {
        #[schema(prefix = "mail:")]
        Mail(String),
        #[schema(prefix = "queue:")]
        Queue(String),
    }

    #[derive(Debug, PartialEq, Schema)]
    #[schema(union, rename_all = "camelCase")]
    enum Suffix {
        #[schema(suffix = ".queue")]
        Queue(String),
    }

    #[derive(Debug, PartialEq, Schema)]
    #[schema(union, rename_all = "camelCase")]
    enum Contains {
        #[schema(contains = ":cache:")]
        Cache(String),
    }

    #[derive(Debug, PartialEq, Schema)]
    #[schema(union, rename_all = "camelCase")]
    enum Regex {
        #[schema(regex = "^job-[0-9]+$")]
        Job(String),
    }

    #[derive(Debug, PartialEq, Schema)]
    #[schema(union, rename_all = "camelCase")]
    enum Overlap {
        #[schema(regex = "^mail:.*$")]
        Mail(String),
        #[schema(suffix = ".queue")]
        Queue(String),
    }

    #[derive(Debug, PartialEq, Schema)]
    struct Configured {
        timeout: Option<u32>,
    }

    #[derive(Debug, PartialEq, Schema)]
    struct Inherited {}

    #[derive(Debug, PartialEq, Schema)]
    #[schema(union, rename_all = "camelCase")]
    enum Presence {
        #[schema(field_equals(field = "timeout"))]
        Configured(Configured),
        #[schema(field_absent = "timeout")]
        Inherited(Inherited),
    }

    #[derive(Deserialize)]
    struct Corpus {
        version: u32,
        defs: Vec<golem_rust::schema::SchemaTypeDef>,
        types: BTreeMap<String, SchemaType>,
        values: Vec<Case>,
        errors: Vec<ErrorCase>,
    }

    #[derive(Deserialize)]
    struct Case {
        id: String,
        #[serde(rename = "type")]
        type_name: String,
        json: Value,
        wire: Value,
    }

    #[derive(Deserialize)]
    struct ErrorCase {
        id: String,
        #[serde(rename = "type")]
        type_name: String,
        json: Value,
    }

    fn structural_value(mut wire: Value) -> SchemaValue {
        // REST quotes wide integers; SchemaValue's internal serde form uses numbers.
        fn restore_integers(value: &mut Value) {
            match value {
                Value::Object(fields) => {
                    if matches!(
                        fields.get("kind").and_then(Value::as_str),
                        Some("s64" | "u64")
                    ) {
                        fields.insert(
                            "value".into(),
                            serde_json::from_str(fields["value"].as_str().unwrap()).unwrap(),
                        );
                    }
                    fields.values_mut().for_each(restore_integers);
                }
                Value::Array(values) => values.iter_mut().for_each(restore_integers),
                _ => {}
            }
        }
        restore_integers(&mut wire);
        serde_json::from_value(wire).unwrap()
    }

    fn check<
        T: IntoSchema + FromSchema + WireSchema + IntoWire + FromWire + std::fmt::Debug + PartialEq,
    >(
        corpus: &Corpus,
        id: &str,
        native: T,
        checked: &mut BTreeSet<String>,
    ) {
        assert!(checked.insert(id.into()), "duplicate native case {id}");
        let case = corpus.values.iter().find(|case| case.id == id).unwrap();
        let expected_graph = SchemaGraph {
            defs: corpus.defs.clone(),
            root: corpus.types[&case.type_name].clone(),
        };
        let graph = try_into_schema_graph::<T>().unwrap();
        assert!(
            is_equivalent_cross_graph(&graph, &graph.root, &expected_graph, &expected_graph.root),
            "{id}: native schema differs from the common contract"
        );
        let direct_graph = golem_rust::decode_schema_graph(&direct::schema::<T>()).unwrap();
        assert!(
            is_equivalent_cross_graph(
                &direct_graph,
                &direct_graph.root,
                &expected_graph,
                &expected_graph.root
            ),
            "{id}: direct WIT schema differs from the common contract"
        );
        let expected_value = structural_value(case.wire.clone());
        let encoded = native.to_value();
        assert_eq!(
            encoded, expected_value,
            "{id}: independently specified value"
        );
        assert_eq!(
            golem_rust::decode_schema_value(direct::encode(&native).unwrap()).unwrap(),
            expected_value,
            "{id}: direct WIT encoding"
        );
        assert_eq!(
            direct::decode::<T>(golem_rust::encode_schema_value(&expected_value).unwrap()).unwrap(),
            native,
            "{id}: direct WIT decoding"
        );
        validate_value(&graph, &graph.root, &encoded).unwrap();
        assert_eq!(
            to_json_value(&graph, &graph.root, &encoded).unwrap(),
            case.json,
            "{id}"
        );
        let decoded = from_untrusted_json_value(&graph, &graph.root, &case.json).unwrap();
        assert_eq!(decoded, encoded, "{id}: structural value");
        assert_eq!(
            T::from_value(&decoded).unwrap(),
            native,
            "{id}: native value"
        );
        for error in corpus
            .errors
            .iter()
            .filter(|error| error.type_name == case.type_name)
        {
            assert!(
                from_untrusted_json_value(&graph, &graph.root, &error.json).is_err(),
                "{}: accepted invalid corpus value",
                error.id
            );
        }

        let typed = golem_rust::TypedSchemaValue::new(graph, encoded);
        let wire = encode_typed_schema_value(&typed).unwrap();
        let received = decode_typed_schema_value(&wire).unwrap();
        assert_eq!(
            T::from_value(received.value()).unwrap(),
            native,
            "{id}: WIT value"
        );
        assert!(
            is_equivalent_cross_graph(
                received.graph(),
                received.root_type(),
                &expected_graph,
                &expected_graph.root
            ),
            "{id}: WIT schema"
        );
    }

    #[test]
    fn schema_type_corpus_matches_native_rust_values() {
        let corpus: Corpus = serde_json::from_str(include_str!(
            "../../../../test-data/schema-conformance/types-v1.json"
        ))
        .unwrap();
        assert_eq!(corpus.version, 1);
        let mut checked = BTreeSet::new();
        macro_rules! case {
            ($id:literal, $native:expr) => {
                check(&corpus, $id, $native, &mut checked)
            };
        }
        case!("bool/false", false);
        case!("s8/min", -128_i8);
        case!("s16/max", 32767_i16);
        case!("s32/min", -2147483648_i32);
        case!("s64/beyond-js-integer", -9007199254740993_i64);
        case!("u8/max", 255_u8);
        case!("u16/max", 65535_u16);
        case!("u32/max", 4294967295_u32);
        case!("u64/max", 18446744073709551615_u64);
        case!("f32/fraction", 1.25_f32);
        case!("f64/fraction", -19.625_f64);
        case!("char/unicode", '中');
        case!("string/yaml-boolean-looking", String::from("true"));
        case!("string/empty", String::new());
        case!("variant/unit", Delivery::Disabled);
        case!(
            "variant/record",
            Delivery::Mail {
                address: "ops@example.test".into()
            }
        );
        case!("variant/zero", Delivery::Retry(0));
        case!(
            "union/mail",
            DeliveryUnion::Mail(Mail {
                kind: "mail".into(),
                address: "ops@example.test".into()
            })
        );
        case!(
            "union/queue",
            DeliveryUnion::Queue(Queue {
                kind: "queue".into(),
                queue_name: "jobs".into()
            })
        );
        case!("enum/second", Enabled::Enabled);
        case!("unit-variant/second", UnitVariant::Enabled);
        case!("payload-variant/none", PayloadVariant::None);
        case!("payload-variant/scalar", PayloadVariant::Scalar(3));
        case!(
            "payload-variant/record",
            PayloadVariant::Record { value: 5 }
        );
        case!(
            "payload-variant/empty-record",
            PayloadVariant::EmptyRecord {}
        );
        case!(
            "payload-variant/empty-tuple",
            PayloadVariant::EmptyTuple(())
        );
        case!("payload-variant/tuple", PayloadVariant::Tuple((7,)));
        case!(
            "payload-variant/pair",
            PayloadVariant::Pair(-2, "retained".into())
        );
        case!("payload-variant/other", PayloadVariant::Other(3));
        case!(
            "nested-union/variant",
            NestedUnion::Mail(NestedMail {
                kind: "mail".into(),
                delivery: Delivery::Retry(13),
            })
        );
        case!(
            "tuple/absent-first-slot",
            (None::<u32>, String::from("retained"))
        );
        case!(
            "list/optional-slots",
            vec![Some(Delivery::Disabled), None, Some(Delivery::Retry(7))]
        );
        case!("list/empty", Vec::<Option<Delivery>>::new());
        case!("optional-list/absent", None::<Vec<String>>);
        case!("optional-list/present-empty", Some(Vec::<String>::new()));
        case!("map/entry", BTreeMap::from([(String::from("jobs"), 7_u32)]));
        case!("result/ok", Ok::<String, u32>("ready".into()));
        case!("result/err", Err::<String, u32>(7));
        case!(
            "recursive/finite",
            Node {
                display_name: "outer".into(),
                next: Some(Box::new(Node {
                    display_name: "inner".into(),
                    next: None
                }))
            }
        );
        case!("union/prefix-mail", Prefix::Mail("mail:ops".into()));
        case!("union/prefix-queue", Prefix::Queue("queue:jobs".into()));
        case!("union/suffix", Suffix::Queue("jobs.queue".into()));
        case!(
            "union/contains",
            Contains::Cache("app:cache:primary".into())
        );
        case!("union/regex", Regex::Job("job-17".into()));
        case!("union/overlap-mail-only", Overlap::Mail("mail:ops".into()));
        case!(
            "union/overlap-queue-only",
            Overlap::Queue("jobs.queue".into())
        );
        case!(
            "union/presence-null",
            Presence::Configured(Configured { timeout: None })
        );
        case!(
            "union/presence-zero",
            Presence::Configured(Configured { timeout: Some(0) })
        );
        case!("union/field-absent", Presence::Inherited(Inherited {}));
        case!(
            "record/nested-sums",
            Settings {
                display_name: "nested".into(),
                delivery: Delivery::Retry(9),
                fallback: Some(DeliveryUnion::Queue(Queue {
                    kind: "queue".into(),
                    queue_name: "backup".into()
                }))
            }
        );

        // No native flags or fixed-list conversion is provided by the current Rust SDK.
        // Their host vectors remain in the corpus; this is not full SDK qualification.
        let host_only = BTreeSet::from(["flags/asymmetric", "fixed-list/positions"]);
        let expected = corpus
            .values
            .iter()
            .filter(|case| !host_only.contains(case.id.as_str()))
            .map(|case| case.id.clone())
            .collect::<BTreeSet<_>>();
        assert_eq!(checked, expected, "a native corpus case is missing");
    }
}

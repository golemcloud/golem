test_r::enable!();

use golem_schema::schema::wit::direct::{
    self, WireError, WireSchema as _, decode, decode_result_payload, encode, encode_async, schema,
};
use golem_schema::schema::wit::{
    GuestPermissionCardHandle, GuestQuotaTokenHandle, GuestSecretHandle, wire,
};
use golem_schema_derive::{FromWire, IntoWire, WireSchema};
use std::collections::{HashMap, HashSet};
use std::ops::Bound;
use test_r::test;

fn assert_direct_parity<T>(value: T)
where
    T: golem_schema::schema::IntoSchema
        + golem_schema::schema::FromSchema
        + direct::IntoWire
        + direct::FromWire
        + direct::WireSchema
        + PartialEq
        + std::fmt::Debug,
{
    let mut actual = golem_schema::schema::wit::decode_graph(&schema::<T>()).unwrap();
    let mut expected = golem_schema::schema::try_into_schema_graph::<T>().unwrap();
    actual.defs.sort_by(|a, b| a.id.cmp(&b.id));
    expected.defs.sort_by(|a, b| a.id.cmp(&b.id));
    assert_eq!(actual, expected);
    let mut arena = direct::WireSchemaBuilder::default();
    let (unrelated, _) = arena.reserve("unrelated-test-type".into(), None);
    let unrelated_body = arena.push(wire::SchemaTypeBody::U8Type(None));
    arena.commit(unrelated, unrelated_body);
    let root = T::append_schema(&mut arena);
    let mut projected = golem_schema::schema::wit::decode_graph(&arena.project(root)).unwrap();
    projected.defs.sort_by(|a, b| a.id.cmp(&b.id));
    assert_eq!(projected, expected);
    assert_eq!(T::wire_type_id(), T::type_id().0);
    let tree = encode(&value).unwrap();
    assert_eq!(
        golem_schema::schema::wit::decode_value(tree).unwrap(),
        value.to_value()
    );
    assert_eq!(
        decode::<T>(encode(&value).unwrap()).unwrap(),
        T::from_value(&value.to_value()).unwrap()
    );
}

#[test]
fn aggregate_schema_preserves_rich_path_and_quantity_fields() {
    enum Local {
        Some,
        None,
    }
    use Local::{None, Some};
    let _ = (Some, None);
    #[derive(Debug, PartialEq, golem_schema_derive::Schema)]
    struct Input {
        #[schema(path(
            direction = "input",
            kind = "file",
            allowed_mime_types("text/plain"),
            allowed_extensions("txt", "log")
        ))]
        file: String,
        #[schema(path(direction = "output", kind = "directory"))]
        directory: String,
        #[schema(path(direction = "in-out", kind = "any"))]
        workspace: String,
        #[schema(quantity(
            base_unit = "m",
            allowed_suffixes("cm", "km"),
            min = "-12.5",
            max = "42m"
        ))]
        length: golem_schema::schema::QuantityValue,
        #[schema(quantity(base_unit = "s"))]
        duration: golem_schema::schema::QuantityValue,
    }
    assert_direct_parity(Input {
        file: "/input/file.txt".into(),
        directory: "/output".into(),
        workspace: "/workspace".into(),
        length: golem_schema::schema::QuantityValue {
            mantissa: 25,
            scale: 1,
            unit: "m".into(),
        },
        duration: golem_schema::schema::QuantityValue {
            mantissa: 7,
            scale: 0,
            unit: "s".into(),
        },
    });
}

#[test]
fn shared_pointers_forward_schema_values_and_unit_result_payloads() {
    use std::{rc::Rc, sync::Arc};
    assert_direct_parity(Rc::new(vec![Some(13i32), None, Some(-7)]));
    assert_direct_parity(Arc::new("shared".to_string()));
    assert_direct_parity(Ok::<Rc<()>, Arc<()>>(Rc::new(())));
    assert_direct_parity(Err::<Rc<()>, Arc<()>>(Arc::new(())));
    assert!(Rc::<golem_schema::schema::SchemaValueStream>::contains_stream(&mut HashSet::new()));
    assert!(Arc::<golem_schema::schema::SchemaValueStream>::contains_stream(&mut HashSet::new()));
    assert_eq!(encode(&&19u32).unwrap().root, 0);

    let secret = Rc::new(GuestSecretHandle::new(unsafe {
        wire::Secret::from_handle(81)
    }));
    assert!(matches!(
        encode(&(secret.clone(), secret.clone())),
        Err(WireError::AliasedResource("secret"))
    ));
    assert_eq!(secret.take().unwrap().take_handle(), 81);
}

#[test]
fn schema_fingerprints_roundtrip_and_reject_incorrect_lengths() {
    use golem_schema::schema::SchemaFingerprintV1;
    assert_direct_parity(SchemaFingerprintV1(std::array::from_fn(|index| {
        (index * 7) as u8
    })));
    for length in [0, 31, 33] {
        assert!(decode::<SchemaFingerprintV1>(encode(&vec![0u8; length]).unwrap()).is_err());
    }
}

#[cfg(feature = "bigdecimal")]
#[test]
fn bigdecimals_use_the_normal_string_representation() {
    assert_direct_parity(
        "-12345678901234567890.00450"
            .parse::<bigdecimal::BigDecimal>()
            .unwrap(),
    );
    assert!(decode::<bigdecimal::BigDecimal>(encode("bad decimal").unwrap()).is_err());
}

#[cfg(feature = "rust_decimal")]
#[test]
fn decimals_use_the_normal_string_representation() {
    assert_direct_parity(rust_decimal::Decimal::new(-12345, 4));
    assert!(decode::<rust_decimal::Decimal>(encode("bad decimal").unwrap()).is_err());
}

#[cfg(feature = "num_bigint")]
#[test]
fn bigints_use_the_normal_string_representation() {
    assert_direct_parity(
        "-123456789012345678901234567890"
            .parse::<num_bigint::BigInt>()
            .unwrap(),
    );
    assert!(decode::<num_bigint::BigInt>(encode("1.2").unwrap()).is_err());
}

#[cfg(feature = "serde_json_types")]
#[test]
fn json_values_use_the_json_node() {
    use golem_schema::schema::{FromSchema, IntoSchema, SchemaType, SchemaValue};
    let graph = golem_schema::schema::wit::decode_graph(&schema::<serde_json::Value>()).unwrap();
    assert_eq!(graph.root, SchemaType::json());
    for value in [
        serde_json::json!({"values": [1, false, null], "text": "é"}),
        serde_json::json!([1, {"x": false}]),
        serde_json::Value::Null,
        serde_json::json!("text"),
        serde_json::json!(3.5),
        serde_json::json!(false),
    ] {
        assert_direct_parity(value.clone());
        assert_eq!(value.to_value(), SchemaValue::Json(value.to_string()));
        assert!(serde_json::Value::from_value(&SchemaValue::String(value.to_string())).is_err());
    }
    let malformed = golem_schema::schema::wit::wire::SchemaValueTree {
        value_nodes: vec![wire::SchemaValueNode::JsonValue("{".into())],
        root: 0,
    };
    assert!(decode::<serde_json::Value>(malformed).is_err());
    assert!(decode::<serde_json::Value>(encode("{").unwrap()).is_err());
    for depth in [127, 128, 200] {
        let mut value = serde_json::Value::Null;
        for _ in 0..depth {
            value = serde_json::Value::Array(vec![value]);
        }
        let raw = wire::SchemaValueTree {
            value_nodes: vec![wire::SchemaValueNode::JsonValue(value.to_string())],
            root: 0,
        };
        if depth <= 127 {
            assert_eq!(
                decode::<serde_json::Value>(encode(&value).unwrap()).unwrap(),
                value
            );
            assert_eq!(decode::<serde_json::Value>(raw).unwrap(), value);
        } else {
            assert!(
                encode(&value)
                    .unwrap_err()
                    .to_string()
                    .contains("maximum depth of 127")
            );
            assert!(
                decode::<serde_json::Value>(raw)
                    .unwrap_err()
                    .to_string()
                    .contains("maximum depth of 127")
            );
        }
    }
}

#[cfg(feature = "jiff")]
#[test]
fn jiff_types_preserve_signed_duration_and_naive_formats() {
    use golem_schema::schema::{IntoSchema, SchemaValue};

    assert_direct_parity(jiff::SignedDuration::from_nanos(-12345678901));
    let date = jiff::civil::Date::new(2024, 2, 29).unwrap();
    let time = jiff::civil::Time::new(23, 17, 9, 123456789).unwrap();
    assert_eq!(date.to_value(), SchemaValue::String("2024-02-29".into()));
    assert_eq!(
        time.to_value(),
        SchemaValue::String("23:17:09.123456789".into())
    );
    assert_eq!(
        jiff::civil::Time::new(0, 0, 0, 0).unwrap().to_value(),
        SchemaValue::String("00:00:00.000000000".into())
    );
    assert_direct_parity(date);
    assert_direct_parity(time);
    assert_direct_parity(date.to_datetime(time));
    assert!(decode::<jiff::civil::Date>(encode("2024-02-30").unwrap()).is_err());
    assert!(decode::<jiff::civil::Time>(encode("25:00:00").unwrap()).is_err());
    assert!(decode::<jiff::civil::DateTime>(encode("not a date").unwrap()).is_err());
}

#[cfg(feature = "jiff")]
#[test]
fn jiff_civil_parsing_requires_complete_unambiguous_shapes() {
    use golem_schema::schema::{FromSchema, SchemaValue};
    use jiff::civil::{Date, DateTime, Time};

    fn reject<T: FromSchema + direct::FromWire>(inputs: &[&str]) {
        for input in inputs {
            assert!(
                T::from_value(&SchemaValue::String((*input).into())).is_err(),
                "FromSchema accepted {input}"
            );
            assert!(
                decode::<T>(encode(*input).unwrap()).is_err(),
                "FromWire accepted {input}"
            );
        }
    }
    reject::<Date>(&[
        "2024-02-29T12:34:56",
        "2024-02-29T12:34:56+05:00",
        "2024-02-29[UTC]",
        "20240229",
        "2024-02-30",
        "",
        "é",
    ]);
    reject::<DateTime>(&[
        "2024-02-29",
        "2024-02-29T12:34",
        "2024-02-29T12:34:56+05:00",
        "2024-02-29T12:34:56Z",
        "2024-02-29T12:34:56[UTC]",
        "2016-12-31T23:59:60.123456789",
        "2024-02-29T12:34:56.1234567890",
    ]);
    reject::<Time>(&[
        "2024-02-29T12:34:56",
        "12:34:56+05:00",
        "12:34:56Z",
        "12:34:56[UTC]",
        "12:34",
        "123456",
        "23:59:60",
        "23:59:60.123456789",
        "12:34:56.",
        "12:34:56.1234567890",
        "25:00:00",
        "",
        "é",
    ]);
    for date in [Date::MIN, Date::MAX, Date::new(0, 1, 1).unwrap()] {
        assert_direct_parity(date);
        for time in [Time::MIN, Time::MAX] {
            assert_direct_parity(date.to_datetime(time));
        }
    }
    for (input, expected) in [
        ("12:34:56", Time::new(12, 34, 56, 0).unwrap()),
        ("12:34:56.1", Time::new(12, 34, 56, 100_000_000).unwrap()),
        (
            "12:34:56.123456789",
            Time::new(12, 34, 56, 123_456_789).unwrap(),
        ),
    ] {
        assert_eq!(
            Time::from_value(&SchemaValue::String(input.into())).unwrap(),
            expected
        );
        assert_eq!(decode::<Time>(encode(input).unwrap()).unwrap(), expected);
        let datetime = format!("2024-02-29T{input}");
        let expected = Date::new(2024, 2, 29).unwrap().to_datetime(expected);
        assert_eq!(
            DateTime::from_value(&SchemaValue::String(datetime.clone())).unwrap(),
            expected
        );
        assert_eq!(
            decode::<DateTime>(encode(&datetime).unwrap()).unwrap(),
            expected
        );
    }
}

#[cfg(feature = "bit_vec")]
#[test]
fn bit_vectors_use_boolean_lists() {
    assert_direct_parity(bit_vec::BitVec::from_iter([
        true, false, false, true, false,
    ]));
    assert_direct_parity(bit_vec::BitVec::new());
    assert!(decode::<bit_vec::BitVec>(encode(&vec![1u8]).unwrap()).is_err());
}

#[cfg(feature = "mac_address")]
#[test]
fn mac_addresses_keep_the_named_fixed_list_record() {
    assert_direct_parity(mac_address::MacAddress::new([0, 17, 129, 240, 255, 7]));
    for length in [5, 7] {
        assert!(
            decode::<mac_address::MacAddress>(wire::SchemaValueTree {
                root: 2,
                value_nodes: vec![
                    wire::SchemaValueNode::U8Value(0),
                    wire::SchemaValueNode::ListValue(vec![0; length]),
                    wire::SchemaValueNode::RecordValue(vec![1])
                ],
            })
            .is_err()
        );
    }
}

#[cfg(feature = "nonempty_collections")]
#[test]
fn nonempty_vectors_keep_the_named_record_and_reject_empty_items() {
    assert_direct_parity(nonempty_collections::NEVec::try_from_vec(vec![-7i32, 19]).unwrap());
    assert_direct_parity(
        nonempty_collections::NEVec::try_from_vec(vec![std::rc::Rc::new(13i32)]).unwrap(),
    );
    assert_direct_parity(
        nonempty_collections::NEVec::try_from_vec(vec![HashMap::from([
            ("lower".to_string(), Bound::Included(-7i32)),
            ("upper".to_string(), Bound::Excluded(19i32)),
        ])])
        .unwrap(),
    );
    assert!(nonempty_collections::NEVec::<
        golem_schema::schema::SchemaValueStream,
    >::contains_stream(&mut HashSet::new()));
    assert!(
        decode::<nonempty_collections::NEVec<i32>>(wire::SchemaValueTree {
            root: 1,
            value_nodes: vec![
                wire::SchemaValueNode::ListValue(vec![]),
                wire::SchemaValueNode::RecordValue(vec![0])
            ],
        })
        .is_err()
    );
}

#[test]
fn hash_sets_use_lists_on_both_schema_paths() {
    use golem_schema::schema::{FromSchema, IntoSchema, SchemaValue, try_into_schema_graph};

    assert_eq!(
        golem_schema::schema::wit::decode_graph(&schema::<HashSet<String>>()).unwrap(),
        try_into_schema_graph::<HashSet<String>>().unwrap()
    );
    for value in [
        HashSet::new(),
        HashSet::from(["alpha".into(), "beta".into()]),
    ] {
        let value: HashSet<String> = value;
        assert_eq!(HashSet::from_value(&value.to_value()).unwrap(), value);
        assert_eq!(
            decode::<HashSet<String>>(encode(&value).unwrap()).unwrap(),
            value
        );
    }
    let duplicates = vec![3i32, -7, 3];
    let expected = HashSet::from([3i32, -7]);
    assert_eq!(
        HashSet::from_value(&duplicates.to_value()).unwrap(),
        expected
    );
    assert_eq!(
        decode::<HashSet<i32>>(encode(&duplicates).unwrap()).unwrap(),
        expected
    );
    assert!(HashSet::<i32>::from_value(&SchemaValue::Bool(true)).is_err());
    assert!(decode::<HashSet<i32>>(encode(&true).unwrap()).is_err());
    assert!(
        HashSet::<golem_schema::schema::SchemaValueStream>::contains_stream(&mut HashSet::new())
    );
}

#[test]
fn snapshot_readers_are_independent_without_clone_or_model_traits() {
    use golem_schema::schema::wit::direct::{FromWire, WireSnapshot};
    let value = Request {
        id: 83,
        values: vec![
            None,
            Some(Err(Fault::Rejected {
                code: 7,
                reason: "denied".into(),
            })),
        ],
    };
    let tree = encode(&value).unwrap();
    let snapshot = std::rc::Rc::new(WireSnapshot::new(tree.value_nodes));
    for _ in 0..2 {
        let mut reader = snapshot.reader();
        assert_eq!(Request::read_wire(&mut reader, tree.root).unwrap(), value);
        reader.finish().unwrap();
    }
    let snapshot = std::rc::Rc::new(WireSnapshot::new(vec![
        wire::SchemaValueNode::U32Value(9),
        wire::SchemaValueNode::TupleValue(vec![0, 0]),
    ]));
    for _ in 0..2 {
        assert!(matches!(
            <(u32, u32)>::read_wire(&mut snapshot.reader(), 1),
            Err(WireError::AliasedNode(0))
        ));
        assert!(matches!(
            u32::read_wire(&mut snapshot.reader(), -1),
            Err(WireError::OutOfBounds(-1))
        ));
    }
}

#[test]
fn shared_readers_keep_resource_reachability_and_discard_checks() {
    use golem_schema::schema::wit::direct::{FromWire, WireSnapshot};
    let snapshot = std::rc::Rc::new(WireSnapshot::new(vec![
        wire::SchemaValueNode::SecretValue(unsafe { wire::Secret::from_handle(61) }),
        wire::SchemaValueNode::U32Value(9),
    ]));
    let mut reader = snapshot.reader();
    assert_eq!(u32::read_wire(&mut reader, 1).unwrap(), 9);
    assert!(matches!(
        reader.finish(),
        Err(WireError::UnreachableResource(0))
    ));
    let mut reader = snapshot.reader();
    reader.discard(0).unwrap();
    reader.finish().unwrap();
    let mut reader = snapshot.reader();
    let handle = GuestSecretHandle::read_wire(&mut reader, 0).unwrap();
    reader.finish().unwrap();
    assert_eq!(handle.take().unwrap().take_handle(), 61);
}

#[test]
fn rich_values_and_nominal_ids_use_direct_wire_shapes() {
    let uuid = uuid::Uuid::from_u64_pair(0x1234, 0x9876);
    let tree = encode(&uuid).unwrap();
    let wire::SchemaValueNode::UuidValue(value) = &tree.value_nodes[tree.root as usize] else {
        panic!("UUID value")
    };
    assert_eq!(value.high_bits, 0x1234);
    assert_eq!(value.low_bits, 0x9876);
    assert_eq!(decode::<uuid::Uuid>(tree).unwrap(), uuid);
    let promise = golem_schema::PromiseId::new(
        golem_schema::AgentId::new(uuid),
        uuid::Uuid::from_u64_pair(0x5678, 0x4321),
        83,
    );
    assert_eq!(
        decode::<golem_schema::PromiseId>(encode(&promise).unwrap()).unwrap(),
        promise
    );
    let mut actual =
        golem_schema::schema::wit::decode_graph(&schema::<golem_schema::PromiseId>()).unwrap();
    let mut expected =
        golem_schema::schema::try_into_schema_graph::<golem_schema::PromiseId>().unwrap();
    actual.defs.sort_by(|a, b| a.id.cmp(&b.id));
    expected.defs.sort_by(|a, b| a.id.cmp(&b.id));
    assert_eq!(actual, expected);
    let date = jiff::Timestamp::new(-19, 123456789).unwrap();
    let encoded_date = encode(&date).unwrap();
    assert!(matches!(
        encoded_date.value_nodes.as_slice(),
        [wire::SchemaValueNode::DatetimeValue(wire::Datetime {
            seconds: -19,
            nanoseconds: 123456789,
        })]
    ));
    assert_eq!(decode::<jiff::Timestamp>(encoded_date).unwrap(), date);
    let duration = std::time::Duration::from_nanos(123456789);
    assert_eq!(
        decode::<std::time::Duration>(encode(&duration).unwrap()).unwrap(),
        duration
    );
    assert!(encode(&std::time::Duration::MAX).is_err());
    assert!(
        decode::<std::time::Duration>(wire::SchemaValueTree {
            root: 0,
            value_nodes: vec![wire::SchemaValueNode::DurationValue(
                wire::DurationValuePayload { nanoseconds: -1 }
            )]
        })
        .is_err()
    );
    assert!(
        decode::<jiff::Timestamp>(wire::SchemaValueTree {
            root: 0,
            value_nodes: vec![wire::SchemaValueNode::DatetimeValue(wire::Datetime {
                seconds: i64::MAX,
                nanoseconds: 0
            })]
        })
        .is_err()
    );
}

#[test]
fn standard_maps_and_bounds_roundtrip_directly() {
    let value = HashMap::from([
        ("lower".to_string(), Bound::Included(-4i32)),
        ("upper".to_string(), Bound::Excluded(19i32)),
        ("none".to_string(), Bound::Unbounded),
    ]);
    let encoded = encode(&value).unwrap();
    assert_eq!(
        decode::<HashMap<String, Bound<i32>>>(encoded).unwrap(),
        value
    );

    let graph = schema::<Bound<i32>>();
    let wire::SchemaTypeBody::VariantType(cases) = &graph.type_nodes[graph.root as usize].body
    else {
        panic!("expected bound variant schema");
    };
    assert_eq!(
        cases
            .iter()
            .map(|case| case.name.as_str())
            .collect::<Vec<_>>(),
        ["included", "excluded", "unbounded"]
    );
    assert!(cases[0].payload.is_some());
    assert!(cases[1].payload.is_some());
    assert!(cases[2].payload.is_none());
}

#[cfg(feature = "url")]
#[test]
fn direct_urls_parse_url_nodes_but_not_strings() {
    let url = url::Url::parse("https://example.com/a?b=3").unwrap();
    assert_eq!(decode::<url::Url>(encode(&url).unwrap()).unwrap(), url);
    assert!(decode::<url::Url>(encode("https://example.com/").unwrap()).is_err());
    assert!(
        decode::<url::Url>(wire::SchemaValueTree {
            root: 0,
            value_nodes: vec![wire::SchemaValueNode::UrlValue("not a url".into())]
        })
        .is_err()
    );
}

#[cfg(feature = "bytes")]
#[test]
fn bytes_use_binary_nodes_not_byte_lists() {
    let value = bytes::Bytes::from_static(&[0, 129, 255]);
    let encoded = encode(&value).unwrap();
    assert_eq!(encoded.value_nodes.len(), 1);
    match &encoded.value_nodes[encoded.root as usize] {
        wire::SchemaValueNode::BinaryValue(payload) => {
            assert_eq!(payload.bytes, [0, 129, 255]);
            assert_eq!(payload.mime_type, None);
        }
        _ => panic!("expected binary node"),
    }
    assert_eq!(decode::<bytes::Bytes>(encoded).unwrap(), value);
    let graph = schema::<bytes::Bytes>();
    assert!(matches!(
        graph.type_nodes[graph.root as usize].body,
        wire::SchemaTypeBody::BinaryType(_)
    ));
    assert!(decode::<bytes::Bytes>(encode(&vec![0u8, 129, 255]).unwrap()).is_err());
    assert_eq!(
        decode::<bytes::Bytes>(encode(&bytes::Bytes::new()).unwrap()).unwrap(),
        bytes::Bytes::new()
    );
}

// Deliberately no IntoSchema/FromSchema implementations: a hidden model adapter
// cannot satisfy these tests.
#[derive(Debug, PartialEq, FromWire, IntoWire, WireSchema)]
#[schema(named = "example.Request")]
struct Request {
    #[schema(doc = "request identifier")]
    id: u32,
    values: Vec<Option<Result<String, Fault>>>,
}

#[derive(Debug, PartialEq, FromWire, IntoWire, WireSchema)]
enum Fault {
    Missing,
    Rejected { code: u16, reason: String },
    Retry(u8, bool),
    Nested(Box<Request>),
}

#[test]
fn wire_schema_derive_builds_recursive_flat_arena() {
    let mut arena = direct::WireSchemaBuilder::default();
    String::append_schema(&mut arena);
    let root = Request::append_schema(&mut arena);
    let graph = arena.project(root);
    assert_eq!(graph.defs.len(), 2);
    assert_eq!(graph.defs[0].id, "example.Request");
    assert!(graph.defs.iter().all(|definition| definition.body >= 0));
    assert!(matches!(
        graph.type_nodes[graph.root as usize].body,
        wire::SchemaTypeBody::RefType(0)
    ));

    let request = &graph.type_nodes[graph.defs[0].body as usize];
    let wire::SchemaTypeBody::RecordType(fields) = &request.body else {
        panic!("request must be a record")
    };
    assert_eq!(fields[0].name, "id");
    assert_eq!(
        fields[0].metadata.doc.as_deref(),
        Some("request identifier")
    );

    let fault = graph
        .defs
        .iter()
        .find(|definition| definition.name.as_deref() == Some("Fault"))
        .unwrap();
    assert!(matches!(
        graph.type_nodes[fault.body as usize].body,
        wire::SchemaTypeBody::VariantType(_)
    ));
}

#[allow(dead_code)]
#[derive(WireSchema)]
#[schema(named = "example.Shared")]
struct SharedFirst {
    value: u32,
    uuid: uuid::Uuid,
}

#[allow(dead_code)]
#[derive(WireSchema)]
#[schema(named = "example.Shared")]
struct SharedIdentical {
    value: u32,
    uuid: uuid::Uuid,
}

#[allow(dead_code)]
#[derive(WireSchema)]
#[schema(named = "example.Shared")]
struct SharedDivergent {
    value: String,
}

#[allow(dead_code)]
#[derive(WireSchema)]
#[schema(named = "example.RecursiveCollision")]
struct RecursiveCollisionOuter {
    nested: Box<RecursiveCollisionInner>,
}

#[allow(dead_code)]
#[derive(WireSchema)]
#[schema(named = "example.RecursiveCollision")]
struct RecursiveCollisionInner {
    value: u32,
}

mod oracle_nominal_collision {
    use super::*;

    #[allow(dead_code)]
    #[derive(WireSchema)]
    #[schema(named = "example.OracleNominalCollision")]
    pub(super) struct A {
        x: u32,
        next: Option<Box<A>>,
    }

    #[allow(dead_code)]
    #[derive(WireSchema)]
    #[schema(named = "example.OracleNominalCollision")]
    pub(super) struct B {
        x: u32,
        next: Option<Box<C>>,
    }

    #[allow(dead_code)]
    #[derive(WireSchema)]
    #[schema(named = "example.OracleNominalCollision")]
    pub(super) struct C {
        divergent: String,
    }
}

#[test]
fn nominal_wire_schema_ids_deduplicate_only_identical_implementations() {
    let mut builder = direct::WireSchemaBuilder::default();
    let first = SharedFirst::append_schema(&mut builder);
    let identical = SharedIdentical::append_schema(&mut builder);
    let identical_again = SharedIdentical::append_schema(&mut builder);
    let graph = builder.finish(identical_again);
    assert_eq!(graph.defs.len(), 1);
    assert!(matches!(
        graph.type_nodes[first as usize].body,
        wire::SchemaTypeBody::RefType(0)
    ));
    assert!(matches!(
        graph.type_nodes[identical as usize].body,
        wire::SchemaTypeBody::RefType(0)
    ));
    assert!(matches!(
        graph.type_nodes[identical_again as usize].body,
        wire::SchemaTypeBody::RefType(0)
    ));

    assert!(
        std::panic::catch_unwind(|| {
            let mut builder = direct::WireSchemaBuilder::default();
            SharedFirst::append_schema(&mut builder);
            SharedDivergent::append_schema(&mut builder);
        })
        .is_err()
    );
    assert!(std::panic::catch_unwind(schema::<RecursiveCollisionOuter>).is_err());

    assert!(
        std::panic::catch_unwind(|| {
            let mut builder = direct::WireSchemaBuilder::default();
            oracle_nominal_collision::A::append_schema(&mut builder);
            oracle_nominal_collision::B::append_schema(&mut builder);
        })
        .is_err()
    );
}

#[test]
fn wire_schema_single_field_variant_payload_matches_encoder() {
    let encoded = encode(&Fault::Nested(Box::new(Request {
        id: 1,
        values: Vec::new(),
    })))
    .unwrap();
    let wire::SchemaValueNode::VariantValue(encoded_variant) =
        &encoded.value_nodes[encoded.root as usize]
    else {
        panic!("fault must encode as a variant")
    };
    assert!(matches!(
        encoded.value_nodes[encoded_variant.payload.unwrap() as usize],
        wire::SchemaValueNode::RecordValue(_)
    ));

    let graph = schema::<Fault>();
    let definition = &graph.defs[0];
    let wire::SchemaTypeBody::VariantType(cases) = &graph.type_nodes[definition.body as usize].body
    else {
        panic!("fault must be a variant")
    };
    let payload = cases[3].payload.expect("tuple case must have a payload");
    assert!(matches!(
        graph.type_nodes[payload as usize].body,
        wire::SchemaTypeBody::RefType(_)
    ));
}

#[derive(Debug, PartialEq, FromWire, IntoWire)]
struct Pair(u16, String);

#[derive(Debug, PartialEq, FromWire, IntoWire)]
struct Empty;

#[derive(Debug, PartialEq, FromWire, IntoWire)]
#[schema(transparent)]
struct Label(String);

fn tree(nodes: Vec<wire::SchemaValueNode>, root: i32) -> wire::SchemaValueTree {
    wire::SchemaValueTree {
        value_nodes: nodes,
        root,
    }
}

#[test]
fn decode_uses_indices_not_arena_order_and_accepts_named_concrete_types() {
    use wire::SchemaValueNode::*;
    let input = tree(
        vec![
            StringValue("denied".into()),
            U32Value(73),
            RecordValue(vec![1, 6]),
            U16Value(409),
            RecordValue(vec![3, 0]),
            VariantValue(wire::VariantValuePayload {
                case: 1,
                payload: Some(4),
            }),
            ListValue(vec![8, 9]),
            ResultValue(wire::ResultValuePayload::ErrValue(Some(5))),
            OptionValue(Some(7)),
            OptionValue(None),
        ],
        2,
    );
    assert_eq!(
        decode::<Request>(input).unwrap(),
        Request {
            id: 73,
            values: vec![
                Some(Err(Fault::Rejected {
                    code: 409,
                    reason: "denied".into()
                })),
                None
            ],
        }
    );
}

#[test]
fn encoder_emits_exact_wire_shapes_without_schema_traits() {
    use wire::SchemaValueNode::*;
    let encoded = encode(&Request {
        id: 91,
        values: vec![Some(Ok("ok".into()))],
    })
    .unwrap();
    assert_eq!(encoded.root, 5);
    assert_eq!(encoded.value_nodes.len(), 6);
    assert!(matches!(&encoded.value_nodes[0], U32Value(91)));
    assert!(matches!(&encoded.value_nodes[1], StringValue(s) if s == "ok"));
    assert!(matches!(
        &encoded.value_nodes[2],
        ResultValue(wire::ResultValuePayload::OkValue(Some(1)))
    ));
    assert!(matches!(&encoded.value_nodes[3], OptionValue(Some(2))));
    assert!(matches!(&encoded.value_nodes[4], ListValue(indices) if indices == &[3]));
    assert!(matches!(&encoded.value_nodes[5], RecordValue(indices) if indices == &[0, 4]));
}

#[test]
fn structural_errors_are_rejected_before_entering_concrete_body() {
    use wire::SchemaValueNode::*;
    assert_eq!(
        decode::<Pair>(tree(vec![TupleValue(vec![1]), U16Value(4)], 0)),
        Err(WireError::Shape("field count"))
    );
    assert_eq!(
        decode::<Pair>(tree(
            vec![
                TupleValue(vec![1, 2, 3]),
                U16Value(4),
                StringValue("x".into()),
                BoolValue(false)
            ],
            0
        )),
        Err(WireError::Shape("field count"))
    );
    assert_eq!(
        decode::<Pair>(tree(
            vec![TupleValue(vec![2, 1]), U16Value(4), StringValue("x".into())],
            0
        )),
        Err(WireError::Shape("U16Value"))
    );
    assert_eq!(
        decode::<Vec<u16>>(tree(vec![ListValue(vec![1, 1]), U16Value(4)], 0)),
        Err(WireError::AliasedNode(1))
    );
    assert_eq!(
        decode::<Option<Box<Option<u16>>>>(tree(vec![OptionValue(Some(0))], 0)),
        Err(WireError::AliasedNode(0))
    );
    assert_eq!(
        decode::<String>(tree(vec![StringValue("x".into())], -1)),
        Err(WireError::OutOfBounds(-1))
    );
    assert_eq!(
        decode::<String>(tree(vec![], 0)),
        Err(WireError::OutOfBounds(0))
    );
    assert_eq!(
        decode::<Fault>(tree(
            vec![VariantValue(wire::VariantValuePayload {
                case: 2,
                payload: None
            })],
            0
        )),
        Err(WireError::Shape("variant payload"))
    );
    assert_eq!(
        decode::<Fault>(tree(
            vec![
                VariantValue(wire::VariantValuePayload {
                    case: 0,
                    payload: Some(1)
                }),
                U8Value(2)
            ],
            0
        )),
        Err(WireError::Shape("absent variant payload"))
    );
    assert_eq!(
        decode::<Fault>(tree(
            vec![VariantValue(wire::VariantValuePayload {
                case: 99,
                payload: None
            })],
            0
        )),
        Err(WireError::Shape("variant case"))
    );
}

#[test]
fn result_unit_payload_and_unit_record_are_distinct() {
    use wire::SchemaValueNode::*;
    let value = encode(&Ok::<(), String>(())).unwrap();
    assert_eq!(value.value_nodes.len(), 1);
    assert!(matches!(
        value.value_nodes[0],
        ResultValue(wire::ResultValuePayload::OkValue(None))
    ));
    assert_eq!(decode::<Result<(), String>>(value).unwrap(), Ok(()));
    assert_eq!(
        decode::<Result<String, ()>>(tree(
            vec![ResultValue(wire::ResultValuePayload::OkValue(None))],
            0
        )),
        Err(WireError::Shape("result payload"))
    );
    assert_eq!(
        decode::<Empty>(tree(vec![RecordValue(vec![])], 0)),
        Ok(Empty)
    );
    assert_eq!(
        decode::<Empty>(tree(vec![TupleValue(vec![])], 0)),
        Err(WireError::Shape("RecordValue"))
    );
    assert_eq!(
        decode::<Label>(tree(vec![StringValue("label".into())], 0)),
        Ok(Label("label".into()))
    );
}

#[test]
fn unit_result_rejects_present_payload() {
    use wire::SchemaValueNode::*;
    assert!(
        decode::<Result<(), String>>(tree(
            vec![
                ResultValue(wire::ResultValuePayload::OkValue(Some(1))),
                TupleValue(vec![]),
            ],
            0,
        ))
        .is_err()
    );
}

#[test]
fn nested_custom_errors_roundtrip() {
    for value in [
        Fault::Missing,
        Fault::Retry(9, false),
        Fault::Nested(Box::new(Request {
            id: 6,
            values: vec![None, Some(Ok("deep".into()))],
        })),
    ] {
        assert_eq!(decode::<Fault>(encode(&value).unwrap()).unwrap(), value);
    }
}

#[derive(FromWire, IntoWire)]
struct Resources {
    secret: GuestSecretHandle,
    tokens: Vec<Option<GuestQuotaTokenHandle>>,
    card: GuestPermissionCardHandle,
    stream: golem_schema::SchemaValueStream,
}

#[test]
async fn direct_resource_transfer_consumes_handles_once() {
    let secret = GuestSecretHandle::new(unsafe { wire::Secret::from_handle(17) });
    let quota = GuestQuotaTokenHandle::new(unsafe { wire::QuotaToken::from_handle(29) });
    let card = GuestPermissionCardHandle::new(unsafe { wire::PermissionCard::from_handle(43) });
    let stream = golem_schema::SchemaValueStream::from_wrapped(unsafe {
        wire::SchemaValueStream::from_handle(59)
    });
    let value = Resources {
        secret: secret.clone(),
        tokens: vec![None, Some(quota.clone())],
        card: card.clone(),
        stream: stream.clone(),
    };
    let encoded = encode_async(&value).await.unwrap();
    assert!(!secret.is_present());
    assert!(!quota.is_present());
    assert!(!card.is_present());
    assert!(!stream.is_present());
    use golem_schema::schema::wit::direct::{FromWire, WireSnapshot};
    let snapshot = std::rc::Rc::new(WireSnapshot::new(encoded.value_nodes));
    let mut first = snapshot.reader();
    let decoded = Resources::read_wire(&mut first, encoded.root).unwrap();
    first.finish().unwrap();
    let mut second = snapshot.reader();
    let alias = Resources::read_wire(&mut second, encoded.root).unwrap();
    second.finish().unwrap();
    assert_eq!(decoded.secret.cell_id(), alias.secret.cell_id());
    assert_eq!(decoded.card.cell_id(), alias.card.cell_id());
    assert_eq!(
        decoded.tokens[1].as_ref().unwrap().cell_id(),
        alias.tokens[1].as_ref().unwrap().cell_id()
    );
    let forwarded = encode(&decoded).unwrap();
    let mut handles = Vec::new();
    for node in forwarded.value_nodes {
        match node {
            wire::SchemaValueNode::SecretValue(handle) => {
                handles.push(("secret", handle.take_handle()))
            }
            wire::SchemaValueNode::QuotaTokenHandle(handle) => {
                handles.push(("quota", handle.take_handle()))
            }
            wire::SchemaValueNode::PermissionCardHandle(handle) => {
                handles.push(("card", handle.take_handle()))
            }
            wire::SchemaValueNode::StreamValue(handle) => {
                handles.push(("stream", handle.take_handle()))
            }
            _ => {}
        }
    }
    assert_eq!(
        handles,
        vec![("secret", 17), ("quota", 29), ("card", 43), ("stream", 59)]
    );
    assert!(matches!(
        encode(&alias),
        Err(WireError::ConsumedResource("secret"))
    ));
}

#[test]
fn resource_preflight_failure_preserves_earlier_and_aliased_handles() {
    let secret = GuestSecretHandle::new(unsafe { wire::Secret::from_handle(71) });
    let quota = GuestQuotaTokenHandle::new(unsafe { wire::QuotaToken::from_handle(83) });
    let value = (secret.clone(), vec![quota.clone(), quota.clone()]);
    assert!(matches!(
        encode(&value),
        Err(WireError::AliasedResource("quota-token"))
    ));
    assert!(secret.is_present());
    assert!(quota.is_present());
    assert_eq!(quota.take().unwrap().take_handle(), 83);
    assert!(matches!(
        encode(&value),
        Err(WireError::ConsumedResource("quota-token"))
    ));
    assert!(secret.is_present());
    assert_eq!(secret.take().unwrap().take_handle(), 71);
}

#[test]
fn constructor_quota_rejection_preserves_every_handle() {
    use golem_schema::schema::wit::direct::{IntoWire, WirePreflight};

    let secret = GuestSecretHandle::new(unsafe { wire::Secret::from_handle(71) });
    let quota = GuestQuotaTokenHandle::new(unsafe { wire::QuotaToken::from_handle(83) });
    let value = (secret.clone(), vec![None, Some(quota.clone())]);
    let mut preflight = WirePreflight::default();
    value.preflight(&mut preflight).unwrap();
    assert!(matches!(
        preflight.reject_quota_tokens(),
        Err(WireError::ForbiddenResource("quota-token"))
    ));
    assert_eq!(secret.take().unwrap().take_handle(), 71);
    assert_eq!(quota.take().unwrap().take_handle(), 83);
    let mut preflight = WirePreflight::default();
    ("ordinary".to_string(), vec![1u32, 7])
        .preflight(&mut preflight)
        .unwrap();
    preflight.reject_quota_tokens().unwrap();
}

#[test]
fn stream_presence_uses_type_metadata_without_building_a_schema() {
    use golem_schema::schema::wit::direct::{WireSchema, WireSchemaBuilder};
    use std::collections::{BTreeMap, HashSet};

    struct Stream;
    impl WireSchema for Stream {
        fn contains_stream(_: &mut HashSet<&'static str>) -> bool {
            true
        }
        fn append_schema(_: &mut WireSchemaBuilder) -> i32 {
            panic!("must not build a schema")
        }
    }
    #[allow(dead_code)]
    #[derive(WireSchema)]
    struct Recursive {
        children: Vec<Recursive>,
    }
    #[allow(dead_code)]
    #[derive(WireSchema)]
    struct RecursiveStream {
        children: Vec<RecursiveStream>,
        stream: Option<Stream>,
    }
    assert!(!Recursive::contains_stream(&mut HashSet::new()));
    assert!(RecursiveStream::contains_stream(&mut HashSet::new()));
    assert!(
        <BTreeMap<String, Result<Box<RecursiveStream>, u32>>>::contains_stream(&mut HashSet::new())
    );
    assert!(!<(String, Option<Result<Box<Recursive>, u32>>)>::contains_stream(&mut HashSet::new()));
}

#[derive(Debug, PartialEq, IntoWire, FromWire, WireSchema)]
struct Rich {
    #[schema(text(language = "hu", regex = "[a-z]+"))]
    text: String,
    #[schema(binary(mime_type = "application/octet-stream"))]
    bytes: Vec<u8>,
    #[schema(url(allowed_schemes = "https"))]
    url: String,
    #[schema(skip)]
    ignored: bool,
}

#[test]
fn rich_fields_preserve_wire_semantics_without_guest_validation() {
    use wire::SchemaValueNode::*;
    let graph = schema::<Rich>();
    let wire::SchemaTypeBody::RecordType(fields) =
        &graph.type_nodes[graph.defs[0].body as usize].body
    else {
        panic!("expected rich record schema");
    };
    assert_eq!(fields.len(), 3);
    assert!(
        matches!(&graph.type_nodes[fields[0].body as usize].body, wire::SchemaTypeBody::TextType(spec) if spec.languages.as_deref() == Some(&["hu".to_string()]) && spec.regex.as_deref() == Some("[a-z]+"))
    );
    assert!(
        matches!(&graph.type_nodes[fields[1].body as usize].body, wire::SchemaTypeBody::BinaryType(spec) if spec.mime_types.as_deref() == Some(&["application/octet-stream".to_string()]))
    );
    assert!(
        matches!(&graph.type_nodes[fields[2].body as usize].body, wire::SchemaTypeBody::UrlType(spec) if spec.allowed_schemes.as_deref() == Some(&["https".to_string()]))
    );
    let value = Rich {
        text: "ÁRVÍZ".into(),
        bytes: vec![0, 255, 13],
        url: "host-validation-is-not-this-converters-job".into(),
        ignored: false,
    };
    let encoded = encode(&value).unwrap();
    assert!(
        matches!(&encoded.value_nodes[0], TextValue(v) if v.text == "ÁRVÍZ" && v.language.as_deref() == Some("hu"))
    );
    assert!(
        matches!(&encoded.value_nodes[1], BinaryValue(v) if v.bytes == [0, 255, 13] && v.mime_type.as_deref() == Some("application/octet-stream"))
    );
    assert!(matches!(&encoded.value_nodes[2], UrlValue(v) if v == &value.url));
    assert!(matches!(&encoded.value_nodes[3], RecordValue(v) if v == &[0, 1, 2]));
    assert_eq!(decode::<Rich>(encoded).unwrap(), value);
}

#[derive(Debug, PartialEq, IntoWire, FromWire, WireSchema)]
#[schema(union, rename_all = "kebab-case")]
enum Choice<T> {
    #[schema(prefix = "x")]
    FirstValue(T),
    #[schema(rename = "other", suffix = "y")]
    SecondValue(T),
}

#[derive(Debug, PartialEq, IntoWire, FromWire, WireSchema)]
#[schema(transparent)]
struct Unit(());

#[test]
fn boxed_transparent_unit_result_schema_has_no_payload() {
    let graph = schema::<Result<Box<Unit>, String>>();
    let wire::SchemaTypeBody::ResultType(spec) = &graph.type_nodes[graph.root as usize].body else {
        panic!("expected result schema");
    };
    assert!(spec.ok.is_none());
    assert!(matches!(
        graph.type_nodes[spec.err.unwrap() as usize].body,
        wire::SchemaTypeBody::StringType
    ));
    let encoded = encode(&Ok::<Box<Unit>, String>(Box::new(Unit(())))).unwrap();
    assert!(matches!(
        encoded.value_nodes[encoded.root as usize],
        wire::SchemaValueNode::ResultValue(wire::ResultValuePayload::OkValue(None))
    ));
    assert_eq!(decode_result_payload::<Unit>(None).unwrap(), Unit(()));
    assert_eq!(
        decode_result_payload::<Box<Unit>>(None).unwrap(),
        Box::new(Unit(()))
    );
    assert!(decode_result_payload::<String>(None).is_err());
}

#[derive(Debug, PartialEq, IntoWire, FromWire)]
enum Mode {
    First,
    Second,
}

#[test]
fn generic_union_tags_unit_payloads_and_enum_indices_are_direct() {
    use wire::SchemaValueNode::*;
    let graph = schema::<Choice<String>>();
    let wire::SchemaTypeBody::UnionType(spec) = &graph.type_nodes[graph.defs[0].body as usize].body
    else {
        panic!("expected union schema");
    };
    assert_eq!(spec.branches[0].tag, "first-value");
    assert_eq!(spec.branches[1].tag, "other");
    assert!(
        matches!(&spec.branches[1].discriminator, wire::DiscriminatorRule::Suffix(suffix) if suffix == "y")
    );
    assert!(matches!(
        graph.type_nodes[spec.branches[1].body as usize].body,
        wire::SchemaTypeBody::StringType
    ));
    let encoded = encode(&Choice::SecondValue("body".to_string())).unwrap();
    assert!(matches!(&encoded.value_nodes[1], UnionValue(v) if v.tag == "other" && v.body == 0));
    assert_eq!(
        decode::<Choice<String>>(encoded).unwrap(),
        Choice::SecondValue("body".into())
    );
    assert!(
        decode::<Choice<String>>(tree(
            vec![
                UnionValue(wire::UnionValuePayload {
                    tag: "SecondValue".into(),
                    body: 1
                }),
                StringValue("body".into())
            ],
            0
        ))
        .is_err()
    );
    let encoded = encode(&Err::<String, Unit>(Unit(()))).unwrap();
    assert!(matches!(
        &encoded.value_nodes[0],
        ResultValue(wire::ResultValuePayload::ErrValue(None))
    ));
    assert_eq!(
        decode::<Result<String, Unit>>(encoded).unwrap(),
        Err(Unit(()))
    );
    assert_eq!(
        decode::<Mode>(tree(vec![EnumValue(1)], 0)).unwrap(),
        Mode::Second
    );
    assert!(decode::<Mode>(tree(vec![EnumValue(2)], 0)).is_err());
}

#[allow(dead_code)]
mod shadowed_names {
    use golem_schema_derive::{FromWire, IntoWire};

    struct Result;
    struct Option;
    struct Ok;
    struct Err;
    struct Some;
    struct None;
    struct Default;

    #[derive(Debug, PartialEq, FromWire, IntoWire)]
    pub struct Message {
        #[schema(text(language = "en"))]
        pub text: String,
        #[schema(skip)]
        pub ignored: bool,
    }

    #[derive(Debug, PartialEq, FromWire, IntoWire)]
    pub enum Never {}
}

#[test]
fn derives_handle_shadowed_prelude_names_and_uninhabited_variants() {
    let value = shadowed_names::Message {
        text: "message".into(),
        ignored: false,
    };
    assert_eq!(
        decode::<shadowed_names::Message>(encode(&value).unwrap()).unwrap(),
        value
    );
    assert_eq!(
        decode::<shadowed_names::Never>(tree(
            vec![wire::SchemaValueNode::VariantValue(
                wire::VariantValuePayload {
                    case: 0,
                    payload: None,
                }
            )],
            0,
        )),
        Err(WireError::Shape("variant case"))
    );
}

#[test]
fn skipped_generic_field_does_not_require_wire_traits() {
    struct NotWire;

    #[derive(IntoWire, FromWire, WireSchema)]
    struct Envelope<T> {
        value: u8,
        #[schema(skip)]
        marker: std::marker::PhantomData<T>,
    }

    let value = Envelope::<NotWire> {
        value: 7,
        marker: std::marker::PhantomData,
    };
    let encoded = encode(&value).unwrap();
    assert_eq!(decode::<Envelope<NotWire>>(encoded).unwrap().value, 7);
    let graph = schema::<Envelope<NotWire>>();
    let wire::SchemaTypeBody::RecordType(fields) =
        &graph.type_nodes[graph.defs[0].body as usize].body
    else {
        panic!("expected record schema");
    };
    assert_eq!(fields.len(), 1);

    #[derive(IntoWire, FromWire)]
    struct WithDefault<T> {
        value: u16,
        #[schema(skip)]
        extra: T,
    }

    #[derive(Default)]
    struct LocalOnly;
    let encoded = encode(&WithDefault {
        value: 8193,
        extra: LocalOnly,
    })
    .unwrap();
    let decoded = decode::<WithDefault<LocalOnly>>(encoded).unwrap();
    assert_eq!(decoded.value, 8193);
    let _: LocalOnly = decoded.extra;

    #[derive(Debug, PartialEq, IntoWire, FromWire, WireSchema)]
    enum NamedEnvelope<T> {
        Value {
            before: u8,
            #[schema(skip)]
            marker: std::marker::PhantomData<T>,
            #[schema(default = "default_count")]
            count: u16,
            after: String,
        },
    }

    fn default_count() -> u16 {
        42
    }

    let value = NamedEnvelope::<NotWire>::Value {
        before: 7,
        marker: std::marker::PhantomData,
        count: 99,
        after: "done".to_string(),
    };
    let encoded = encode(&value).unwrap();
    assert!(matches!(
        &encoded.value_nodes[2],
        wire::SchemaValueNode::RecordValue(fields) if fields == &[0, 1]
    ));
    let NamedEnvelope::Value {
        before,
        marker: _,
        count,
        after,
    } = decode::<NamedEnvelope<NotWire>>(encoded).unwrap();
    assert_eq!(before, 7);
    assert_eq!(count, 42);
    assert_eq!(after, "done");
    let graph = schema::<NamedEnvelope<NotWire>>();
    let wire::SchemaTypeBody::VariantType(cases) =
        &graph.type_nodes[graph.defs[0].body as usize].body
    else {
        panic!("expected variant schema");
    };
    let payload = cases[0].payload.expect("expected named payload");
    let wire::SchemaTypeBody::RecordType(fields) = &graph.type_nodes[payload as usize].body else {
        panic!("expected record payload");
    };
    assert_eq!(fields.len(), 2);
    assert_eq!(fields[0].name, "before");
    assert_eq!(fields[1].name, "after");
}

mod preparation {
    use super::*;
    use golem_schema::schema::wit::direct::{IntoWire, WirePreflight, WireWriter};
    use std::cell::RefCell;
    use std::future::Future;
    use std::rc::Rc;
    use std::task::{Context, Poll, Waker};
    use test_r::test;

    struct Probe {
        events: Rc<RefCell<Vec<&'static str>>>,
        reject_preflight: bool,
        suspend: bool,
    }

    struct Guard(Rc<RefCell<Vec<&'static str>>>);

    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.borrow_mut().push("cleanup");
        }
    }

    impl IntoWire for Probe {
        fn preflight(&self, _: &mut WirePreflight) -> Result<(), WireError> {
            self.events.borrow_mut().push("preflight");
            if self.reject_preflight {
                Err(WireError::ForbiddenResource("probe"))
            } else {
                Ok(())
            }
        }

        async fn prepare_wire(&self) -> Result<(), WireError> {
            self.events.borrow_mut().push("prepare");
            let _guard = Guard(self.events.clone());
            if self.suspend {
                std::future::pending::<()>().await;
            }
            Ok(())
        }

        fn write_wire(&self, writer: &mut WireWriter) -> Result<i32, WireError> {
            self.events.borrow_mut().push("write");
            false.write_wire(writer)
        }
    }

    #[test]
    async fn custom_preparation_runs_only_after_whole_value_preflight() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let mut values = vec![
            Probe {
                events: events.clone(),
                reject_preflight: false,
                suspend: false,
            },
            Probe {
                events: events.clone(),
                reject_preflight: true,
                suspend: false,
            },
        ];
        assert!(matches!(
            encode_async(&values).await,
            Err(WireError::ForbiddenResource("probe"))
        ));
        assert_eq!(*events.borrow(), ["preflight", "preflight"]);
        events.borrow_mut().clear();
        values[1].reject_preflight = false;
        encode_async(&values).await.unwrap();
        assert_eq!(
            *events.borrow(),
            [
                "preflight",
                "preflight",
                "prepare",
                "cleanup",
                "prepare",
                "cleanup",
                "write",
                "write"
            ]
        );
    }

    #[test]
    fn cancellation_drops_custom_preparation_without_transfer() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let values = vec![Probe {
            events: events.clone(),
            reject_preflight: false,
            suspend: true,
        }];
        {
            let mut future = std::pin::pin!(encode_async(&values));
            assert!(matches!(
                future
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop())),
                Poll::Pending
            ));
            assert_eq!(*events.borrow(), ["preflight", "prepare"]);
        }
        assert_eq!(*events.borrow(), ["preflight", "prepare", "cleanup"]);
    }

    #[test]
    async fn asynchronous_alias_rejection_preserves_every_handle() {
        let secret = GuestSecretHandle::new(unsafe { wire::Secret::from_handle(71) });
        let quota = GuestQuotaTokenHandle::new(unsafe { wire::QuotaToken::from_handle(83) });
        let values = (secret.clone(), vec![quota.clone(), quota.clone()]);
        assert!(matches!(
            encode_async(&values).await,
            Err(WireError::AliasedResource("quota-token"))
        ));
        assert!(secret.is_present());
        assert!(quota.is_present());
        assert_eq!(secret.take().unwrap().take_handle(), 71);
        assert_eq!(quota.take().unwrap().take_handle(), 83);
    }

    #[test]
    async fn no_preparation_flag_never_skips_preflight() {
        struct PreflightOnly;
        impl IntoWire for PreflightOnly {
            const NEEDS_PREPARATION: bool = false;

            fn preflight(&self, _: &mut WirePreflight) -> Result<(), WireError> {
                Err(WireError::ForbiddenResource("probe"))
            }

            fn write_wire(&self, _: &mut WireWriter) -> Result<i32, WireError> {
                panic!("failed preflight must prevent writing")
            }
        }
        assert!(matches!(
            encode_async(&vec![PreflightOnly]).await,
            Err(WireError::ForbiddenResource("probe"))
        ));
    }
}

#[derive(golem_schema_derive::Schema)]
#[schema(named = "example.Holder")]
struct Holder<T> {
    value: T,
}

fn assert_generic_named_type_ids_agree<T>()
where
    T: golem_schema::schema::IntoSchema + direct::WireSchema,
{
    assert_eq!(T::wire_type_id(), T::type_id().0);
    assert_eq!(
        Holder::<T>::wire_type_id(),
        <Holder<T> as golem_schema::schema::IntoSchema>::type_id().0
    );
    let mut actual = golem_schema::schema::wit::decode_graph(&schema::<Holder<T>>()).unwrap();
    let mut expected = golem_schema::schema::try_into_schema_graph::<Holder<T>>().unwrap();
    actual.defs.sort_by(|a, b| a.id.cmp(&b.id));
    expected.defs.sort_by(|a, b| a.id.cmp(&b.id));
    assert_eq!(actual, expected);
}

#[test]
fn generic_named_types_get_the_same_id_on_the_schema_and_wire_paths() {
    assert_generic_named_type_ids_agree::<String>();
    assert_generic_named_type_ids_agree::<std::path::PathBuf>();
    #[cfg(feature = "url")]
    assert_generic_named_type_ids_agree::<url::Url>();
    assert_generic_named_type_ids_agree::<GuestSecretHandle>();
    assert_generic_named_type_ids_agree::<GuestQuotaTokenHandle>();
    assert_generic_named_type_ids_agree::<GuestPermissionCardHandle>();
    assert_generic_named_type_ids_agree::<golem_schema::schema::SchemaValueStream>();
}

#[test]
fn strings_decode_text_values_on_the_schema_and_wire_paths() {
    use golem_schema::schema::{FromSchema, SchemaValue, TextValuePayload};
    let value = SchemaValue::Text(TextValuePayload {
        text: "refined".to_string(),
        language: None,
    });
    let tree = golem_schema::schema::wit::encode_value(&value).unwrap();
    assert_eq!(decode::<String>(tree).unwrap(), "refined");
    assert_eq!(String::from_value(&value).unwrap(), "refined");
}

#[test]
fn std_durations_beyond_the_i64_nanosecond_range_fail_to_encode() {
    let too_long =
        std::time::Duration::from_nanos(i64::MAX as u64) + std::time::Duration::from_nanos(1);
    assert!(matches!(encode(&too_long), Err(WireError::Shape(_))));
    let quota = GuestQuotaTokenHandle::new(unsafe { wire::QuotaToken::from_handle(97) });
    assert!(matches!(
        encode(&(quota.clone(), vec![too_long])),
        Err(WireError::Shape(_))
    ));
    assert_eq!(quota.take().unwrap().take_handle(), 97);
    let longest = std::time::Duration::from_nanos(i64::MAX as u64);
    assert_direct_parity(longest);
}

#[cfg(feature = "jiff")]
#[test]
fn jiff_durations_beyond_the_i64_nanosecond_range_fail_to_encode() {
    use golem_schema::schema::{IntoSchema, SchemaValue};
    for too_long in [jiff::SignedDuration::MAX, jiff::SignedDuration::MIN] {
        assert!(matches!(encode(&too_long), Err(WireError::Shape(_))));
    }
    assert!(matches!(
        jiff::SignedDuration::MAX.to_value(),
        SchemaValue::Duration(p) if p.nanoseconds == i64::MAX
    ));
    assert!(matches!(
        jiff::SignedDuration::MIN.to_value(),
        SchemaValue::Duration(p) if p.nanoseconds == i64::MIN
    ));
    assert_direct_parity(jiff::SignedDuration::from_nanos(i64::MIN));
}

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

// A test host outside the worker executor, whose resources no runtime image holds.
#![allow(clippy::disallowed_methods)]

use golem_common::schema::graph::{SchemaGraph, SchemaTypeDef, TypedSchemaValue};
use golem_common::schema::metadata::TypeId;
use golem_common::schema::proptest_strategies as strategies;
use golem_common::schema::schema_type::SchemaType;
use golem_common::schema::schema_value::{
    PermissionCardValuePayload, QuotaTokenValuePayload, SchemaValue, SecretValuePayload,
};
use golem_schema::model::EnvironmentId;
use golem_schema::schema::wit::{
    DecodeError, EncodeError, PermissionCardHandleRep, PermissionCardResolver, QuotaTokenHandleRep,
    QuotaTokenResolver, SchemaValueStreamResolver, SecretHandleRep, SecretResolver, decode_graph,
    decode_typed, decode_typed_rejecting_quota_with, decode_value,
    decode_value_rejecting_quota_with, decode_value_with, encode_graph, encode_typed, encode_value,
    encode_value_with, encode_value_with_streams, wire,
};
use golem_schema::schema::{SchemaValueStream, SchemaValueStreamHandleRep};
use jiff::Timestamp as JiffTimestamp;
use proptest::prelude::*;
use strategies::{
    schema_graph_strategy, transportable_schema_value_strategy,
    transportable_typed_schema_value_strategy,
};
use test_r::test;
use wasmtime::component::{Resource, ResourceTable};

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Encoding and then decoding any well-formed schema graph yields the
    /// original graph (recursive equality).
    #[test]
    fn graph_round_trip(graph in schema_graph_strategy()) {
        let wire = encode_graph(&graph).expect("encode");
        let back = decode_graph(&wire).expect("decode");
        prop_assert_eq!(graph, back);
    }

    /// Encoding and then decoding any schema value yields a value
    /// bitwise-equal to the original (with `NaN`-tolerant comparison for
    /// floats, see [`golem_common::schema::proptest_strategies::schema_values_eq`]).
    #[test]
    fn value_round_trip(value in transportable_schema_value_strategy()) {
        let wire = encode_value(&value).expect("encode");
        let back = decode_value(&wire).expect("decode");
        prop_assert!(
            strategies::schema_values_eq(&value, &back),
            "value round-trip mismatch:\n  before: {value:?}\n  after:  {back:?}"
        );
    }

    /// Encoding and then decoding any [`TypedSchemaValue`] preserves both
    /// the graph and the value tree.
    #[test]
    fn typed_round_trip(typed in transportable_typed_schema_value_strategy()) {
        let wire = encode_typed(&typed).expect("encode");
        let back = decode_typed(&wire).expect("decode");
        prop_assert_eq!(typed.graph(), back.graph());
        prop_assert!(
            strategies::schema_values_eq(typed.value(), back.value()),
            "typed value round-trip mismatch:\n  before: {:?}\n  after:  {:?}",
            typed.value(),
            back.value()
        );
    }
}

// ---------- negative-case fixtures (not properties) ----------

#[test]
fn duplicate_def_id_is_rejected_on_encode() {
    let graph = SchemaGraph {
        defs: vec![
            SchemaTypeDef {
                id: TypeId::new("dup"),
                name: None,
                body: SchemaType::s32(),
            },
            SchemaTypeDef {
                id: TypeId::new("dup"),
                name: None,
                body: SchemaType::s64(),
            },
        ],
        root: SchemaType::ref_to(TypeId::new("dup")),
    };
    let err = encode_graph(&graph).expect_err("should fail");
    assert!(matches!(err, EncodeError::DuplicateTypeId(_)));
}

#[test]
fn unknown_ref_is_rejected_on_encode() {
    let graph = SchemaGraph::anonymous(SchemaType::ref_to(TypeId::new("missing")));
    let err = encode_graph(&graph).expect_err("should fail");
    assert!(matches!(err, EncodeError::UnknownTypeId(_)));
}

/// Deterministic numeric-restriction vectors round-trip through the WIT codec
/// exactly.
#[test]
fn numeric_restrictions_wit_golden_round_trip() {
    for (label, ty) in golem_common::schema::golden_numeric_schema_types() {
        let graph = SchemaGraph::anonymous(ty);
        let wire = encode_graph(&graph).expect("encode");
        let back = decode_graph(&wire).expect("decode");
        assert_eq!(graph, back, "wit numeric golden mismatch: {label}");
    }
}

/// A `some(empty)` numeric restriction on the WIT wire normalizes to `None` when
/// decoded, both through the native encode path and a hand-built wire payload
/// carrying an empty-string `unit`.
#[test]
fn numeric_empty_restrictions_normalize_to_none_wit() {
    use golem_common::schema::schema_type::{NumericRestrictions, SchemaType};

    // Native Some(empty) encodes as some(empty wire) and decodes back to None.
    let graph = SchemaGraph::anonymous(SchemaType::U32 {
        restrictions: Some(NumericRestrictions::default()),
        metadata: Default::default(),
    });
    let wire = encode_graph(&graph).expect("encode");
    let back = decode_graph(&wire).expect("decode");
    assert_eq!(back.root.numeric_restrictions(), None);

    // A hand-built wire payload with an empty-string unit also normalizes away.
    let wire_graph = wire::SchemaGraph {
        type_nodes: vec![wire::SchemaTypeNode {
            body: wire::SchemaTypeBody::U32Type(Some(wire::NumericRestrictions {
                min: None,
                max: None,
                unit: Some(String::new()),
            })),
            metadata: empty_metadata(),
        }],
        defs: vec![],
        root: 0,
    };
    let back = decode_graph(&wire_graph).expect("decode");
    assert_eq!(back.root.numeric_restrictions(), None);
}

#[test]
fn duplicate_def_id_is_rejected_on_decode() {
    let graph = wire::SchemaGraph {
        type_nodes: vec![wire::SchemaTypeNode {
            body: wire::SchemaTypeBody::S32Type(None),
            metadata: empty_metadata(),
        }],
        defs: vec![
            wire::SchemaTypeDef {
                id: "dup".to_string(),
                name: None,
                body: 0,
            },
            wire::SchemaTypeDef {
                id: "dup".to_string(),
                name: None,
                body: 0,
            },
        ],
        root: 0,
    };
    let err = decode_graph(&graph).expect_err("should fail");
    assert!(matches!(err, DecodeError::DuplicateTypeId(_)));
}

#[test]
fn type_node_out_of_range_is_rejected_on_decode() {
    let graph = wire::SchemaGraph {
        type_nodes: vec![],
        defs: vec![],
        root: 0,
    };
    let err = decode_graph(&graph).expect_err("should fail");
    assert!(matches!(err, DecodeError::TypeNodeIndexOutOfRange(0)));
}

#[test]
fn value_node_out_of_range_is_rejected_on_decode() {
    let tree = wire::SchemaValueTree {
        value_nodes: vec![],
        root: 0,
    };
    let err = decode_value(&tree).expect_err("should fail");
    assert!(matches!(err, DecodeError::ValueNodeIndexOutOfRange(0)));
}

#[test]
fn def_index_out_of_range_is_rejected_on_decode() {
    let graph = wire::SchemaGraph {
        type_nodes: vec![wire::SchemaTypeNode {
            body: wire::SchemaTypeBody::RefType(99),
            metadata: empty_metadata(),
        }],
        defs: vec![],
        root: 0,
    };
    let err = decode_graph(&graph).expect_err("should fail");
    assert!(matches!(err, DecodeError::DefIndexOutOfRange(99)));
}

#[test]
fn invalid_datetime_is_rejected_on_decode() {
    let tree = wire::SchemaValueTree {
        value_nodes: vec![wire::SchemaValueNode::DatetimeValue(wire::Datetime {
            seconds: i64::MAX,
            nanoseconds: 999_999_999,
        })],
        root: 0,
    };
    let err = decode_value(&tree).expect_err("should fail");
    assert!(matches!(err, DecodeError::InvalidDatetime { .. }));
}

#[test]
fn empty_typed_schema_value_round_trips() {
    // A minimal smoke check: an anonymous `Bool` paired with `Bool(false)`.
    let typed = TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::bool()),
        golem_common::schema::schema_value::SchemaValue::Bool(false),
    );
    let wire = encode_typed(&typed).expect("encode");
    let back = decode_typed(&wire).expect("decode");
    assert_eq!(typed.graph(), back.graph());
    assert_eq!(typed.value(), back.value());
}

fn empty_metadata() -> wire::MetadataEnvelope {
    wire::MetadataEnvelope {
        doc: None,
        aliases: Vec::new(),
        examples: Vec::new(),
        deprecated: None,
        role: None,
    }
}

// ---------- quota-token handle boundary ----------

fn sample_snapshot() -> QuotaTokenValuePayload {
    QuotaTokenValuePayload {
        environment_id: EnvironmentId::new(uuid::Uuid::from_u64_pair(1, 2)),
        resource_name: "gpu-tokens".to_string(),
        expected_use: 1000,
        last_credit: -5,
        last_credit_at: JiffTimestamp::new(1_700_000_000, 0).unwrap(),
        transfer_id: Some(uuid::Uuid::from_u128(17)),
    }
}

fn sample_secret_snapshot() -> SecretValuePayload {
    SecretValuePayload {
        secret_id: uuid::Uuid::from_u64_pair(3, 4),
        environment_id: uuid::Uuid::from_u128(5).into(),
        owner: golem_schema::schema::schema_value::SecretOwner::Environment,
        config_key: Some(vec!["db".to_string(), "password".to_string()]),
        resolved_at: JiffTimestamp::new(1_700_000_010, 0).unwrap(),
        category: Some("api-key".to_string()),
    }
}

fn sample_permission_card_snapshot() -> PermissionCardValuePayload {
    PermissionCardValuePayload {
        card_id: uuid::Uuid::from_u64_pair(5, 6),
        parent_ids: vec![uuid::Uuid::from_u64_pair(1, 2)],
        expires_at: None,
        polymorphic: false,
    }
}

/// A minimal [`QuotaTokenResolver`] backed by a real [`ResourceTable`], storing
/// the trusted snapshot as the boxed payload of each handle. Mirrors what the
/// executor does, without any of the live-lease machinery.
struct TableResolver {
    table: ResourceTable,
    /// Number of live handles currently held in the table (pushes minus deletes).
    live: i64,
    /// Number of `handle_from_snapshot` calls so far.
    created: usize,
    /// Number of `snapshot_handle` calls so far (handles lifted into a trusted
    /// snapshot, as opposed to merely dropped).
    snapshotted: usize,
    /// If set, `handle_from_snapshot` fails once this many handles have already
    /// been created, simulating a mid-encode resolver failure.
    fail_create_after: Option<usize>,
}

impl TableResolver {
    fn new() -> Self {
        Self {
            table: ResourceTable::new(),
            live: 0,
            created: 0,
            snapshotted: 0,
            fail_create_after: None,
        }
    }

    fn failing_after(n: usize) -> Self {
        Self {
            fail_create_after: Some(n),
            ..Self::new()
        }
    }

    fn secret_handle(&mut self) -> Resource<SecretHandleRep> {
        let handle = self
            .table
            .push(SecretHandleRep::new(sample_secret_snapshot()))
            .unwrap();
        self.live += 1;
        handle
    }

    fn permission_card_handle(&mut self) -> Resource<PermissionCardHandleRep> {
        let handle = self
            .table
            .push(PermissionCardHandleRep::new(
                sample_permission_card_snapshot(),
            ))
            .unwrap();
        self.live += 1;
        handle
    }
}

impl QuotaTokenResolver for TableResolver {
    type Error = anyhow::Error;

    fn snapshot_handle(
        &mut self,
        handle: Resource<QuotaTokenHandleRep>,
    ) -> Result<QuotaTokenValuePayload, Self::Error> {
        let rep = self.table.delete(handle)?;
        self.live -= 1;
        self.snapshotted += 1;
        rep.downcast_ref::<QuotaTokenValuePayload>()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("handle payload was not a snapshot"))
    }

    fn handle_from_snapshot(
        &mut self,
        snapshot: &QuotaTokenValuePayload,
    ) -> Result<Resource<QuotaTokenHandleRep>, Self::Error> {
        if let Some(limit) = self.fail_create_after
            && self.created >= limit
        {
            return Err(anyhow::anyhow!("resolver refused to create handle"));
        }
        let handle = self
            .table
            .push(QuotaTokenHandleRep::new(snapshot.clone()))?;
        self.created += 1;
        self.live += 1;
        Ok(handle)
    }

    fn drop_handle(&mut self, handle: Resource<QuotaTokenHandleRep>) {
        if self.table.delete(handle).is_ok() {
            self.live -= 1;
        }
    }
}

impl SecretResolver for TableResolver {
    type Error = anyhow::Error;

    fn snapshot_secret_handle(
        &mut self,
        handle: Resource<SecretHandleRep>,
    ) -> Result<SecretValuePayload, Self::Error> {
        let rep = self.table.delete(handle)?;
        self.live -= 1;
        rep.downcast_ref::<SecretValuePayload>()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("secret handle payload was not a snapshot"))
    }

    fn secret_handle_from_snapshot(
        &mut self,
        snapshot: &SecretValuePayload,
    ) -> Result<Resource<SecretHandleRep>, Self::Error> {
        let handle = self.table.push(SecretHandleRep::new(snapshot.clone()))?;
        self.live += 1;
        Ok(handle)
    }

    fn drop_secret_handle(&mut self, handle: Resource<SecretHandleRep>) {
        if self.table.delete(handle).is_ok() {
            self.live -= 1;
        }
    }
}

impl SchemaValueStreamResolver for TableResolver {
    type Error = anyhow::Error;

    fn handle_from_stream(
        &mut self,
        stream: SchemaValueStream,
    ) -> Result<Resource<SchemaValueStreamHandleRep>, Self::Error> {
        let handle = self.table.push(SchemaValueStreamHandleRep::new(stream))?;
        self.live += 1;
        Ok(handle)
    }

    fn stream_from_handle(
        &mut self,
        handle: Resource<SchemaValueStreamHandleRep>,
    ) -> Result<SchemaValueStream, Self::Error> {
        let stream = self.table.delete(handle)?.into_stream();
        self.live -= 1;
        Ok(stream)
    }

    fn drop_stream_handle(&mut self, handle: Resource<SchemaValueStreamHandleRep>) {
        if self.table.delete(handle).is_ok() {
            self.live -= 1;
        }
    }
}

impl PermissionCardResolver for TableResolver {
    type Error = anyhow::Error;

    fn snapshot_permission_card_handle(
        &mut self,
        handle: Resource<PermissionCardHandleRep>,
    ) -> Result<PermissionCardValuePayload, Self::Error> {
        let rep = self.table.delete(handle)?;
        self.live -= 1;
        self.snapshotted += 1;
        rep.downcast_ref::<PermissionCardValuePayload>()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("handle payload was not a permission-card snapshot"))
    }

    fn permission_card_handle_from_snapshot(
        &mut self,
        snapshot: &PermissionCardValuePayload,
    ) -> Result<Resource<PermissionCardHandleRep>, Self::Error> {
        if let Some(limit) = self.fail_create_after
            && self.created >= limit
        {
            return Err(anyhow::anyhow!("resolver refused to create handle"));
        }
        let handle = self
            .table
            .push(PermissionCardHandleRep::new(snapshot.clone()))?;
        self.created += 1;
        self.live += 1;
        Ok(handle)
    }

    fn drop_permission_card_handle(&mut self, handle: Resource<PermissionCardHandleRep>) {
        if self.table.delete(handle).is_ok() {
            self.live -= 1;
        }
    }
}

#[test]
fn quota_token_round_trips_through_resolver() {
    let value = SchemaValue::QuotaToken(sample_snapshot());
    let mut resolver = TableResolver::new();
    let wire = encode_value_with(&value, &mut resolver).expect("encode_with");
    let back = decode_value_with(wire, &mut resolver).expect("decode_with");
    assert_eq!(value, back);
    // The lowered handle was consumed by decoding; nothing leaks.
    assert_eq!(resolver.live, 0);
}

#[test]
fn secret_round_trips_through_resolver() {
    let value = SchemaValue::Secret(sample_secret_snapshot());
    let mut resolver = TableResolver::new();
    let wire = encode_value_with(&value, &mut resolver).expect("encode_with");
    let back = decode_value_with(wire, &mut resolver).expect("decode_with");
    assert_eq!(value, back);
    assert_eq!(resolver.live, 0);
}

#[test]
fn stream_decodes_through_the_standard_resolver_path() {
    let stream = SchemaValueStream::from_host_endpoint(42_u32);
    let mut resolver = TableResolver::new();
    let handle = resolver.handle_from_stream(stream).unwrap();
    let tree = wire::SchemaValueTree {
        value_nodes: vec![wire::SchemaValueNode::StreamValue(handle)],
        root: 0,
    };

    let decoded = decode_value_with(tree, &mut resolver).expect("decode stream");
    let SchemaValue::Stream(decoded) = decoded else {
        panic!("expected stream value");
    };

    assert_eq!(decoded.take_host_endpoint::<u32>().unwrap(), 42);
    assert_eq!(resolver.live, 0);
}

#[test]
fn permission_card_round_trips_through_resolver() {
    let value = SchemaValue::PermissionCard(sample_permission_card_snapshot());
    let mut resolver = TableResolver::new();
    let wire = encode_value_with(&value, &mut resolver).expect("encode_with");
    let back = decode_value_with(wire, &mut resolver).expect("decode_with");
    assert_eq!(value, back);
    assert_eq!(resolver.live, 0);
}

#[test]
fn stream_and_permission_card_round_trip_together_through_stream_aware_resolver() {
    let permission_card = sample_permission_card_snapshot();
    let value = SchemaValue::Record {
        fields: vec![
            SchemaValue::PermissionCard(permission_card.clone()),
            SchemaValue::List {
                elements: vec![SchemaValue::Stream(SchemaValueStream::from_host_endpoint(
                    42_u32,
                ))],
            },
        ],
    };
    let mut resolver = TableResolver::new();

    let wire = encode_value_with_streams(&value, &mut resolver).expect("stream-aware encode");
    let back = decode_value_with(wire, &mut resolver).expect("stream-aware decode");
    let SchemaValue::Record { fields } = back else {
        panic!("expected record value");
    };
    assert_eq!(fields[0], SchemaValue::PermissionCard(permission_card));
    let SchemaValue::List { elements } = &fields[1] else {
        panic!("expected nested stream list");
    };
    let SchemaValue::Stream(stream) = &elements[0] else {
        panic!("expected nested stream value");
    };
    assert_eq!(stream.take_host_endpoint::<u32>().unwrap(), 42);
    assert_eq!(resolver.live, 0);
}

#[test]
fn nested_permission_card_round_trips_through_resolver() {
    let value = SchemaValue::Record {
        fields: vec![
            SchemaValue::U32(7),
            SchemaValue::List {
                elements: vec![
                    SchemaValue::PermissionCard(sample_permission_card_snapshot()),
                    SchemaValue::PermissionCard(PermissionCardValuePayload {
                        card_id: uuid::Uuid::from_u64_pair(9, 10),
                        parent_ids: vec![],
                        expires_at: Some(JiffTimestamp::new(1_700_000_020, 0).unwrap()),
                        polymorphic: true,
                    }),
                ],
            },
        ],
    };
    let mut resolver = TableResolver::new();
    let wire = encode_value_with(&value, &mut resolver).expect("encode_with");
    let back = decode_value_with(wire, &mut resolver).expect("decode_with");
    assert_eq!(value, back);
    assert_eq!(resolver.live, 0);
}

#[test]
fn pure_encode_rejects_permission_card() {
    let value = SchemaValue::PermissionCard(sample_permission_card_snapshot());
    assert!(matches!(
        encode_value(&value),
        Err(EncodeError::PermissionCardNotTransportable)
    ));
}

#[test]
fn pure_decode_rejects_permission_card_handle() {
    let mut resolver = TableResolver::new();
    let wire = encode_value_with(
        &SchemaValue::PermissionCard(sample_permission_card_snapshot()),
        &mut resolver,
    )
    .unwrap();
    let err = decode_value(&wire).expect_err("pure decode must reject handles");
    assert!(matches!(err, DecodeError::PermissionCardRequiresResolver));
}

#[test]
fn reject_decoder_drops_permission_card_handle_and_rejects() {
    let mut resolver = TableResolver::new();
    let handle = resolver
        .permission_card_handle_from_snapshot(&sample_permission_card_snapshot())
        .unwrap();
    let tree = wire::SchemaValueTree {
        value_nodes: vec![wire::SchemaValueNode::PermissionCardHandle(handle)],
        root: 0,
    };
    let err = decode_value_rejecting_quota_with(tree, &mut resolver)
        .expect_err("permission-card handle must be rejected at a reject-only boundary");
    assert!(matches!(err, DecodeError::PermissionCardNotPermitted(0)));
    assert_eq!(resolver.live, 0);
}

#[test]
fn encode_cleans_up_permission_card_handles_when_resolver_fails_midway() {
    let value = SchemaValue::Record {
        fields: vec![
            SchemaValue::PermissionCard(sample_permission_card_snapshot()),
            SchemaValue::PermissionCard(PermissionCardValuePayload {
                card_id: uuid::Uuid::from_u64_pair(9, 10),
                ..sample_permission_card_snapshot()
            }),
        ],
    };
    let mut resolver = TableResolver::failing_after(1);
    let err = encode_value_with(&value, &mut resolver).expect_err("encode must fail");
    assert!(matches!(err, EncodeError::PermissionCardResolver(_)));
    assert_eq!(resolver.live, 0);
}

#[test]
fn nested_quota_token_round_trips_through_resolver() {
    let value = SchemaValue::Record {
        fields: vec![
            SchemaValue::U32(7),
            SchemaValue::List {
                elements: vec![
                    SchemaValue::QuotaToken(sample_snapshot()),
                    SchemaValue::QuotaToken(QuotaTokenValuePayload {
                        resource_name: "other".to_string(),
                        ..sample_snapshot()
                    }),
                ],
            },
        ],
    };
    let mut resolver = TableResolver::new();
    let wire = encode_value_with(&value, &mut resolver).expect("encode_with");
    let back = decode_value_with(wire, &mut resolver).expect("decode_with");
    assert_eq!(value, back);
    assert_eq!(resolver.live, 0);
}

#[test]
fn pure_encode_rejects_quota_token() {
    let value = SchemaValue::QuotaToken(sample_snapshot());
    assert!(matches!(
        encode_value(&value),
        Err(EncodeError::QuotaTokenNotTransportable)
    ));
}

#[test]
fn pure_decode_rejects_quota_handle() {
    let mut resolver = TableResolver::new();
    let wire =
        encode_value_with(&SchemaValue::QuotaToken(sample_snapshot()), &mut resolver).unwrap();
    let err = decode_value(&wire).expect_err("pure decode must reject handles");
    assert!(matches!(err, DecodeError::QuotaTokenRequiresResolver));
}

#[test]
fn pure_decode_rejects_unreferenced_secret_handle() {
    let mut resolver = TableResolver::new();
    let secret = resolver.secret_handle();
    let tree = wire::SchemaValueTree {
        value_nodes: vec![
            wire::SchemaValueNode::SecretValue(secret),
            wire::SchemaValueNode::BoolValue(false),
        ],
        root: 1,
    };

    let err = decode_value(&tree).expect_err("pure decode must reject secret transport");
    assert!(matches!(err, DecodeError::SecretRequiresResolver));
}

#[test]
fn pure_decode_rejects_unreferenced_permission_card_handle() {
    let mut resolver = TableResolver::new();
    let card = resolver.permission_card_handle();
    let tree = wire::SchemaValueTree {
        value_nodes: vec![
            wire::SchemaValueNode::PermissionCardHandle(card),
            wire::SchemaValueNode::BoolValue(false),
        ],
        root: 1,
    };

    let err = decode_value(&tree).expect_err("pure decode must reject permission-card transport");
    assert!(matches!(err, DecodeError::PermissionCardRequiresResolver));
}

#[test]
fn aliased_quota_handle_is_rejected() {
    let mut resolver = TableResolver::new();
    let handle = resolver.handle_from_snapshot(&sample_snapshot()).unwrap();
    // A malformed tree where a tuple references the same handle node twice.
    let tree = wire::SchemaValueTree {
        value_nodes: vec![
            wire::SchemaValueNode::QuotaTokenHandle(handle),
            wire::SchemaValueNode::TupleValue(vec![0, 0]),
        ],
        root: 1,
    };
    let err = decode_value_with(tree, &mut resolver).expect_err("aliasing must be rejected");
    assert!(matches!(err, DecodeError::AliasedValueNode(0)));
    // The single handle was consumed exactly once; nothing leaks.
    assert_eq!(resolver.live, 0);
}

#[test]
fn unreferenced_quota_handle_is_dropped_and_rejected() {
    let mut resolver = TableResolver::new();
    let handle = resolver.handle_from_snapshot(&sample_snapshot()).unwrap();
    // A tree whose root is a plain value, with an extra owned handle node that
    // is never reachable from the root.
    let tree = wire::SchemaValueTree {
        value_nodes: vec![
            wire::SchemaValueNode::QuotaTokenHandle(handle),
            wire::SchemaValueNode::U32Value(1),
        ],
        root: 1,
    };
    let err =
        decode_value_with(tree, &mut resolver).expect_err("unreferenced handle must be rejected");
    assert!(matches!(err, DecodeError::UnconsumedQuotaTokenHandle(0)));
    // The unreachable handle was dropped, not leaked.
    assert_eq!(resolver.live, 0);
}

#[test]
fn decode_does_not_snapshot_quota_handle_when_a_later_node_is_invalid() {
    // Atomicity regression: a tree `tuple([quota-token-handle, invalid-datetime])`
    // must be rejected for the invalid datetime *without* snapshotting (and thus
    // consuming) the quota token first. The handle is instead released cleanly
    // via `drop_handle`, so it neither leaks nor is silently turned into a
    // discarded snapshot.
    let mut resolver = TableResolver::new();
    let handle = resolver.handle_from_snapshot(&sample_snapshot()).unwrap();
    let tree = wire::SchemaValueTree {
        value_nodes: vec![
            wire::SchemaValueNode::QuotaTokenHandle(handle),
            wire::SchemaValueNode::DatetimeValue(wire::Datetime {
                seconds: i64::MAX,
                nanoseconds: 999_999_999,
            }),
            wire::SchemaValueNode::TupleValue(vec![0, 1]),
        ],
        root: 2,
    };
    let err = decode_value_with(tree, &mut resolver)
        .expect_err("an invalid sibling must reject the whole tree");
    assert!(matches!(err, DecodeError::InvalidDatetime { .. }));
    // The token was never lifted into a snapshot, only dropped, and nothing
    // leaks from the table.
    assert_eq!(resolver.snapshotted, 0);
    assert_eq!(resolver.live, 0);
}

#[test]
fn encode_cleans_up_handles_when_resolver_fails_midway() {
    // A record with two quota tokens; the resolver succeeds on the first and
    // fails on the second.
    let value = SchemaValue::Record {
        fields: vec![
            SchemaValue::QuotaToken(sample_snapshot()),
            SchemaValue::QuotaToken(QuotaTokenValuePayload {
                resource_name: "other".to_string(),
                ..sample_snapshot()
            }),
        ],
    };
    let mut resolver = TableResolver::failing_after(1);
    let err = encode_value_with(&value, &mut resolver).expect_err("encode must fail");
    assert!(matches!(err, EncodeError::QuotaResolver(_)));
    // The first handle was already minted; it must be dropped, not leaked.
    assert_eq!(resolver.live, 0);
}

#[test]
fn reject_decoder_drops_root_handle_and_rejects() {
    let mut resolver = TableResolver::new();
    let handle = resolver.handle_from_snapshot(&sample_snapshot()).unwrap();
    let tree = wire::SchemaValueTree {
        value_nodes: vec![wire::SchemaValueNode::QuotaTokenHandle(handle)],
        root: 0,
    };
    let err = decode_value_rejecting_quota_with(tree, &mut resolver)
        .expect_err("quota handle must be rejected at a reject-only boundary");
    assert!(matches!(err, DecodeError::QuotaTokenNotPermitted(0)));
    // The handle was deleted from the table, not leaked.
    assert_eq!(resolver.live, 0);
}

#[test]
fn reject_decoder_drops_unreferenced_handle() {
    let mut resolver = TableResolver::new();
    let handle = resolver.handle_from_snapshot(&sample_snapshot()).unwrap();
    // Root is a plain value; an extra owned handle node is never referenced.
    let tree = wire::SchemaValueTree {
        value_nodes: vec![
            wire::SchemaValueNode::QuotaTokenHandle(handle),
            wire::SchemaValueNode::U32Value(1),
        ],
        root: 1,
    };
    let err = decode_value_rejecting_quota_with(tree, &mut resolver)
        .expect_err("an unreferenced handle must still be rejected");
    assert!(matches!(err, DecodeError::QuotaTokenNotPermitted(0)));
    assert_eq!(resolver.live, 0);
}

#[test]
fn reject_decoder_passes_through_handle_free_value() {
    let mut resolver = TableResolver::new();
    let value = SchemaValue::Record {
        fields: vec![SchemaValue::U32(7), SchemaValue::String("ok".to_string())],
    };
    let wire = encode_value(&value).expect("encode");
    let back = decode_value_rejecting_quota_with(wire, &mut resolver).expect("decode");
    assert_eq!(value, back);
    assert_eq!(resolver.live, 0);
}

#[test]
fn typed_reject_decoder_drains_handle_and_rejects() {
    let mut resolver = TableResolver::new();
    // A valid graph (anonymous bool) paired with a value tree that smuggles in
    // an owned quota handle.
    let valid = encode_typed(&TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::bool()),
        SchemaValue::Bool(false),
    ))
    .expect("encode valid typed");
    let handle = resolver.handle_from_snapshot(&sample_snapshot()).unwrap();
    let typed = wire::TypedSchemaValue {
        graph: valid.graph,
        value: wire::SchemaValueTree {
            value_nodes: vec![wire::SchemaValueNode::QuotaTokenHandle(handle)],
            root: 0,
        },
    };
    let err = decode_typed_rejecting_quota_with(typed, &mut resolver)
        .expect_err("typed reject decoder must reject quota handles");
    assert!(matches!(err, DecodeError::QuotaTokenNotPermitted(0)));
    assert_eq!(resolver.live, 0);
}

#[test]
fn typed_reject_decoder_drains_handle_before_decoding_invalid_graph() {
    let mut resolver = TableResolver::new();
    let handle = resolver.handle_from_snapshot(&sample_snapshot()).unwrap();
    // An invalid graph (root references a missing type node) combined with a
    // quota handle in the value. The value must be drained first, so the handle
    // is deleted from the table even though the graph would otherwise error.
    let typed = wire::TypedSchemaValue {
        graph: wire::SchemaGraph {
            type_nodes: vec![],
            defs: vec![],
            root: 0,
        },
        value: wire::SchemaValueTree {
            value_nodes: vec![wire::SchemaValueNode::QuotaTokenHandle(handle)],
            root: 0,
        },
    };
    let err = decode_typed_rejecting_quota_with(typed, &mut resolver)
        .expect_err("must reject before reaching the invalid graph");
    assert!(matches!(err, DecodeError::QuotaTokenNotPermitted(0)));
    assert_eq!(resolver.live, 0);
}

#[test]
fn tool_wit_uses_directional_started_stream_contract() {
    let workspace_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("golem-component-host is a workspace member");
    let tool_wit = workspace_root.join("wit/deps/golem-tool");
    let common = std::fs::read_to_string(tool_wit.join("common.wit"))
        .expect("failed to read canonical tool common WIT");
    let host = std::fs::read_to_string(tool_wit.join("host.wit"))
        .expect("failed to read canonical tool host WIT");
    let guest = std::fs::read_to_string(tool_wit.join("guest.wit"))
        .expect("failed to read canonical tool guest WIT");
    let streams = std::fs::read_to_string(tool_wit.join("streams.wit"))
        .expect("failed to read canonical tool streams WIT");
    let core =
        std::fs::read_to_string(workspace_root.join("wit/deps/golem-core-v2/golem-core-v2.wit"))
            .expect("failed to read canonical core WIT");
    let rpc_error = core
        .split_once("variant rpc-error {")
        .and_then(|(_, rest)| rest.split_once("\n    }").map(|(body, _)| body))
        .expect("core WIT must define rpc-error");

    assert!(common.contains(
        "record invocation-result {\n    %result: option<typed-schema-value>,\n    stdout:  option<stream<u8>>,\n    stderr:  option<stream<u8>>,\n  }"
    ));

    for required in [
        "type byte-stream-item = result<list<u8>, byte-stream-failure>;",
        "resource tool-output-writer {",
        "write: async func(bytes: list<u8>) -> result<_, stream-write-error>;",
        "finish: async func() -> result<_, stream-write-error>;",
        "fail: async func(reason: byte-stream-failure) -> result<_, stream-write-error>;",
    ] {
        assert!(
            streams.contains(required),
            "missing streams WIT contract: {required}"
        );
    }

    for required in [
        "use golem:core/types@2.0.0.{typed-schema-value, component-id, rpc-error};",
        "use streams.{byte-stream-failure, byte-stream-item, byte-stream-close-cause, stream-write-error};",
        "create-stdin: async func() -> tuple<\n    own<tool-stdin-writer>,\n    own<tool-stdin>,\n    own<tool-stdin-closed>\n  >;",
        "create-output: async func() -> tuple<own<tool-output>, stream<byte-stream-item>>;",
        "write: async func(bytes: list<u8>) -> result<_, stream-write-error>;",
        "invoke-and-await: async func(",
        "stdin:        option<own<tool-stdin>>",
        "stdout:       option<own<tool-output>>",
        "stderr:       option<own<tool-output>>",
        "trigger: async func(",
        "schedule: async func(",
        "use golem:agent/host@2.0.0.{invocation};",
        ") -> result<invocation, rpc-error>;",
    ] {
        assert!(
            host.contains(required),
            "missing host WIT contract: {required}"
        );
    }
    assert!(rpc_error.contains("cancelled(string)"));
    assert!(rpc_error.contains("resource-exhausted(string)"));
    assert!(!host.contains("option<stream<u8>>"));

    for required in [
        "use streams.{byte-stream-item, tool-output-writer};",
        "stdin:        option<stream<byte-stream-item>>",
        "stdout:       option<own<tool-output-writer>>",
        "stderr:       option<own<tool-output-writer>>",
    ] {
        assert!(
            guest.contains(required),
            "missing guest WIT contract: {required}"
        );
    }
}

#[test]
fn secrets_interfaces_are_imported_by_host_and_sdk_worlds() {
    let workspace_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("golem-component-host is a workspace member");
    let world_files = [
        "wit/host.wit",
        "sdks/rust/golem-rust/wit/golem-rust.wit",
        "sdks/ts/wit/main.wit",
        "sdks/scala/wit/main.wit",
        "sdks/moonbit/golem_sdk/wit/main.wit",
        "sdks/effect/wit/main.wit",
        "sdks/go/golem/wit/main.wit",
    ];

    let missing_types = world_files
        .iter()
        .filter(|path| {
            let contents = std::fs::read_to_string(workspace_root.join(path))
                .unwrap_or_else(|err| panic!("failed to read {path}: {err}"));
            !contents.contains("import golem:secrets/types@0.1.0;")
        })
        .copied()
        .collect::<Vec<_>>();
    let missing_reveal = world_files
        .iter()
        .filter(|path| {
            let contents = std::fs::read_to_string(workspace_root.join(path))
                .unwrap_or_else(|err| panic!("failed to read {path}: {err}"));
            !contents.contains("import golem:secrets/reveal@0.1.0;")
        })
        .copied()
        .collect::<Vec<_>>();
    let missing_verify_mac = world_files
        .iter()
        .filter(|path| {
            let contents = std::fs::read_to_string(workspace_root.join(path))
                .unwrap_or_else(|err| panic!("failed to read {path}: {err}"));
            !contents.contains("import golem:secrets/verify-mac@0.1.0;")
        })
        .copied()
        .collect::<Vec<_>>();
    // `golem:secrets/create@0.1.0` is not implemented; the interface must not be
    // imported by any host/SDK world (it is removed from the WIT deps entirely).
    let imported_create = world_files
        .iter()
        .filter(|path| {
            let contents = std::fs::read_to_string(workspace_root.join(path))
                .unwrap_or_else(|err| panic!("failed to read {path}: {err}"));
            contents.contains("golem:secrets/create")
        })
        .copied()
        .collect::<Vec<_>>();

    assert!(
        missing_types.is_empty(),
        "golem:secrets/types@0.1.0 is missing from these host/SDK worlds: {missing_types:?}"
    );
    assert!(
        missing_reveal.is_empty(),
        "golem:secrets/reveal@0.1.0 is missing from these host/SDK worlds: {missing_reveal:?}"
    );
    assert!(
        missing_verify_mac.is_empty(),
        "golem:secrets/verify-mac@0.1.0 is missing from these host/SDK worlds: {missing_verify_mac:?}"
    );
    assert!(
        imported_create.is_empty(),
        "golem:secrets/create is not implemented and must not be referenced by these host/SDK worlds: {imported_create:?}"
    );
}

#[test]
fn agent_error_reject_decoder_drains_secret_handle() {
    let mut resolver = TableResolver::new();
    let valid = encode_typed(&TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::bool()),
        SchemaValue::Bool(false),
    ))
    .expect("encode valid typed");
    let secret = resolver.secret_handle();
    let wire_err = wire::AgentError::CustomError(wire::TypedSchemaValue {
        graph: valid.graph,
        value: wire::SchemaValueTree {
            value_nodes: vec![wire::SchemaValueNode::SecretValue(secret)],
            root: 0,
        },
    });

    let err = crate::agent::decode_agent_error_rejecting_quota_with(wire_err, &mut resolver)
        .expect_err("custom errors must not carry secret handles");
    assert!(err.to_string().contains("secret"));
    assert_eq!(
        resolver.live, 0,
        "secret handle was rejected but not drained"
    );
}

fn every_part_kind() -> Vec<golem_schema::schema::multimodal::StandardPart> {
    use golem_schema::schema::multimodal::{BinaryPartContent, PartAnnotations, StandardPart};

    let annotations = |n: u8| PartAnnotations {
        media_type: Some(format!("type/{n}")),
        filename: Some(format!("file-{n}")),
        metadata: Some(vec![
            (
                format!("z{n}"),
                format!(r#"{{"n":{n},"list":[true,null]}}"#),
            ),
            ("a".to_string(), "\"first-inserted-last\"".to_string()),
        ]),
    };
    vec![
        StandardPart::Text {
            text: "hello".into(),
            annotations: annotations(1),
        },
        StandardPart::Binary {
            content: BinaryPartContent::Inline(vec![0, 1, 2, 255]),
            annotations: annotations(2),
        },
        StandardPart::Binary {
            content: BinaryPartContent::Url("https://example.com/a.pdf".into()),
            annotations: annotations(3),
        },
        StandardPart::Data {
            data: r#"{"b":[1,null,{"x":"y"}],"a":1.5}"#.into(),
            annotations: annotations(4),
        },
        // Absent annotations stay absent, and an empty metadata map stays present.
        StandardPart::Text {
            text: "".into(),
            annotations: PartAnnotations::default(),
        },
        StandardPart::Data {
            data: "null".into(),
            annotations: PartAnnotations {
                metadata: Some(vec![]),
                ..Default::default()
            },
        },
    ]
}

/// A value round-trips unchanged through WIT, the binary codec and canonical
/// JSON, and validates against its schema.
fn assert_round_trips(typed: TypedSchemaValue) {
    use golem_common::schema::render::{from_json_value, to_json_value};
    use golem_common::schema::validation::validate_value;

    let graph = typed.graph().clone();
    validate_value(&graph, &graph.root, typed.value()).expect("valid");

    let back = decode_typed(&encode_typed(&typed).expect("encode")).expect("decode");
    assert_eq!(back, typed);

    let bytes = desert_rust::serialize_to_byte_vec(&typed).expect("serialize");
    assert_eq!(
        desert_rust::deserialize::<TypedSchemaValue>(&bytes).unwrap(),
        typed
    );

    // Canonical JSON keeps every `json` value but not its text (object keys
    // come back sorted), so this leg compares the rendered JSON.
    let json = to_json_value(&graph, &graph.root, typed.value()).expect("to json");
    let from_json = from_json_value(&graph, &graph.root, &json).expect("from json");
    validate_value(&graph, &graph.root, &from_json).expect("valid after JSON");
    assert_eq!(
        to_json_value(&graph, &graph.root, &from_json).expect("to json again"),
        json
    );
}

#[test]
fn standard_multimodal_with_every_part_kind_round_trips() {
    use golem_schema::schema::multimodal::{
        standard_multimodal_from_value, standard_multimodal_schema_type, standard_multimodal_value,
    };

    let parts = every_part_kind();
    let value = standard_multimodal_value(&parts);
    assert_eq!(standard_multimodal_from_value(&value).unwrap(), parts);
    assert_round_trips(TypedSchemaValue::new(
        SchemaGraph::anonymous(standard_multimodal_schema_type()),
        value,
    ));
}

#[test]
fn task_updates_round_trip_with_independent_flags() {
    use golem_schema::schema::multimodal::{TaskUpdate, task_update_schema_type};

    let parts = every_part_kind();
    let mut updates = vec![TaskUpdate::Progress(parts.clone())];
    for (append, last) in [(false, false), (true, false), (false, true), (true, true)] {
        updates.push(TaskUpdate::Artifact {
            id: format!("artifact-{append}-{last}"),
            parts: parts.clone(),
            append,
            last,
        });
    }
    for update in updates {
        let value = update.to_schema_value();
        assert_eq!(TaskUpdate::from_schema_value(&value).unwrap(), update);
        assert_round_trips(TypedSchemaValue::new(
            SchemaGraph::anonymous(task_update_schema_type()),
            value,
        ));
    }
}

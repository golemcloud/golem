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

use golem_common::model::InvocationId;
use golem_common::model::caller::Caller;
use golem_common::model::card::EffectiveSurface;

#[test]
async fn pending_admission_preserves_queued_signal() {
    let pending = PendingReadOnlyInvocation::new();
    pending.publish(AdmissionSignal::Queued);
    pending.publish(AdmissionSignal::Failure(
        golem_service_base::error::worker_executor::WorkerExecutorError::runtime("later"),
    ));
    assert!(matches!(pending.admission().await, AdmissionSignal::Queued));
}

use super::*;
use golem_common::base_model::component_metadata::KnownExports;
use golem_common::model::agent::{
    AgentMode, AgentTypeName, CachePolicy, ReadOnlyConfig, Snapshotting,
};
use golem_common::model::component::ComponentRevision;
use golem_common::model::component_metadata::ComponentMetadata;
use golem_common::model::oplog::RawSnapshotData;
use golem_common::schema::UnionValuePayload;
use golem_common::schema::agent::{
    AgentConstructorSchema, AgentMethodSchema, AgentTypeSchema, InputSchema, OutputSchema,
};
use golem_common::schema::graph::SchemaGraph;
use golem_schema::Empty;
use std::collections::BTreeMap;
use test_r::test;
use uuid::Uuid;

fn rev(n: u64) -> ComponentRevision {
    ComponentRevision::new(n).unwrap()
}

#[test]
fn cache_observations_expire_when_execution_selects_another_revision_or_ran_alongside_a_writer() {
    let context = ReadOnlyContext {
        cfg: ReadOnlyConfig {
            cache_policy: CachePolicy::UntilWrite(Empty {}),
        },
        component_revision: rev(1),
        cache_key: None,
    };
    for (selected_revision, ran_alone) in [
        (Some(rev(1)), true),
        (Some(rev(1)), false),
        (Some(rev(2)), true),
        (None, true),
    ] {
        let entry = build_read_only_cache_entry(
            &context,
            AgentInvocationOutput {
                result: golem_common::model::AgentInvocationResult::AgentMethod {
                    output: SchemaValue::U32(37),
                },
                consumed_fuel: None,
                invocation_status: None,
                component_revision: selected_revision,
                agent_id: None,
                idempotency_key: None,
                oplog_index: None,
                agent_fingerprint: None,
                background_failure: None,
            },
            ran_alone,
        );
        assert_eq!(
            entry.is_expired(Instant::now()),
            selected_revision != Some(rev(1)) || !ran_alone
        );
    }
}

/// What a watched miss leads to, as the sequence of reports the Store makes while the caller
/// watches it: whether the caller may cache its result.
#[test]
fn a_miss_is_cacheable_only_when_it_ended_live_without_a_writer_alongside() {
    #[derive(Clone, Copy, Debug)]
    enum Report {
        Started { overlapped: bool },
        WriterStarted,
        Ended,
    }
    use Report::*;
    let cases: &[(&[Report], bool)] = &[
        // Started and ended with nothing alongside.
        (&[Started { overlapped: false }, Ended], true),
        // A writer or background work was alive at its start.
        (&[Started { overlapped: true }, Ended], false),
        // A writer started while it ran: its changes are not in the epoch until it records its
        // result.
        (
            &[Started { overlapped: false }, WriterStarted, Ended],
            false,
        ),
        // A writer that started before the miss is seen at the miss's start, not here.
        (&[WriterStarted, Started { overlapped: false }, Ended], true),
        // A writer that starts after the result was recorded does not change it.
        (&[Started { overlapped: false }, Ended, WriterStarted], true),
        // Not ended live: the result came from replay or the miss is still running.
        (&[Started { overlapped: false }], false),
        (&[], false),
        (&[Ended], false),
        // A start after a reconstruction keeps the overlap seen before it.
        (
            &[
                Started { overlapped: true },
                Started { overlapped: false },
                Ended,
            ],
            false,
        ),
        (
            &[
                Started { overlapped: false },
                Started { overlapped: false },
                Ended,
            ],
            true,
        ),
    ];
    for (reports, cacheable) in cases {
        let misses = Arc::new(ReadOnlyMisses::default());
        let id = InvocationId(Uuid::new_v4());
        let other = InvocationId(Uuid::new_v4());
        let watch = misses.watch(id);
        // Another watched miss that starts alongside overlaps nothing.
        let _other_watch = misses.watch(other);
        misses.started(&other, false);
        for report in *reports {
            match report {
                Started { overlapped } => misses.started(&id, *overlapped),
                WriterStarted => misses.writer_started(),
                Ended => misses.ended(&id),
            }
        }
        assert_eq!(watch.ran_alone(), *cacheable, "{reports:?}");
    }
}

#[test]
fn a_miss_window_lives_while_a_caller_watches_it() {
    let misses = Arc::new(ReadOnlyMisses::default());
    let id = InvocationId(Uuid::new_v4());
    let first = misses.watch(id);
    let second = misses.watch(id);
    misses.started(&id, false);
    drop(first);
    misses.ended(&id);
    assert!(second.ran_alone());
    drop(second);
    // A new watch of the same ID starts queued: nothing of the earlier window is left.
    let third = misses.watch(id);
    misses.ended(&id);
    assert!(!third.ran_alone());
}

fn read_only_method(name: &str, ro: Option<ReadOnlyConfig>) -> AgentMethodSchema {
    AgentMethodSchema {
        name: name.to_string(),
        description: String::new(),
        prompt_hint: None,
        input_schema: InputSchema::Parameters(vec![]),
        output_schema: OutputSchema::Unit,
        http_endpoint: vec![],
        read_only: ro,
    }
}

fn metadata_with_one_agent_type(
    agent_type: AgentTypeName,
    methods: Vec<AgentMethodSchema>,
) -> ComponentMetadata {
    let at = AgentTypeSchema {
        kind: golem_common::schema::agent::AgentTypeKind::Regular,
        type_name: agent_type,
        description: String::new(),
        source_language: String::new(),
        schema: SchemaGraph::empty(),
        constructor: AgentConstructorSchema {
            name: None,
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::Parameters(vec![]),
        },
        methods,
        dependencies: vec![],
        mode: AgentMode::Durable,
        serial: true,
        http_mount: None,
        snapshotting: Snapshotting::Disabled(Empty {}),
        config: vec![],
        a2a: None,
    };
    ComponentMetadata::from_parts(KnownExports::default(), vec![], vec![at], BTreeMap::new())
}

fn caller(seed: u128) -> Caller {
    let agent_id = crate::test_agent_id(&format!("agent-{seed}"));
    crate::test_callers::agent_caller(agent_id)
}

fn tuple(values: Vec<SchemaValue>) -> SchemaValue {
    SchemaValue::Record { fields: values }
}

fn multimodal(values: Vec<(&str, SchemaValue)>) -> SchemaValue {
    SchemaValue::List {
        elements: values
            .into_iter()
            .map(|(name, value)| {
                SchemaValue::Union(UnionValuePayload {
                    tag: name.to_string(),
                    body: Box::new(value),
                })
            })
            .collect(),
    }
}

struct HashOutput(blake3::Hasher);

impl desert_rust::BinaryOutput for HashOutput {
    fn write_u8(&mut self, value: u8) {
        self.0.update(&[value]);
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }
}

fn streamed_digest<T: desert_rust::BinarySerializer>(value: &T) -> [u8; 32] {
    let output = desert_rust::serialize(value, HashOutput(blake3::Hasher::new())).unwrap();
    *output.0.finalize().as_bytes()
}

#[test]
fn streamed_cache_digest_matches_materialized_bytes() {
    for value in [
        SchemaValue::U64(u64::MAX),
        SchemaValue::String("quotes: \"; nul: \0; unicode: árvíz".to_string()),
        multimodal(vec![
            ("a", SchemaValue::F64(-0.0)),
            ("b", SchemaValue::S64(i64::MIN)),
        ]),
        tuple(vec![SchemaValue::List {
            elements: (0..10_000)
                .map(|i| SchemaValue::U8((i % 251) as u8))
                .collect(),
        }]),
    ] {
        assert_eq!(
            streamed_digest(&value),
            digest_bytes(&canonicalize_schema_value(&value))
        );
    }
    for p in [Caller::anonymous(), caller(17), caller(23)] {
        assert_eq!(streamed_digest(&p), p.digest());
    }
}

#[test]
#[ignore]
fn profile_invocation_payload_passes() {
    use std::hint::black_box;
    use std::time::Instant;

    fn sample(mut f: impl FnMut(), iterations: u32) -> Vec<u128> {
        for _ in 0..10 {
            f();
        }
        let mut samples = Vec::new();
        for _ in 0..7 {
            let start = Instant::now();
            for _ in 0..iterations {
                f();
            }
            samples.push(start.elapsed().as_nanos() / u128::from(iterations));
        }
        samples.sort_unstable();
        samples
    }

    for size in [100, 10_000] {
        let value = tuple(vec![SchemaValue::List {
            elements: (0..size)
                .map(|i| SchemaValue::U8((i % 251) as u8))
                .collect(),
        }]);
        let shared = std::sync::Arc::new(value.clone());
        let proto: golem_schema::proto::golem::schema::SchemaValue =
            value.clone().try_into().unwrap();
        let bytes = canonicalize_schema_value(&value);
        println!(
            "size={size} serialized_bytes={} protobuf_bytes={}",
            bytes.len(),
            prost::Message::encoded_len(&proto)
        );
        for (label, samples) in [
            (
                "cache_vec_hash",
                sample(
                    || {
                        black_box(digest_bytes(&canonicalize_schema_value(black_box(&value))));
                    },
                    100,
                ),
            ),
            (
                "cache_stream_hash",
                sample(
                    || {
                        black_box(streamed_digest(black_box(&value)));
                    },
                    100,
                ),
            ),
            (
                "native_clone",
                sample(
                    || {
                        black_box(black_box(&value).clone());
                    },
                    100,
                ),
            ),
            (
                "shared_clone",
                sample(
                    || {
                        black_box(black_box(&shared).clone());
                    },
                    100,
                ),
            ),
            (
                "protobuf_clone_decode",
                sample(
                    || {
                        black_box(SchemaValue::try_from(black_box(&proto).clone()).unwrap());
                    },
                    100,
                ),
            ),
            (
                "protobuf_encoded_len",
                sample(
                    || {
                        black_box(prost::Message::encoded_len(black_box(&proto)));
                    },
                    100,
                ),
            ),
            (
                "output_clone_convert",
                sample(
                    || {
                        black_box(
                            golem_schema::proto::golem::schema::SchemaValue::try_from(
                                black_box(&value).clone(),
                            )
                            .unwrap(),
                        );
                    },
                    100,
                ),
            ),
        ] {
            println!("{label} ns median={} samples={samples:?}", samples[3]);
        }
    }
}

fn agent(number: u128) -> AgentId {
    AgentId(Uuid::from_u128(number))
}

fn method_key(
    method_name: &str,
    input: &SchemaValue,
    caller: &Caller,
    component_revision: ComponentRevision,
    epoch: u64,
) -> ReadOnlyCacheKey {
    ReadOnlyCacheKey {
        result: ResultCacheKey::method(
            agent(1),
            component_revision,
            method_name,
            input,
            RequestAuthority::system(),
            caller,
        ),
        epoch,
    }
}

#[test]
fn a_result_key_differs_by_target_authority_and_supplied_card() {
    let input = tuple(vec![SchemaValue::U32(1)]);
    let key = |agent_id, authority| {
        ResultCacheKey::method(
            agent_id,
            rev(1),
            "m",
            &input,
            authority,
            &Caller::anonymous(),
        )
    };
    let no_grants = EffectiveSurface::default().request_authority();
    let base = key(agent(1), RequestAuthority::system());

    assert_eq!(base, key(agent(1), RequestAuthority::system()));
    assert_ne!(base, key(agent(2), RequestAuthority::system()));
    assert_ne!(base, key(agent(1), no_grants));
    let with_card = |number| ResultCacheKey {
        attached_card: Some(CardId(Uuid::from_u128(number))),
        ..base.clone()
    };
    assert_ne!(base, with_card(1));
    assert_ne!(with_card(1), with_card(2));
}

#[test]
fn equal_inputs_produce_equal_keys() {
    let a = tuple(vec![SchemaValue::U32(1), SchemaValue::U32(2)]);
    let b = tuple(vec![SchemaValue::U32(1), SchemaValue::U32(2)]);
    let ka = method_key("m", &a, &Caller::anonymous(), rev(7), 3);
    let kb = method_key("m", &b, &Caller::anonymous(), rev(7), 3);
    assert_eq!(ka, kb);
}

#[test]
fn different_inputs_produce_different_keys() {
    let a = tuple(vec![SchemaValue::U32(1)]);
    let b = tuple(vec![SchemaValue::U32(2)]);
    let ka = method_key("m", &a, &Caller::anonymous(), rev(7), 3);
    let kb = method_key("m", &b, &Caller::anonymous(), rev(7), 3);
    assert_ne!(ka, kb);
}

#[test]
fn swapped_tuple_positions_produce_different_keys() {
    let a = tuple(vec![SchemaValue::U32(1), SchemaValue::U32(2)]);
    let b = tuple(vec![SchemaValue::U32(2), SchemaValue::U32(1)]);
    let ka = method_key("m", &a, &Caller::anonymous(), rev(7), 3);
    let kb = method_key("m", &b, &Caller::anonymous(), rev(7), 3);
    assert_ne!(ka, kb);
}

#[test]
fn multimodal_field_renames_produce_different_keys() {
    let a = multimodal(vec![("x", SchemaValue::U32(1))]);
    let b = multimodal(vec![("y", SchemaValue::U32(1))]);
    let ka = method_key("m", &a, &Caller::anonymous(), rev(7), 3);
    let kb = method_key("m", &b, &Caller::anonymous(), rev(7), 3);
    assert_ne!(ka, kb);
}

#[test]
fn epoch_in_key_changes_key_when_epoch_bumps() {
    let a = tuple(vec![SchemaValue::U32(1)]);
    let k1 = method_key("m", &a, &Caller::anonymous(), rev(1), 1);
    let k2 = method_key("m", &a, &Caller::anonymous(), rev(1), 2);
    assert_ne!(k1, k2);
}

#[test]
fn component_revision_in_key_changes_key_after_update() {
    let a = tuple(vec![SchemaValue::U32(1)]);
    let k1 = method_key("m", &a, &Caller::anonymous(), rev(1), 1);
    let k2 = method_key("m", &a, &Caller::anonymous(), rev(2), 1);
    assert_ne!(k1, k2);
}

#[test]
fn cache_key_always_includes_the_caller_digest() {
    // Two callers never share a key, even for a method that never reads the caller.
    let a = tuple(vec![SchemaValue::U32(1)]);
    let anonymous = method_key("m", &a, &Caller::anonymous(), rev(1), 1);
    let agent = method_key("m", &a, &caller(1), rev(1), 1);
    assert_ne!(anonymous, agent);
    assert_ne!(anonymous.result.caller_digest, agent.result.caller_digest);
    // The worker service's HTTP validators use the same digest of the caller.
    assert_eq!(agent.result.caller_digest, caller(1).digest());
    // The same caller gives the same key.
    assert_eq!(agent, method_key("m", &a, &caller(1), rev(1), 1));
}

#[test]
fn cache_key_distinguishes_callers_by_every_field() {
    use crate::test_callers::{sample_caller, user_principal};
    use golem_common::model::caller::{Claims, Principal, TokenProvenance, UserPrincipal};

    let a = tuple(vec![SchemaValue::U32(1)]);
    let key = |caller: &Caller| method_key("m", &a, caller, rev(1), 1);
    let base = sample_caller();
    let base_key = key(&base);

    // Claims, down to the whitespace.
    let Principal::User(user) = user_principal() else {
        unreachable!()
    };
    let mut other_claims = base.clone();
    other_claims.original = Principal::User(UserPrincipal {
        claims: Claims::from_json(user.claims.as_json().replace(',', ", ")).unwrap(),
        ..user
    });
    assert_ne!(base_key, key(&other_claims));

    // A token.
    let mut other_token = base.clone();
    other_token.tokens.push(TokenProvenance {
        id: Uuid::from_u128(99),
        maker: None,
    });
    assert_ne!(base_key, key(&other_token));

    // The immediate role.
    let mut other_immediate = base.clone();
    other_immediate.immediate = Principal::Anonymous;
    assert_ne!(base_key, key(&other_immediate));

    // Anonymous with and without a token.
    let mut anonymous_with_token = Caller::anonymous();
    anonymous_with_token.tokens.push(TokenProvenance {
        id: Uuid::from_u128(99),
        maker: None,
    });
    assert_ne!(key(&Caller::anonymous()), key(&anonymous_with_token));
}

#[test]
fn method_name_changes_the_key() {
    let a = tuple(vec![SchemaValue::U32(1)]);
    let k1 = method_key("foo", &a, &Caller::anonymous(), rev(1), 1);
    let k2 = method_key("bar", &a, &Caller::anonymous(), rev(1), 1);
    assert_ne!(k1, k2);
}

#[test]
fn classify_non_method_variants_are_mutating() {
    let m = AgentInvocation::ManualUpdate {
        idempotency_key: golem_common::model::InvocationId::new(),
        target_revision: ComponentRevision::new(2).unwrap(),
        requester: golem_common::model::caller::Caller::anonymous(),
        drain: Default::default(),
    };
    assert_eq!(
        classify_invocation(None, None, &m),
        InvocationEffect::Mutating
    );
}

#[test]
fn classify_load_snapshot_is_mutating() {
    let invocation = AgentInvocation::LoadSnapshot {
        idempotency_key: InvocationId(Uuid::from_u128(1)),
        caller: Caller::anonymous(),
        snapshot: RawSnapshotData {
            data: vec![1, 2, 3],
            mime_type: "application/octet-stream".to_string(),
        },
    };

    assert_eq!(
        classify_invocation(None, None, &invocation),
        InvocationEffect::Mutating
    );
}

// -----------------------------------------------------------------------
// resolve_read_only_method: lookup that gates read-only strictness in
// `Worker::invoke`. Verifies that the lookup returns the right method
// value (including its `read_only` config), discriminates between
// read-only and non-read-only methods, and handles unknown method /
// unknown agent-type inputs cleanly.
// -----------------------------------------------------------------------

#[test]
fn resolve_read_only_method_returns_method_with_read_only_config() {
    let agent_type = AgentTypeName("TestAgent".to_string());
    let cfg = ReadOnlyConfig {
        cache_policy: CachePolicy::UntilWrite(Empty {}),
    };
    let metadata = metadata_with_one_agent_type(
        agent_type.clone(),
        vec![
            read_only_method("get", Some(cfg.clone())),
            read_only_method("set", None),
        ],
    );

    let got = resolve_read_only_method(&metadata, &agent_type, "get").expect("get must resolve");
    assert_eq!(got.read_only, Some(cfg));
}

#[test]
fn resolve_read_only_method_returns_non_read_only_method_as_is() {
    let agent_type = AgentTypeName("TestAgent".to_string());
    let metadata =
        metadata_with_one_agent_type(agent_type.clone(), vec![read_only_method("set", None)]);

    let got = resolve_read_only_method(&metadata, &agent_type, "set").expect("set must resolve");
    assert!(
        got.read_only.is_none(),
        "non-read-only method must round-trip with read_only == None"
    );
}

#[test]
fn resolve_read_only_method_returns_none_for_unknown_method_name() {
    let agent_type = AgentTypeName("TestAgent".to_string());
    let metadata =
        metadata_with_one_agent_type(agent_type.clone(), vec![read_only_method("get", None)]);
    assert!(resolve_read_only_method(&metadata, &agent_type, "missing").is_none());
}

#[test]
fn resolve_read_only_method_returns_none_for_unknown_agent_type() {
    let agent_type = AgentTypeName("TestAgent".to_string());
    let metadata = metadata_with_one_agent_type(agent_type, vec![read_only_method("get", None)]);
    let wrong = AgentTypeName("OtherAgent".to_string());
    assert!(resolve_read_only_method(&metadata, &wrong, "get").is_none());
}

#[test]
fn classify_unknown_metadata_is_unknown_assume_mutating() {
    use golem_common::model::invocation_context::InvocationContextStack;
    use uuid::Uuid;

    let m = AgentInvocation::AgentMethod {
        ancestors: Default::default(),
        idempotency_key: InvocationId(Uuid::from_u128(2)),
        method_name: "m".into(),
        allow_streams: false,
        input: tuple(vec![]).try_into().unwrap(),
        invocation_context: InvocationContextStack::fresh(),
        caller: Caller::anonymous(),
        scope_card: None,
        authority: None,
    };
    assert_eq!(
        classify_invocation(None, None, &m),
        InvocationEffect::UnknownAssumeMutating
    );
}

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

use super::*;
use golem_common::model::oplog::payload::types::{
    SerializableHttpMethod, SerializableP3HttpClientSend,
};
use golem_common::model::retry_policy::{Predicate, PredicateValue, RetryPolicy};
use std::time::Duration;
use test_r::test;
use uuid::Uuid;

const BUDGET: u64 = 1 << 30;

/// Bytes that differ on every page and are not symmetric under XOR with the base.
fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed) ^ (i >> 12) as u8)
        .collect()
}

fn binding() -> ImageBinding {
    ImageBinding {
        format_version: FORMAT_VERSION,
        agent_id: crate::test_agent_id("image"),
        fingerprint: AgentFingerprint(Uuid::from_u128(7)),
        component_revision: ComponentRevision::INITIAL.next().unwrap(),
        wasm_hash: Hash::new(blake3::hash(b"component")),
    }
}

fn encode(instance: u32, index: u32, base: &[u8], current: &[u8]) -> MemoryDelta {
    MemoryDelta::encode(instance, index, base, current, None).unwrap()
}

/// Applies `delta` to `base` and gives the whole memory.
fn applied(delta: &MemoryDelta, base: &[u8]) -> Result<Vec<u8>, ImageMiss> {
    let mut memory = WrittenPages {
        byte_len: base.len(),
        pages: BTreeMap::new(),
    };
    delta.apply(base, &mut memory)?;
    Ok(whole(base, &memory))
}

/// The bytes of the memory that `written` writes on top of `base`.
fn whole(base: &[u8], written: &WrittenPages) -> Vec<u8> {
    (0..written.byte_len / PAGE)
        .flat_map(|page| match written.pages.get(&(page as u32)) {
            Some(bytes) => bytes.to_vec(),
            None => base.page(page).to_vec(),
        })
        .collect()
}

fn image(base: ImageBase, memories: Vec<MemoryDelta>) -> RuntimeImage {
    RuntimeImage {
        binding: binding(),
        links: u32::from(base != ImageBase::Full),
        open_entries_through: OplogIndex::NONE,
        open_entries: RuntimeImageOpenEntries::default(),
        base,
        stores: vec![StoreImage {
            memories,
            globals: vec![],
            tables: vec![],
            dropped_segments: vec![],
            gc_heap: None,
            handles: vec![],
            host_resources: vec![],
            guest_tasks: Default::default(),
            invocations: vec![],
            bodies: vec![],
            transmissions: vec![],
            tcp_streams: vec![],
            inputs: vec![],
            outputs: vec![],
        }],
        host_state: HostState::default(),
    }
}

/// Checks and decodes `bytes` as a start that restores them does.
fn from_bytes(
    bytes: &[u8],
    digest: &Hash,
    expected: &ImageBinding,
) -> Result<RuntimeImage, ImageMiss> {
    RuntimeImage::decoded_bound(bytes, digest)?;
    RuntimeImage::decode(bytes, expected)
}

fn link(base: u64) -> ImageBase {
    ImageBase::Link {
        base: OplogIndex::from_u64(base),
    }
}

fn at(index: u64, image: RuntimeImage) -> (OplogIndex, RuntimeImage) {
    (OplogIndex::from_u64(index), image)
}

/// A host state that differs from a fresh agent's in every field: one policy set, one removed,
/// and trace context headers not forwarded.
fn changed_host_state() -> HostState {
    HostState {
        retry_policy_mutations: BTreeMap::from([
            (
                "set-by-guest".to_string(),
                Some(NamedRetryPolicy {
                    name: "set-by-guest".to_string(),
                    priority: 7,
                    predicate: Predicate::PropExists("status-code".to_string()),
                    policy: RetryPolicy::CountBox {
                        max_retries: 3,
                        inner: Box::new(RetryPolicy::Jitter {
                            factor: 0.25,
                            inner: Box::new(RetryPolicy::Periodic(Duration::from_millis(1500))),
                        }),
                    },
                }),
            ),
            ("removed-by-guest".to_string(), None),
        ]),
        forward_trace_context_headers: false,
        next_retry_policy_scope_id: 11,
    }
}

fn retry_scope(scope_id: u64) -> RetryScopeImage {
    RetryScopeImage {
        scope_id,
        policy: NamedRetryPolicy {
            name: format!("scope-{scope_id}"),
            priority: 1,
            predicate: Predicate::True,
            policy: RetryPolicy::Never,
        },
    }
}

/// An image whose every part outside the memories holds something.
fn populated() -> RuntimeImage {
    let fresh = pattern(PAGE, 5);
    let mut current = fresh.clone();
    current[0] = 42;
    let store = StoreImage {
        memories: vec![encode(0, 0, &fresh, &current)],
        globals: vec![
            GlobalImage {
                instance: 1,
                index: 2,
                value: GlobalValue::FuncRef(Some(FuncRef::Core {
                    instance: 0,
                    func: 9,
                })),
            },
            GlobalImage {
                instance: 0,
                index: 0,
                value: GlobalValue::GcRef(0x1234),
            },
            GlobalImage {
                instance: 0,
                index: 1,
                value: GlobalValue::V128(u128::MAX - 3),
            },
        ],
        tables: vec![TableImage {
            instance: 0,
            index: 0,
            entries: vec![
                Some(FuncRef::Trampoline(3)),
                None,
                Some(FuncRef::Core {
                    instance: 2,
                    func: 1,
                }),
            ],
        }],
        dropped_segments: vec![DroppedSegments {
            instance: 0,
            data: vec![1, 4],
            elements: vec![0],
        }],
        gc_heap: Some(GcHeapImage {
            state: [1, 2, 3, 4, 5],
            bytes: pattern(64, 9),
            func_refs: vec![None, Some(FuncRef::Trampoline(0))],
            types: vec![(7, TypeKey { instance: 1, ty: 3 })],
            capacity: 1 << 20,
            last_post_gc_allocated_bytes: Some(4096),
        }),
        handles: vec![InstanceHandles {
            backpressure: 1,
            next_free: 2,
            slots: vec![
                HandleSlot::Own { table: 0, rep: 5 },
                HandleSlot::Free { next: 3 },
            ],
        }],
        host_resources: vec![HostResourceRecord {
            instance: 0,
            handle: 1,
            rep: 5,
            recipe: "wasi:clocks/monotonic-clock".to_string(),
            payload: vec![1, 2, 3],
            depends: vec![4],
        }],
        guest_tasks: GuestTasks {
            tasks: vec![GuestTaskImage {
                instance: 1,
                export: 6,
                context_slots: vec![11, 12],
                thread: 2,
                set: 4,
                returned: true,
                retry_scopes: vec![retry_scope(8)],
            }],
            sets: vec![WaitableSet {
                instance: 1,
                handle: 4,
            }],
            calls: vec![HostCallImage {
                start: OplogIndex::from_u64(21),
                before_cut_off: true,
                task: 0,
                handle: 5,
                set: Some(4),
                ty: 17,
                options: 3,
                retptr: 1024,
                lends: vec![
                    LentHandle {
                        handle: 1,
                        table: 3,
                    },
                    LentHandle {
                        handle: 6,
                        table: 2,
                    },
                ],
            }],
            streams: vec![GuestStream {
                instance: 1,
                ty: TransmitType::Stream(2),
                write: StreamEnd {
                    handle: 7,
                    set: None,
                },
                read: StreamEnd {
                    handle: 9,
                    set: Some(4),
                },
                pending_read: Some(StreamRead {
                    task: 0,
                    options: 1,
                    address: 2048,
                    count: 64,
                }),
            }],
            host_ends: vec![
                HostEndRecord {
                    instance: 1,
                    ty: TransmitType::Stream(3),
                    end: StreamEnd {
                        handle: 10,
                        set: Some(4),
                    },
                    state: HostEndState::Readable {
                        pending: Some(StreamRead {
                            task: 0,
                            options: 2,
                            address: 4096,
                            count: 128,
                        }),
                    },
                    host: Some(HostPart::BodyStream(0)),
                },
                HostEndRecord {
                    instance: 1,
                    ty: TransmitType::Future(1),
                    end: StreamEnd {
                        handle: 11,
                        set: None,
                    },
                    state: HostEndState::Writable {
                        pending: Some(StreamWrite {
                            options: 5,
                            address: 512,
                            count: 1,
                        }),
                    },
                    host: Some(HostPart::BodyResult),
                },
                HostEndRecord {
                    instance: 1,
                    ty: TransmitType::Future(2),
                    end: StreamEnd {
                        handle: 12,
                        set: None,
                    },
                    state: HostEndState::ReadableDone,
                    host: None,
                },
                HostEndRecord {
                    instance: 1,
                    ty: TransmitType::Future(1),
                    end: StreamEnd {
                        handle: 13,
                        set: Some(4),
                    },
                    state: HostEndState::Readable { pending: None },
                    host: Some(HostPart::Transmission(0)),
                },
                HostEndRecord {
                    instance: 1,
                    ty: TransmitType::Stream(4),
                    end: StreamEnd {
                        handle: 14,
                        set: None,
                    },
                    state: HostEndState::Readable { pending: None },
                    host: Some(HostPart::InputStream(0)),
                },
                HostEndRecord {
                    instance: 1,
                    ty: TransmitType::Stream(4),
                    end: StreamEnd {
                        handle: 15,
                        set: None,
                    },
                    state: HostEndState::Writable { pending: None },
                    host: Some(HostPart::OutputStream(0)),
                },
                HostEndRecord {
                    instance: 1,
                    ty: TransmitType::Future(3),
                    end: StreamEnd {
                        handle: 16,
                        set: None,
                    },
                    state: HostEndState::Writable { pending: None },
                    host: Some(HostPart::OutputOutcome(0)),
                },
            ],
        },
        invocations: vec![InvocationImage {
            start: OplogIndex::from_u64(20),
            returned: InvocationReturn::Streaming {
                invocation: InvocationId(uuid::Uuid::from_u128(5)),
                consumed_fuel: 77,
            },
            import_ordinals: vec![(OplogIndex::from_u64(20), 3)],
            retry_point: OplogIndex::from_u64(19),
            scope_card_mint_ordinal: 6,
            tool_attempt_ordinals: vec![(OplogIndex::from_u64(20), 2)],
            trap_retry_scopes: vec![retry_scope(10)],
            spans: vec![],
            current_span_id: SpanId::from_string("00f067aa0ba902b7").unwrap(),
            cancel_delivered: true,
        }],
        bodies: vec![ResponseBodyImage {
            invocation: OplogIndex::from_u64(20),
            start: OplogIndex::from_u64(23),
            id: DurableInvocationId::new(OplogIndex::from_u64(20), 4),
            delivered: vec![BodySegmentImage {
                bytes: 700,
                digest: Hash::new(blake3::hash(b"delivered")),
            }],
            buffered: vec![7, 8, 9],
            send: None,
        }],
        transmissions: vec![TransmissionImage {
            send: OplogIndex::from_u64(24),
            id: Some(DurableInvocationId::new(OplogIndex::from_u64(20), 5)),
            start: Some(OplogIndex::from_u64(26)),
            demanded: true,
            transmitted: true,
        }],
        inputs: vec![StreamInputImage {
            invocation: OplogIndex::from_u64(20),
            consumer: InvocationId(uuid::Uuid::from_u128(5)),
            session: StreamRegistrationInvocation::Local(InvocationId(uuid::Uuid::from_u128(5))),
            role: SessionStreamRole::Input,
            transport_stream_id: 3,
            consumed: 9,
        }],
        outputs: vec![StreamOutputImage {
            invocation: OplogIndex::from_u64(20),
            role: SessionStreamRole::Output,
            transport_stream_id: 4,
            accepted: 6,
            last: Some(StreamOffset::new(OplogIndex::from_u64(25), 1)),
            ended: false,
            outcome_given: false,
        }],
        tcp_streams: vec![TcpStreamImage {
            invocation: OplogIndex::from_u64(20),
            start: OplogIndex::from_u64(27),
            id: DurableInvocationId::new(OplogIndex::from_u64(20), 6),
            direction: TcpSocketStreamDirection::Receive,
            buffered: vec![4, 5],
        }],
    };
    RuntimeImage {
        stores: vec![store],
        host_state: changed_host_state(),
        open_entries_through: OplogIndex::from_u64(22),
        open_entries: RuntimeImageOpenEntries {
            invocations: vec![OplogIndex::from_u64(20)],
            calls: vec![OplogIndex::from_u64(21)],
        },
        ..image(ImageBase::Full, vec![])
    }
}

fn decompressed(delta: &MemoryDelta) -> Vec<u8> {
    zstd::bulk::decompress(&delta.xored, delta.pages.len() * PAGE).unwrap()
}

#[test]
fn a_delta_stores_each_changed_page_xored_with_its_base() {
    let base = pattern(3 * PAGE, 1);
    let mut current = base.clone();
    current[PAGE + 17] ^= 0xa5;
    current.extend(pattern(2 * PAGE, 9));
    // A grown page that is all zeros stays out of the delta but not out of the length.
    current.extend(vec![0; PAGE]);

    let delta = encode(0, 0, &base, &current);
    assert_eq!(delta.pages, vec![1, 3, 4]);
    assert_eq!(delta.byte_len, 6 * PAGE as u64);

    let mut expected = vec![0u8; PAGE];
    expected[17] = 0xa5;
    expected.extend_from_slice(&current[3 * PAGE..5 * PAGE]);
    assert_eq!(decompressed(&delta), expected);

    assert_eq!(applied(&delta, &base).unwrap(), current);
}

#[test]
fn candidate_pages_limit_the_comparison_and_repeated_candidates_count_once() {
    let base = pattern(4 * PAGE, 2);
    let mut current = base.clone();
    current[2 * PAGE] ^= 73;
    current[3 * PAGE + 100] ^= 1;
    // Page 0 is a candidate whose bytes are unchanged: it is written but not stored. Page 2 is
    // listed twice and out of order.
    let delta = MemoryDelta::encode(0, 0, &base[..], &current, Some(&[2, 0, 9, 2])).unwrap();
    assert_eq!(delta.pages, vec![2]);
    let restored = applied(&delta, &base).unwrap();
    assert_eq!(restored[2 * PAGE], current[2 * PAGE]);
    assert_eq!(restored[3 * PAGE + 100], base[3 * PAGE + 100]);
}

#[test]
fn a_chain_of_links_restores_the_same_memories_as_a_full_image() {
    let fresh_a = pattern(2 * PAGE, 3);
    let fresh_b = pattern(PAGE, 8);
    let fresh = |instance: u32, _: u32| {
        Some(if instance == 0 {
            &fresh_a[..]
        } else {
            &fresh_b[..]
        })
    };
    let mut a1 = fresh_a.clone();
    a1[10] = 0xff;
    let mut a2 = a1.clone();
    a2.extend(pattern(PAGE, 4));
    a2[10] = 0x01;
    let mut a3 = a2.clone();
    a3[2 * PAGE + 5] ^= 0x80;
    a3[PAGE + 1] ^= 0x40;
    let mut b1 = fresh_b.clone();
    b1[7] = 0x11;
    let mut b3 = b1.clone();
    b3[8] = 0x22;

    let chain = vec![
        at(
            10,
            image(
                ImageBase::Full,
                vec![encode(0, 0, &fresh_a, &a1), encode(1, 0, &fresh_b, &b1)],
            ),
        ),
        // The memories of a link may come in another order.
        at(
            20,
            image(
                link(10),
                vec![encode(1, 0, &b1, &b1), encode(0, 0, &a1, &a2)],
            ),
        ),
        at(
            30,
            image(
                link(20),
                vec![encode(0, 0, &a2, &a3), encode(1, 0, &b1, &b3)],
            ),
        ),
    ];
    let from_chain = apply_chain(&chain, fresh, BUDGET).unwrap();
    let full = vec![at(
        30,
        image(
            ImageBase::Full,
            vec![encode(0, 0, &fresh_a, &a3), encode(1, 0, &fresh_b, &b3)],
        ),
    )];
    let wholes = |restored: RestoredMemories| -> Vec<((u32, u32), Vec<u8>)> {
        restored
            .into_iter()
            .map(|(key, restored)| {
                let base = fresh(key.0, key.1).unwrap();
                (key, whole(base, &restored.last))
            })
            .collect()
    };
    // A restore writes only the pages that an image of the chain stores.
    assert_eq!(
        from_chain
            .iter()
            .map(|(key, restored)| (
                *key,
                restored.last.pages.keys().copied().collect::<Vec<_>>()
            ))
            .collect::<Vec<_>>(),
        vec![((0, 0), vec![0, 1, 2]), ((1, 0), vec![0])]
    );
    let from_chain = wholes(from_chain);
    assert_eq!(from_chain, vec![((0, 0), a3.clone()), ((1, 0), b3.clone())]);
    assert_eq!(
        from_chain,
        wholes(apply_chain(&full, fresh, BUDGET).unwrap())
    );

    // Links applied in the wrong order are refused, not silently mixed.
    let mut swapped = chain.clone();
    swapped.swap(1, 2);
    assert!(matches!(
        apply_chain(&swapped, fresh, BUDGET),
        Err(ImageMiss::Shape(_))
    ));
}

#[test]
fn a_chain_that_mixes_agents_memories_or_indices_is_a_miss() {
    let fresh_a = pattern(PAGE, 3);
    let fresh_b = pattern(PAGE, 4);
    let fresh = |instance: u32, _: u32| {
        Some(if instance == 0 {
            &fresh_a[..]
        } else {
            &fresh_b[..]
        })
    };
    let full = at(
        10,
        image(
            ImageBase::Full,
            vec![
                encode(0, 0, &fresh_a, &fresh_a),
                encode(1, 0, &fresh_b, &fresh_b),
            ],
        ),
    );
    let both = vec![
        encode(0, 0, &fresh_a, &fresh_a),
        encode(1, 0, &fresh_b, &fresh_b),
    ];
    let good = at(20, image(link(10), both.clone()));
    assert!(apply_chain(&[full.clone(), good.clone()], fresh, BUDGET).is_ok());

    let mut other_agent = good.clone();
    other_agent.1.binding.agent_id = crate::test_agent_id("other");
    assert!(matches!(
        apply_chain(&[full.clone(), other_agent], fresh, BUDGET),
        Err(ImageMiss::Binding { .. })
    ));

    let mut other_revision = good.clone();
    other_revision.1.binding.component_revision = ComponentRevision::INITIAL;
    assert!(matches!(
        apply_chain(&[full.clone(), other_revision], fresh, BUDGET),
        Err(ImageMiss::Binding { .. })
    ));

    let same_twice = at(
        20,
        image(
            link(10),
            vec![
                encode(0, 0, &fresh_a, &fresh_a),
                encode(0, 0, &fresh_a, &fresh_a),
            ],
        ),
    );
    assert!(matches!(
        apply_chain(&[full.clone(), same_twice], fresh, BUDGET),
        Err(ImageMiss::Decode(_))
    ));

    let one_missing = at(20, image(link(10), both[..1].to_vec()));
    assert!(matches!(
        apply_chain(&[full.clone(), one_missing], fresh, BUDGET),
        Err(ImageMiss::Shape(_))
    ));

    let mut no_ordinal = good.clone();
    no_ordinal.1.links = 0;
    assert!(matches!(
        apply_chain(&[full.clone(), no_ordinal], fresh, BUDGET),
        Err(ImageMiss::Shape(_))
    ));
    let mut full_with_ordinal = full.clone();
    full_with_ordinal.1.links = 1;
    assert!(matches!(
        apply_chain(&[full_with_ordinal, good.clone()], fresh, BUDGET),
        Err(ImageMiss::Shape(_))
    ));

    let not_advancing = at(10, image(link(10), both.clone()));
    assert!(matches!(
        apply_chain(&[full.clone(), not_advancing], fresh, BUDGET),
        Err(ImageMiss::Shape(_))
    ));

    let doubled_full = at(
        10,
        image(
            ImageBase::Full,
            vec![
                encode(0, 0, &fresh_a, &fresh_a),
                encode(0, 0, &fresh_a, &fresh_a),
            ],
        ),
    );
    assert!(matches!(
        apply_chain(&[doubled_full], fresh, BUDGET),
        Err(ImageMiss::Decode(_))
    ));

    let too_long: Vec<_> = std::iter::once(full.clone())
        .chain((1..=MAX_CHAIN_LEN as u64).map(|n| at(10 + n, image(link(9 + n), both.clone()))))
        .collect();
    assert!(matches!(
        apply_chain(&too_long, fresh, BUDGET),
        Err(ImageMiss::Shape(_))
    ));
    assert!(apply_chain(&too_long[..MAX_CHAIN_LEN], fresh, BUDGET).is_ok());
}

#[test]
fn an_image_round_trips_and_misses_when_its_bytes_or_binding_differ() {
    let stored = populated();
    let bytes = stored.to_bytes().unwrap();
    let digest = RuntimeImage::digest(&bytes);
    assert_eq!(from_bytes(&bytes, &digest, &binding()).unwrap(), stored);

    let others = [
        ImageBinding {
            format_version: FORMAT_VERSION + 1,
            ..binding()
        },
        ImageBinding {
            agent_id: crate::test_agent_id("other"),
            ..binding()
        },
        ImageBinding {
            fingerprint: AgentFingerprint(Uuid::from_u128(8)),
            ..binding()
        },
        ImageBinding {
            component_revision: ComponentRevision::INITIAL.next().unwrap().next().unwrap(),
            ..binding()
        },
        ImageBinding {
            wasm_hash: Hash::new(blake3::hash(b"other")),
            ..binding()
        },
    ];
    for other in others {
        assert!(
            matches!(
                from_bytes(&bytes, &digest, &other),
                Err(ImageMiss::Binding { .. })
            ),
            "{other:?}"
        );
    }

    let mut flipped = bytes.clone();
    *flipped.last_mut().unwrap() ^= 1;
    assert_eq!(
        from_bytes(&flipped, &digest, &binding()),
        Err(ImageMiss::Digest)
    );

    let half = &bytes[..bytes.len() / 2];
    assert!(matches!(
        from_bytes(half, &RuntimeImage::digest(half), &binding()),
        Err(ImageMiss::Decode(_))
    ));

    let mut trailing = bytes.clone();
    trailing.push(255);
    assert!(matches!(
        from_bytes(&trailing, &RuntimeImage::digest(&trailing), &binding()),
        Err(ImageMiss::Decode(_))
    ));
}

#[test]
fn an_image_without_exactly_one_store_is_a_miss() {
    let decoded = |image: RuntimeImage| {
        let bytes = image.to_bytes().unwrap();
        from_bytes(&bytes, &RuntimeImage::digest(&bytes), &binding())
    };
    let none = RuntimeImage {
        stores: vec![],
        ..populated()
    };
    assert!(matches!(decoded(none), Err(ImageMiss::Shape(_))));
    let two = RuntimeImage {
        stores: [populated().stores, populated().stores].concat(),
        ..populated()
    };
    assert!(matches!(decoded(two), Err(ImageMiss::Shape(_))));
}

#[test]
fn a_link_carries_the_whole_host_state_and_keeps_removed_policies() {
    let stored = RuntimeImage {
        host_state: changed_host_state(),
        ..image(link(3), vec![])
    };
    let bytes = stored.to_bytes().unwrap();
    let decoded = from_bytes(&bytes, &RuntimeImage::digest(&bytes), &binding()).unwrap();
    assert_eq!(
        decoded
            .host_state
            .retry_policy_mutations
            .get("removed-by-guest"),
        Some(&None),
        "a removal stays in the image, because it hides a policy of the same name in the \
         agent config or the environment"
    );
    assert!(
        !decoded.host_state.forward_trace_context_headers,
        "the image keeps the guest's choice not to forward trace context headers"
    );
    assert_eq!(decoded.host_state, changed_host_state());
}

#[test]
fn a_corrupt_delta_is_a_miss_before_anything_is_allocated() {
    let base = pattern(4 * PAGE, 6);
    let mut current = base.clone();
    current[5] ^= 1;
    current[2 * PAGE] ^= 1;
    let delta = encode(0, 0, &base, &current);
    assert_eq!(delta.pages, vec![0, 2]);
    let corrupt = |change: &dyn Fn(&mut MemoryDelta)| {
        let mut delta = delta.clone();
        change(&mut delta);
        applied(&delta, &base)
    };

    let decode_misses: [&dyn Fn(&mut MemoryDelta); 8] = [
        &|delta| delta.pages = vec![0, 7],
        &|delta| delta.pages = vec![2, 0],
        &|delta| delta.pages = vec![2, 2],
        &|delta| delta.pages = (0..5).collect(),
        &|delta| delta.byte_len = 1 << 63,
        &|delta| delta.byte_len = MAX_MEMORY_BYTES + PAGE as u64,
        &|delta| delta.byte_len = 4 * PAGE as u64 + 1,
        &|delta| delta.xored.truncate(3),
    ];
    for change in decode_misses {
        assert!(matches!(corrupt(change), Err(ImageMiss::Decode(_))));
    }
    assert!(matches!(
        corrupt(&|delta| {
            delta.byte_len = PAGE as u64;
            delta.pages = vec![0];
        }),
        Err(ImageMiss::Shape(_))
    ));

    // Lengths that are valid one by one but exceed the budget together are refused before any
    // memory is built.
    let mut huge = delta.clone();
    huge.byte_len = MAX_MEMORY_BYTES;
    let mut other = huge.clone();
    other.instance = 1;
    let fresh_calls = std::cell::Cell::new(0);
    let result = apply_chain(
        &[at(1, image(ImageBase::Full, vec![huge, other]))],
        |_, _| {
            fresh_calls.set(fresh_calls.get() + 1);
            Some(&base[..])
        },
        MAX_MEMORY_BYTES,
    );
    assert!(matches!(result, Err(ImageMiss::Shape(_))));
    assert_eq!(fresh_calls.get(), 0);
}

/// Bytes that zstd cannot compress: a xorshift sequence.
fn incompressible(len: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

#[test]
fn an_incompressible_delta_stays_within_the_buffer_that_its_capture_reserves() {
    // 33 pages: just over a power of two, where a growing buffer would double to 64 pages.
    let pages = 33;
    let base = vec![0u8; pages * PAGE];
    let current = incompressible(pages * PAGE);
    let delta = encode(0, 0, &base, &current);
    assert_eq!(delta.pages.len(), pages);
    assert!(delta.xored.len() > pages * PAGE);
    assert_eq!(delta.xored.capacity(), delta.xored.len());
    assert!(delta.xored.len() <= zstd::zstd_safe::compress_bound(pages * PAGE) + ENCODE_SLACK);
    assert_eq!(applied(&delta, &base).unwrap(), current);
}

#[test]
fn the_bytes_of_an_image_record_what_its_decoded_image_holds() {
    // Null entries take one byte each in the bytes and a whole entry in memory.
    let mut stored = image(ImageBase::Full, vec![]);
    stored.store_mut().tables = vec![TableImage {
        instance: 0,
        index: 0,
        entries: vec![None; 16384],
    }];
    stored.host_state = changed_host_state();
    let bytes = stored.to_bytes().unwrap();
    assert_eq!(bytes.len(), stored.serialized_len().unwrap());
    assert!(bytes.len() < 16384 * std::mem::size_of::<Option<FuncRef>>() / 4);
    let digest = RuntimeImage::digest(&bytes);
    let bound = RuntimeImage::decoded_bound(&bytes, &digest).unwrap();
    let decoded = RuntimeImage::decode(&bytes, &binding()).unwrap();
    assert_eq!(decoded, stored);
    assert!(bound >= decoded.held_bytes().unwrap() as u64);
    assert!(bound >= (16384 * std::mem::size_of::<Option<FuncRef>>()) as u64);
}

#[test]
fn the_decoded_bound_counts_the_dependencies_of_host_resource_records() {
    let mut stored = image(ImageBase::Full, vec![]);
    let without = stored.held_bytes().unwrap();
    stored.stores[0].host_resources = vec![HostResourceRecord {
        instance: 0,
        handle: 1,
        rep: 5,
        recipe: String::new(),
        payload: Vec::new(),
        depends: (0..4096).collect(),
    }];
    let held = stored.held_bytes().unwrap();
    assert!(held >= without + 4096 * std::mem::size_of::<u32>());
    let bytes = stored.to_bytes().unwrap();
    let digest = RuntimeImage::digest(&bytes);
    let bound = RuntimeImage::decoded_bound(&bytes, &digest).unwrap();
    let decoded = RuntimeImage::decode(&bytes, &binding()).unwrap();
    assert_eq!(decoded, stored);
    assert!(bound >= decoded.held_bytes().unwrap() as u64);
}

#[test]
fn a_retry_policy_node_fits_the_bound_of_the_host_state() {
    use golem_common::model::retry_policy::PredicateValue;
    // A named policy sits inline in its map entry, which the bound counts by its size; the
    // nodes of its predicate and policy trees are the allocations.
    for node in [
        std::mem::size_of::<Predicate>(),
        std::mem::size_of::<RetryPolicy>(),
        std::mem::size_of::<PredicateValue>(),
    ] {
        // An allocation of a node adds at most 16 bytes of allocator overhead.
        assert!(node + 16 <= POLICY_NODE_BYTES, "a node of {node} bytes");
    }
}

#[test]
fn the_held_bytes_count_the_unread_stream_data_once() {
    const MORE: usize = 1 << 20;
    let mut image = populated();
    let before = image.held_bytes().unwrap();
    image.store_mut().bodies[0].buffered = pattern(MORE, 1);
    let with_body = image.held_bytes().unwrap();
    image.store_mut().tcp_streams[0].buffered = pattern(MORE, 1);
    let with_both = image.held_bytes().unwrap();
    for more in [with_body - before, with_both - with_body] {
        // The length of the data takes a few bytes too.
        assert!((MORE - 16..MORE + 16).contains(&more), "{more}");
    }
}

#[test]
fn the_held_bytes_count_the_room_of_records_without_optional_parts() {
    let mut image = populated();
    let before = image.held_bytes().unwrap();
    let mut ended = image.store().bodies[0].clone();
    ended.send = None;
    ended.delivered = vec![];
    ended.buffered = vec![];
    let bodies = vec![ended; 1000];
    let room = bodies.capacity() * std::mem::size_of::<ResponseBodyImage>();
    image.store_mut().bodies.extend(bodies);
    assert!(image.held_bytes().unwrap() >= before + room);

    let before = image.held_bytes().unwrap();
    image.open_entries.calls.reserve_exact(1000);
    // The `Snapshot` entry has a copy of the open entries.
    assert!(image.held_bytes().unwrap() >= before + 2 * 1000 * std::mem::size_of::<OplogIndex>());
}

#[test]
fn the_recorded_bound_counts_the_room_of_each_list() {
    /// Adds spare room without elements, and gives its bytes.
    fn grow<T>(values: &mut Vec<T>) -> usize {
        let before = values.capacity();
        values.reserve_exact(values.len() + 1000);
        (values.capacity() - before) * std::mem::size_of::<T>()
    }
    fn recorded_bound(image: &RuntimeImage) -> usize {
        let bytes = image.to_bytes().unwrap();
        RuntimeImage::decoded_bound(&bytes, &RuntimeImage::digest(&bytes)).unwrap() as usize
    }
    type Grow = fn(&mut RuntimeImage) -> usize;
    let lists: [(&str, Grow); 13] = [
        ("stores", |image| grow(&mut image.stores)),
        ("host_resources", |image| {
            grow(&mut image.store_mut().host_resources)
        }),
        ("guest_tasks.tasks", |image| {
            grow(&mut image.store_mut().guest_tasks.tasks)
        }),
        ("guest_tasks.sets", |image| {
            grow(&mut image.store_mut().guest_tasks.sets)
        }),
        ("guest_tasks.calls", |image| {
            grow(&mut image.store_mut().guest_tasks.calls)
        }),
        ("guest_tasks.streams", |image| {
            grow(&mut image.store_mut().guest_tasks.streams)
        }),
        ("guest_tasks.host_ends", |image| {
            grow(&mut image.store_mut().guest_tasks.host_ends)
        }),
        ("invocations", |image| {
            grow(&mut image.store_mut().invocations)
        }),
        ("bodies", |image| grow(&mut image.store_mut().bodies)),
        ("transmissions", |image| {
            grow(&mut image.store_mut().transmissions)
        }),
        ("inputs", |image| grow(&mut image.store_mut().inputs)),
        ("outputs", |image| grow(&mut image.store_mut().outputs)),
        ("tcp_streams", |image| {
            grow(&mut image.store_mut().tcp_streams)
        }),
    ];
    let before = recorded_bound(&populated());
    for (name, grow) in lists {
        let mut image = populated();
        let room = grow(&mut image);
        assert!(room > 0, "{name}");
        assert!(recorded_bound(&image) >= before + room, "{name}");
    }
}

#[test]
fn the_held_and_restored_bytes_count_the_nodes_of_retry_policies() {
    const NODES: usize = 1000;
    let wide = Predicate::PropIn {
        property: "p".to_string(),
        values: vec![PredicateValue::Boolean(true); NODES],
    };
    let deep = (0..NODES).fold(Predicate::True, |inner, _| Predicate::Not(Box::new(inner)));
    for (predicate, node) in [
        (wide, std::mem::size_of::<PredicateValue>()),
        (deep, std::mem::size_of::<Predicate>()),
    ] {
        for of_task in [true, false] {
            let mut image = populated();
            let held = image.held_bytes().unwrap();
            let restored = image.store().restored_bytes().unwrap();
            let store = image.store_mut();
            let scope = if of_task {
                &mut store.guest_tasks.tasks[0].retry_scopes[0]
            } else {
                &mut store.invocations[0].trap_retry_scopes[0]
            };
            scope.policy.predicate = predicate.clone();
            assert!(image.held_bytes().unwrap() >= held + NODES * node);
            assert!(image.store().restored_bytes().unwrap() >= restored + NODES * node);
        }
    }
}

#[test]
fn the_restored_bytes_count_both_copies_of_the_request_of_a_body() {
    const VALUES: usize = 1000;
    let mut image = populated();
    let before = image.store().restored_bytes().unwrap();
    image.store_mut().bodies[0].send = Some(BodySendImage {
        span: SpanChainRecord::default(),
        persisted: true,
        send_start_index: OplogIndex::from_u64(22),
        method: "GET".to_string(),
        uri: "http://localhost/".to_string(),
        resend: ResendRecord {
            request: SerializableP3HttpClientSend {
                method: SerializableHttpMethod::Get,
                scheme: None,
                authority: None,
                path_with_query: None,
                headers: vec![("x".to_string(), vec![vec![b'v']; VALUES])],
                options: None,
                substitutions: vec![],
            },
            injected_headers: vec![],
            recorded_status: 200,
            recorded_request_body: OplogIndex::from_u64(22),
        },
    });
    let request = VALUES * (std::mem::size_of::<Vec<u8>>() + 1);
    assert!(image.store().restored_bytes().unwrap() >= before + 2 * request);
}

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
use test_r::test;
use uuid::Uuid;

/// Bytes that differ on every page and are not symmetric under XOR with the base.
fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed) ^ (i >> 12) as u8)
        .collect()
}

fn binding(index: u64) -> ImageBinding {
    ImageBinding {
        format_version: FORMAT_VERSION,
        agent_id: crate::test_agent_id("image"),
        fingerprint: AgentFingerprint(Uuid::from_u128(7)),
        oplog_index: OplogIndex::from_u64(index),
        component_revision: ComponentRevision::INITIAL.next().unwrap(),
        wasm_hash: Hash::new(blake3::hash(b"component")),
    }
}

fn image(index: u64, base: ImageBase, memories: Vec<MemoryDelta>) -> RuntimeImage {
    RuntimeImage {
        binding: binding(index),
        base,
        memories,
        globals: vec![GlobalImage {
            instance: 1,
            index: 2,
            value: GlobalValue::FuncRef(Some(FuncRef::Core {
                instance: 0,
                func: 9,
            })),
        }],
        tables: vec![],
        dropped_segments: vec![DroppedSegments {
            instance: 0,
            data: vec![1],
            elements: vec![],
        }],
        gc_heap: None,
        handles: vec![InstanceHandles {
            backpressure: 0,
            next_free: 2,
            slots: vec![
                HandleSlot::Own { table: 0, rep: 5 },
                HandleSlot::Free { next: 2 },
            ],
        }],
        host_resources: vec![],
    }
}

#[test]
fn a_delta_restores_a_memory_that_grew_past_its_base() {
    let base = pattern(3 * PAGE, 1);
    let mut current = base.clone();
    current[PAGE + 17] ^= 0xa5;
    current.extend(pattern(2 * PAGE, 9));
    // A grown page that is all zeros stays out of the delta but not out of the length.
    current.extend(vec![0; PAGE]);

    let delta = MemoryDelta::encode(0, 0, &base, &current, None);
    assert_eq!(delta.pages, vec![1, 3, 4]);
    assert_eq!(delta.byte_len, 6 * PAGE as u64);

    let mut restored = base.clone();
    delta.apply(&mut restored).unwrap();
    assert_eq!(restored, current);
}

#[test]
fn candidate_pages_limit_the_comparison_and_drop_unchanged_candidates() {
    let base = pattern(4 * PAGE, 2);
    let mut current = base.clone();
    current[2 * PAGE] ^= 1;
    current[3 * PAGE + 100] ^= 1;
    // Page 0 is a candidate whose bytes are unchanged: it is written but not stored.
    let delta = MemoryDelta::encode(0, 0, &base, &current, Some(&[0, 2]));
    assert_eq!(delta.pages, vec![2]);
    let mut restored = base.clone();
    delta.apply(&mut restored).unwrap();
    assert_eq!(restored[2 * PAGE], current[2 * PAGE]);
    assert_eq!(restored[3 * PAGE + 100], base[3 * PAGE + 100]);
}

#[test]
fn a_chain_of_links_restores_the_same_memory_as_a_full_image() {
    let fresh = pattern(2 * PAGE, 3);
    let mut first = fresh.clone();
    first[10] = 0xff;
    let mut second = first.clone();
    second.extend(pattern(PAGE, 4));
    second[10] = 0x01;
    let mut third = second.clone();
    third[2 * PAGE + 5] ^= 0x80;
    third[PAGE + 1] ^= 0x40;

    let chain = vec![
        image(
            10,
            ImageBase::Full,
            vec![MemoryDelta::encode(0, 0, &fresh, &first, None)],
        ),
        image(
            20,
            ImageBase::Link {
                base: OplogIndex::from_u64(10),
            },
            vec![MemoryDelta::encode(0, 0, &first, &second, None)],
        ),
        image(
            30,
            ImageBase::Link {
                base: OplogIndex::from_u64(20),
            },
            vec![MemoryDelta::encode(0, 0, &second, &third, None)],
        ),
    ];
    let from_chain = apply_chain(&chain, |_, _| Some(fresh.clone())).unwrap();
    let full = vec![image(
        30,
        ImageBase::Full,
        vec![MemoryDelta::encode(0, 0, &fresh, &third, None)],
    )];
    let from_full = apply_chain(&full, |_, _| Some(fresh.clone())).unwrap();
    assert_eq!(from_chain, vec![((0, 0), third.clone())]);
    assert_eq!(from_chain, from_full);

    // Links applied in the wrong order are refused, not silently mixed.
    let mut swapped = chain.clone();
    swapped.swap(1, 2);
    assert!(matches!(
        apply_chain(&swapped, |_, _| Some(fresh.clone())),
        Err(ImageMiss::Shape(_))
    ));
}

#[test]
fn an_image_round_trips_and_misses_when_any_binding_field_differs() {
    let fresh = pattern(PAGE, 5);
    let mut current = fresh.clone();
    current[0] = 42;
    let stored = image(
        10,
        ImageBase::Full,
        vec![MemoryDelta::encode(0, 0, &fresh, &current, None)],
    );
    let bytes = stored.to_bytes();
    assert_eq!(
        RuntimeImage::from_bytes(&bytes, &binding(10)).unwrap(),
        stored
    );

    let others = [
        ImageBinding {
            format_version: FORMAT_VERSION + 1,
            ..binding(10)
        },
        ImageBinding {
            agent_id: crate::test_agent_id("other"),
            ..binding(10)
        },
        ImageBinding {
            fingerprint: AgentFingerprint(Uuid::from_u128(8)),
            ..binding(10)
        },
        binding(11),
        ImageBinding {
            component_revision: ComponentRevision::INITIAL.next().unwrap().next().unwrap(),
            ..binding(10)
        },
        ImageBinding {
            wasm_hash: Hash::new(blake3::hash(b"other")),
            ..binding(10)
        },
    ];
    for other in others {
        assert!(
            matches!(
                RuntimeImage::from_bytes(&bytes, &other),
                Err(ImageMiss::Binding { .. })
            ),
            "{other:?}"
        );
    }
    assert!(matches!(
        RuntimeImage::from_bytes(&bytes[..bytes.len() / 2], &binding(10)),
        Err(ImageMiss::Decode(_))
    ));
}

#[test]
fn a_corrupt_delta_is_a_miss_not_a_panic() {
    let base = pattern(2 * PAGE, 6);
    let mut current = base.clone();
    current[5] ^= 1;
    let mut delta = MemoryDelta::encode(0, 0, &base, &current, None);
    delta.pages = vec![7];
    assert!(matches!(
        delta.apply(&mut base.clone()),
        Err(ImageMiss::Decode(_))
    ));

    let mut shrunk = MemoryDelta::encode(0, 0, &base, &current, None);
    shrunk.byte_len = PAGE as u64;
    assert!(matches!(
        shrunk.apply(&mut base.clone()),
        Err(ImageMiss::Shape(_))
    ));

    let mut truncated = MemoryDelta::encode(0, 0, &base, &current, None);
    truncated.xored.truncate(3);
    assert!(matches!(
        truncated.apply(&mut base.clone()),
        Err(ImageMiss::Decode(_))
    ));
}

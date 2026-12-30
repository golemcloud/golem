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
use crate::durable_host::runtime_image::codec::{FORMAT_VERSION, FuncRef, PAGE};
use golem_common::base_model::diff::Hash;
use golem_common::model::AgentFingerprint;
use golem_common::model::component::ComponentRevision;
use test_r::test;
use uuid::Uuid;
use wasmtime::component::{Component, Linker};
use wasmtime::{AsContextMut, Engine, Store};

/// A guest with an initializer that writes its memory, and calls that write a word anywhere,
/// grow the memory and read a sum.
const GUEST: &str = r#"
(component
  (core module $m
    (memory 1 4)
    (global $count (mut i32) (i32.const 0))
    (func (export "init") (i32.store (i32.const 4096) (i32.const 11)))
    (func (export "store") (param i32 i32)
      (i32.store (local.get 0) (local.get 1))
      (global.set $count (i32.add (global.get $count) (i32.const 1))))
    (func (export "grow") (drop (memory.grow (i32.const 1))))
    (func (export "load") (param i32) (result i32) (i32.load (local.get 0)))
    (func (export "count") (result i32) (global.get $count)))
  (core instance $i (instantiate $m))
  (func (export "init") (canon lift (core func $i "init")))
  (func (export "store") (param "a" u32) (param "v" u32) (canon lift (core func $i "store")))
  (func (export "grow") (canon lift (core func $i "grow")))
  (func (export "load") (param "a" u32) (result u32) (canon lift (core func $i "load")))
  (func (export "count") (result u32) (canon lift (core func $i "count"))))
"#;

struct Agent {
    store: Store<()>,
    instance: Instance,
}

impl Agent {
    async fn start(engine: &Engine, component: &Component) -> Agent {
        let mut store = Store::new(engine, ());
        store.set_fuel(u64::MAX).unwrap();
        store.epoch_deadline_async_yield_and_update(1);
        let instance = Linker::new(engine)
            .instantiate_async(&mut store, component)
            .await
            .unwrap();
        let mut agent = Agent { store, instance };
        agent.call0("init").await;
        agent
    }

    async fn call0(&mut self, name: &str) {
        let f = self
            .instance
            .get_typed_func::<(), ()>(&mut self.store, name)
            .unwrap();
        f.call_async(&mut self.store, ()).await.unwrap();
    }

    async fn store_word(&mut self, address: usize, value: u32) {
        let f = self
            .instance
            .get_typed_func::<(u32, u32), ()>(&mut self.store, "store")
            .unwrap();
        f.call_async(&mut self.store, (address as u32, value))
            .await
            .unwrap();
    }

    async fn load(&mut self, address: usize) -> u32 {
        let f = self
            .instance
            .get_typed_func::<(u32,), (u32,)>(&mut self.store, "load")
            .unwrap();
        f.call_async(&mut self.store, (address as u32,))
            .await
            .unwrap()
            .0
    }

    async fn count(&mut self) -> u32 {
        let f = self
            .instance
            .get_typed_func::<(), (u32,)>(&mut self.store, "count")
            .unwrap();
        f.call_async(&mut self.store, ()).await.unwrap().0
    }

    fn images(&mut self) -> AgentImages {
        let plan = AgentImages::plan_initial(&mut self.store.as_context_mut(), &self.instance);
        let bytes = plan.bytes();
        AgentImages::after_initializer(
            &mut self.store.as_context_mut(),
            &self.instance,
            plan,
            MemoryGrant::inert(bytes),
        )
    }

    /// Restores `chain` with a grant of exactly [`restore_bytes`], and checks that the bases
    /// keep a grant of what they hold afterwards.
    async fn restore(
        &mut self,
        images: &mut AgentImages,
        chain: &[(OplogIndex, RuntimeImage)],
    ) -> Restored {
        let restored = images
            .restore(
                &mut self.store.as_context_mut(),
                &self.instance,
                chain,
                &HashMap::new(),
                1 << 30,
                MemoryGrant::inert(restore_bytes(chain)),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(images.retained.bytes(), images.retained_bytes());
        restored
    }

    async fn capture(&mut self, images: &mut AgentImages, index: u64) -> RuntimeImage {
        self.capture_with(images, index, 2).await
    }

    async fn capture_with(
        &mut self,
        images: &mut AgentImages,
        index: u64,
        links_per_full: u32,
    ) -> RuntimeImage {
        let gc_heap_capacity = self.store.gc_heap_capacity();
        let mut pending = images
            .capture(
                &mut self.store.as_context_mut(),
                &self.instance,
                binding(),
                links_per_full,
                0,
                |_| 0,
                0,
                gc_heap_capacity,
                |bytes| std::future::ready(Some(MemoryGrant::inert(bytes))),
            )
            .await
            .unwrap();
        pending
            .reserve_write(async |bytes| Some(MemoryGrant::inert(bytes)))
            .await
            .unwrap();
        let image = pending.image.clone();
        images.adopt(
            &mut self.store.as_context_mut(),
            &self.instance,
            pending,
            OplogIndex::from_u64(index),
        );
        image
    }
}

fn binding() -> ImageBinding {
    ImageBinding {
        format_version: FORMAT_VERSION,
        agent_id: crate::test_agent_id("agent-images"),
        fingerprint: AgentFingerprint(Uuid::from_u128(1)),
        component_revision: ComponentRevision::INITIAL.next().unwrap(),
        wasm_hash: Hash::new(blake3::hash(b"agent-images")),
    }
}

#[test]
async fn a_full_image_and_its_last_link_restore_after_the_initializer() {
    let engine =
        Engine::new(&golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache())
            .unwrap();
    let component = Component::new(&engine, GUEST).unwrap();

    let mut live = Agent::start(&engine, &component).await;
    let mut images = live.images();
    // The agent writes the initializer's word back to zero: a full image must still carry it,
    // because a restore starts from the initializer's bytes, not from zeros. The full image
    // holds more pages than the links below, so they stay smaller than it.
    live.store_word(PAGE, 0).await;
    live.store_word(3 * PAGE, 30).await;
    for page in 8..16 {
        live.store_word(page * PAGE + 4 * page, 1000 + page as u32)
            .await;
    }
    let full = live.capture(&mut images, 10).await;
    assert_eq!(full.base, ImageBase::Full);
    let full_pages = full.store().memories[0].pages.clone();
    assert_eq!(full_pages, vec![1, 3, 8, 9, 10, 11, 12, 13, 14, 15]);

    // A link stores the pages that differ from the full image, including a grown page.
    live.store_word(5 * PAGE, 50).await;
    live.call0("grow").await;
    live.store_word(17 * PAGE, 170).await;
    let first_link = live.capture(&mut images, 20).await;
    let on_full = ImageBase::Link {
        base: OplogIndex::from_u64(10),
    };
    assert_eq!(first_link.base, on_full);
    assert_eq!(first_link.store().memories[0].pages, vec![5, 17]);

    // The next link is on the full image too, and also holds the pages of the link before it.
    live.store_word(3 * PAGE, 31).await;
    let second_link = live.capture(&mut images, 30).await;
    assert_eq!(second_link.base, on_full);
    assert_eq!(second_link.store().memories[0].pages, vec![3, 5, 17]);
    // After two links the next image is full again.
    live.store_word(5 * PAGE, 51).await;
    let next = live.capture(&mut images, 40).await;
    assert_eq!(next.base, ImageBase::Full);
    let count = live.count().await;

    let chain = [
        (OplogIndex::from_u64(10), full),
        (OplogIndex::from_u64(30), second_link),
    ];
    let mut fresh = Agent::start(&engine, &component).await;
    let mut restored = fresh.images();
    let kept = restored.retained_bytes();
    let restored_image = fresh.restore(&mut restored, &chain).await;
    assert!(restored_image.dropped.is_empty());
    // The bases now also keep the pages of the full image, the base of the next link.
    assert_eq!(
        restored.retained_bytes(),
        kept + (full_pages.len() * PAGE) as u64
    );
    assert_eq!(fresh.load(PAGE).await, 0);
    assert_eq!(fresh.load(3 * PAGE).await, 31);
    assert_eq!(fresh.load(5 * PAGE).await, 50);
    assert_eq!(fresh.load(17 * PAGE).await, 170);
    assert_eq!(fresh.load(12 * PAGE + 48).await, 1012);
    assert_eq!(fresh.count().await, count - 1);

    // The restored link is the second on its full image, so with three links per full image the
    // restored agent writes one more link on the same full image, encoded against the full image
    // and not against the restored link, and then a full image.
    fresh.store_word(7 * PAGE, 70).await;
    let link = fresh.capture_with(&mut restored, 50, 3).await;
    assert_eq!(link.base, on_full);
    assert_eq!(link.links, 3);
    assert_eq!(link.store().memories[0].pages, vec![3, 5, 7, 17]);
    fresh.store_word(9 * PAGE, 90).await;
    let full_again = fresh.capture_with(&mut restored, 60, 3).await;
    assert_eq!(full_again.base, ImageBase::Full);
}

#[test]
async fn a_link_as_large_as_its_full_image_makes_the_next_image_full() {
    let engine =
        Engine::new(&golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache())
            .unwrap();
    let component = Component::new(&engine, GUEST).unwrap();
    let mut live = Agent::start(&engine, &component).await;
    let mut images = live.images();

    for page in 2..6 {
        live.store_word(page * PAGE, page as u32).await;
    }
    assert_eq!(
        live.capture_with(&mut images, 1, u32::MAX).await.base,
        ImageBase::Full
    );
    let on_full = ImageBase::Link {
        base: OplogIndex::from_u64(1),
    };
    // A link of one page is smaller than the full image of four pages, so the next image is a
    // link again.
    live.store_word(6 * PAGE, 6).await;
    assert_eq!(
        live.capture_with(&mut images, 2, u32::MAX).await.base,
        on_full
    );
    // A link of many pages is larger than the full image.
    for page in 7..16 {
        live.store_word(page * PAGE + 4 * page, page as u32).await;
    }
    let large = live.capture_with(&mut images, 3, u32::MAX).await;
    assert_eq!(large.base, on_full);
    assert_eq!(
        large.store().memories[0].pages,
        (6..16).collect::<Vec<u32>>()
    );
    live.store_word(PAGE, 1).await;
    assert_eq!(
        live.capture_with(&mut images, 4, u32::MAX).await.base,
        ImageBase::Full,
        "the image after a link as large as its full image is full"
    );
}

#[test]
async fn an_agent_that_restarts_after_each_image_still_writes_a_full_image_every_n_links() {
    let engine =
        Engine::new(&golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache())
            .unwrap();
    let component = Component::new(&engine, GUEST).unwrap();

    let mut bases = Vec::new();
    let mut chain: Vec<(OplogIndex, RuntimeImage)> = Vec::new();
    for capture in 0..9u64 {
        let mut agent = Agent::start(&engine, &component).await;
        let mut images = agent.images();
        if chain.is_empty() {
            // The full images hold more pages than the links, so only the link count decides.
            for page in 8..16 {
                agent.store_word(page * PAGE, page as u32).await;
            }
        } else {
            agent.restore(&mut images, &chain).await;
        }
        agent.store_word(3 * PAGE, capture as u32).await;
        let index = OplogIndex::from_u64(10 * (capture + 1));
        let image = agent.capture_with(&mut images, index.into(), 3).await;
        bases.push(image.base);
        if image.base == ImageBase::Full {
            chain = vec![(index, image)];
        } else {
            chain.truncate(1);
            chain.push((index, image));
        }
    }

    let on = |at: u64| ImageBase::Link {
        base: OplogIndex::from_u64(at),
    };
    assert_eq!(
        bases,
        vec![
            ImageBase::Full,
            on(10),
            on(10),
            on(10),
            ImageBase::Full,
            on(50),
            on(50),
            on(50),
            ImageBase::Full,
        ]
    );
}

#[test]
async fn a_capture_without_executor_memory_declines_and_a_full_image_reserves_its_base_pages() {
    let engine =
        Engine::new(&golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache())
            .unwrap();
    let component = Component::new(&engine, GUEST).unwrap();

    let mut live = Agent::start(&engine, &component).await;
    let mut images = live.images();
    for page in [2, 5, 6] {
        live.store_word(page * PAGE, page as u32).await;
    }
    let before = images.retained_bytes();

    // No memory for the copy of the state, and then none for the encoding.
    for granted in 0..2 {
        let mut calls = 0;
        let declined = images
            .capture(
                &mut live.store.as_context_mut(),
                &live.instance,
                binding(),
                2,
                0,
                |_| 0,
                0,
                0,
                |bytes| {
                    calls += 1;
                    std::future::ready((calls <= granted).then(|| MemoryGrant::inert(bytes)))
                },
            )
            .await;
        assert!(declined.is_err());
        assert_eq!(calls, granted + 1);
    }

    let mut requested = Vec::new();
    let mut pending = images
        .capture(
            &mut live.store.as_context_mut(),
            &live.instance,
            binding(),
            2,
            0,
            |_| 0,
            0,
            0,
            |bytes| {
                requested.push(bytes);
                std::future::ready(Some(MemoryGrant::inert(bytes)))
            },
        )
        .await
        .unwrap();
    // The declined captures changed nothing, so this image is still the first full image.
    assert_eq!(pending.image.base, ImageBase::Full);
    let pages = pending.image.store().memories[0].pages.clone();
    assert_eq!(pages, vec![2, 5, 6]);
    // After the encoding, the grant holds what the image holds and the pages it adds to the bases.
    let resident = (pending.image.held_bytes().unwrap() + pages.len() * PAGE) as u64;
    assert_eq!(requested.len(), 2);
    assert!(resident <= requested.iter().sum());
    assert_eq!(pending.grant.bytes(), resident);

    // Writing the image takes its bytes and the payload beside it.
    let declined = pending.reserve_write(async |_| None).await;
    assert!(declined.is_err());
    assert_eq!(pending.grant.bytes(), resident);
    let written = pending.image.serialized_len().unwrap();
    assert_eq!(written, pending.image.to_bytes().unwrap().len());
    pending
        .reserve_write(async |bytes| Some(MemoryGrant::inert(bytes)))
        .await
        .unwrap();
    assert_eq!(
        pending.grant.bytes(),
        resident + (WRITTEN_COPIES * (written + PAYLOAD_PREFIX)) as u64
    );

    images.adopt(
        &mut live.store.as_context_mut(),
        &live.instance,
        pending,
        OplogIndex::from_u64(10),
    );
    assert_eq!(
        images.retained_bytes(),
        before + (pages.len() * PAGE) as u64
    );
    assert_eq!(images.retained.bytes(), images.retained_bytes());
}

/// A guest whose state is mostly outside its memory: a large GC array and a full funcref table.
const HEAP_GUEST: &str = r#"
(component
  (core module $m
    (type $a (array (mut i8)))
    (memory 1)
    (global $big (mut (ref null $a)) (ref.null $a))
    (table $tab 4096 funcref)
    (elem declare func $f)
    (func $f)
    (func (export "init"))
    (func (export "fill")
      (global.set $big (array.new_default $a (i32.const 262144)))
      (table.fill $tab (i32.const 0) (ref.func $f) (i32.const 4096)))
    (func (export "len") (result i32) (array.len (ref.as_non_null (global.get $big)))))
  (core instance $i (instantiate $m))
  (func (export "init") (canon lift (core func $i "init")))
  (func (export "fill") (canon lift (core func $i "fill")))
  (func (export "len") (result u32) (canon lift (core func $i "len"))))
"#;

#[test]
async fn the_reservations_of_a_capture_and_a_restore_cover_the_gc_heap_and_the_tables() {
    let engine =
        Engine::new(&golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache())
            .unwrap();
    let component = Component::new(&engine, HEAP_GUEST).unwrap();

    let mut live = Agent::start(&engine, &component).await;
    let mut images = live.images();
    live.call0("fill").await;
    let gc_heap_capacity = live.store.gc_heap_capacity();
    assert!(gc_heap_capacity >= 262144);

    let mut requested = Vec::new();
    let pending = images
        .capture(
            &mut live.store.as_context_mut(),
            &live.instance,
            binding(),
            2,
            0,
            |_| 0,
            0,
            gc_heap_capacity,
            |bytes| {
                requested.push(bytes);
                std::future::ready(Some(MemoryGrant::inert(bytes)))
            },
        )
        .await
        .unwrap();
    // The first reservation is made before the state is copied, and covers the copy.
    let heap = pending.image.store().gc_heap.as_ref().unwrap();
    let tables: usize = pending
        .image
        .store()
        .tables
        .iter()
        .map(|table| table.entries.capacity() * std::mem::size_of::<Option<FuncRef>>())
        .sum();
    assert!(heap.bytes.len() >= 262144);
    assert_eq!(tables, 4096 * std::mem::size_of::<Option<FuncRef>>());
    // An agent without a heap or tables, whose memory has as many pages, reserves less by at
    // least the heap and the table entries.
    let empty_component = Component::new(&engine, GUEST).unwrap();
    let mut empty = Agent::start(&engine, &empty_component).await;
    let empty_images = empty.images();
    let mut empty_requested = Vec::new();
    empty_images
        .capture(
            &mut empty.store.as_context_mut(),
            &empty.instance,
            binding(),
            2,
            0,
            |_| 0,
            0,
            0,
            |bytes| {
                empty_requested.push(bytes);
                std::future::ready(Some(MemoryGrant::inert(bytes)))
            },
        )
        .await
        .unwrap();
    assert!(requested[0] >= empty_requested[0] + (heap.bytes.capacity() + tables) as u64);
    // Admission that cannot hold the heap declines the capture at the first reservation, which
    // comes before the state is copied.
    let heap_len = heap.bytes.len() as u64;
    let mut calls = 0;
    let declined = images
        .capture(
            &mut live.store.as_context_mut(),
            &live.instance,
            binding(),
            2,
            0,
            |_| 0,
            0,
            gc_heap_capacity,
            |bytes| {
                calls += 1;
                std::future::ready((bytes < heap_len).then(|| MemoryGrant::inert(bytes)))
            },
        )
        .await;
    assert!(declined.is_err());
    assert_eq!(calls, 1);

    let image = pending.image.clone();
    images.adopt(
        &mut live.store.as_context_mut(),
        &live.instance,
        pending,
        OplogIndex::from_u64(10),
    );
    let chain = [(OplogIndex::from_u64(10), image)];
    // A restore takes the pages and the copy of the GC heap that it hands to Wasmtime.
    let pages: usize = chain[0]
        .1
        .store()
        .memories
        .iter()
        .map(|delta| delta.pages.len())
        .sum();
    assert_eq!(
        restore_bytes(&chain),
        (2 * pages * PAGE + chain[0].1.store().gc_heap.as_ref().unwrap().bytes.len()) as u64
    );
    let mut fresh = Agent::start(&engine, &component).await;
    let mut restored = fresh.images();
    fresh.restore(&mut restored, &chain).await;
    let len = fresh
        .instance
        .get_typed_func::<(), (u32,)>(&mut fresh.store, "len")
        .unwrap()
        .call_async(&mut fresh.store, ())
        .await
        .unwrap()
        .0;
    assert_eq!(len, 262144);
}

#[test]
async fn a_capture_reserves_the_unread_stream_data_and_declines_without_memory_for_it() {
    // More than the capture takes for the small state of the guest.
    const UNREAD: usize = 64 << 20;
    let engine =
        Engine::new(&golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache())
            .unwrap();
    let component = Component::new(&engine, GUEST).unwrap();
    let mut live = Agent::start(&engine, &component).await;
    let images = live.images();
    live.store_word(2 * PAGE, 2).await;

    // Memory for the image, but not for the unread data. It is refused at the first request, which
    // comes before the state is copied.
    const IDLE_CAPTURE: usize = 0;
    const UNREAD_CAPTURE: usize = 1;
    let mut requested = [Vec::new(), Vec::new()];
    for (unread_bytes, requested) in [0, UNREAD].into_iter().zip(&mut requested) {
        let captured = images
            .capture(
                &mut live.store.as_context_mut(),
                &live.instance,
                binding(),
                2,
                0,
                |_| 0,
                unread_bytes,
                0,
                |bytes| {
                    requested.push(bytes);
                    std::future::ready((bytes < UNREAD as u64).then(|| MemoryGrant::inert(bytes)))
                },
            )
            .await;
        assert_eq!(captured.is_ok(), unread_bytes == 0);
    }

    let pending = images
        .capture(
            &mut live.store.as_context_mut(),
            &live.instance,
            binding(),
            2,
            0,
            |_| 0,
            UNREAD,
            0,
            |bytes| std::future::ready(Some(MemoryGrant::inert(bytes))),
        )
        .await
        .unwrap();
    // The caller adds the unread data after the capture, so the grant still holds memory for it.
    assert_eq!(
        pending.grant.bytes(),
        pending.resident_bytes().unwrap() + UNREAD as u64
    );
    assert_eq!(
        requested[UNREAD_CAPTURE][0],
        requested[IDLE_CAPTURE][0] + UNREAD as u64
    );

    // The guest tasks are beside the image until the caller adds them to it.
    let mut pending = pending;
    let before = pending.resident_bytes().unwrap();
    pending.guest_tasks.sets = Vec::with_capacity(1000);
    pending.guest_locals.host_pairs = Vec::with_capacity(1000);
    let sets = 1000 * std::mem::size_of::<wasmtime::snapshot::WaitableSetImage>();
    assert!(pending.resident_bytes().unwrap() >= before + (sets + 8000) as u64);
}

#[test]
async fn a_capture_reserves_the_suspended_state_before_it_copies_it() {
    const ENTRIES: usize = 100_000;
    let engine =
        Engine::new(&golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache())
            .unwrap();
    let component = Component::new(&engine, GUEST).unwrap();
    let mut live = Agent::start(&engine, &component).await;
    let images = live.images();

    let mut first_requests = Vec::new();
    for entries in [0, ENTRIES] {
        let table = live.store.concurrent_resource_table().unwrap();
        #[allow(clippy::disallowed_methods)]
        for _ in 0..entries {
            table.push(()).unwrap();
        }
        let mut requested = Vec::new();
        let refused = images
            .capture(
                &mut live.store.as_context_mut(),
                &live.instance,
                binding(),
                2,
                0,
                |_| 0,
                0,
                0,
                |bytes| {
                    requested.push(bytes);
                    std::future::ready(None)
                },
            )
            .await;
        assert!(refused.is_err());
        assert_eq!(requested.len(), 1);
        first_requests.push(requested[0]);
    }
    // The largest record of one entry, with its identifier for the embedder.
    let record = std::mem::size_of::<wasmtime::snapshot::HostEndImage>()
        + std::mem::size_of::<Option<u64>>();
    assert!(first_requests[1] >= first_requests[0] + (ENTRIES * record) as u64);
}

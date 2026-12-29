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
use crate::durable_host::runtime_image::codec::{FORMAT_VERSION, PAGE};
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
        let bytes = AgentImages::initial_bytes(&mut self.store.as_context_mut(), &self.instance);
        AgentImages::after_initializer(
            &mut self.store.as_context_mut(),
            &self.instance,
            MemoryGrant::inert(bytes),
        )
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
        let pending = images
            .capture(
                &mut self.store.as_context_mut(),
                &self.instance,
                binding(),
                links_per_full,
                async |bytes| Some(MemoryGrant::inert(bytes)),
            )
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
    let full_pages = full.memories[0].pages.clone();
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
    assert_eq!(first_link.memories[0].pages, vec![5, 17]);

    // The next link is on the full image too, and also holds the pages of the link before it.
    live.store_word(3 * PAGE, 31).await;
    let second_link = live.capture(&mut images, 30).await;
    assert_eq!(second_link.base, on_full);
    assert_eq!(second_link.memories[0].pages, vec![3, 5, 17]);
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
    let restored_image = restored
        .restore(
            &mut fresh.store.as_context_mut(),
            &fresh.instance,
            &chain,
            &HashMap::new(),
            1 << 30,
            MemoryGrant::inert(0),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(restored_image.dropped.is_empty());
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
    assert_eq!(link.memories[0].pages, vec![3, 5, 7, 17]);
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
    assert_eq!(large.memories[0].pages, (6..16).collect::<Vec<u32>>());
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
            images
                .restore(
                    &mut agent.store.as_context_mut(),
                    &agent.instance,
                    &chain,
                    &HashMap::new(),
                    1 << 30,
                    MemoryGrant::inert(0),
                )
                .await
                .unwrap()
                .unwrap();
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

    let declined = images
        .capture(
            &mut live.store.as_context_mut(),
            &live.instance,
            binding(),
            2,
            async |_| None,
        )
        .await;
    assert!(declined.is_err());

    let mut requested = 0;
    let pending = images
        .capture(
            &mut live.store.as_context_mut(),
            &live.instance,
            binding(),
            2,
            async |bytes| {
                requested = bytes;
                Some(MemoryGrant::inert(bytes))
            },
        )
        .await
        .unwrap();
    // The declined capture changed nothing, so this image is still the first full image.
    assert_eq!(pending.image.base, ImageBase::Full);
    let pages = pending.image.memories[0].pages.clone();
    assert_eq!(pages, vec![2, 5, 6]);
    let encoded: usize = pending.image.memories.iter().map(|d| d.xored.len()).sum();
    assert!(pending.grant.bytes() <= requested);
    assert!(pending.grant.bytes() >= (encoded + pages.len() * PAGE) as u64);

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

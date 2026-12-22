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
    wasm_hash: Hash,
}

impl Agent {
    async fn start(engine: &Engine, component: &Component, wat: &str) -> Agent {
        let mut store = Store::new(engine, ());
        store.set_fuel(u64::MAX).unwrap();
        store.epoch_deadline_async_yield_and_update(1);
        let instance = Linker::new(engine)
            .instantiate_async(&mut store, component)
            .await
            .unwrap();
        let mut agent = Agent {
            store,
            instance,
            wasm_hash: Hash::new(blake3::hash(wat.as_bytes())),
        };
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
        AgentImages::after_initializer(
            &mut self.store.as_context_mut(),
            &self.instance,
            self.wasm_hash,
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
async fn a_chain_of_a_full_image_and_links_restores_after_the_initializer() {
    let engine =
        Engine::new(&golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache())
            .unwrap();
    let component = Component::new(&engine, GUEST).unwrap();

    let mut live = Agent::start(&engine, &component, GUEST).await;
    let mut images = live.images();
    // The agent writes the initializer's word back to zero: a full image must still carry it,
    // because a restore starts from the initializer's bytes, not from zeros.
    live.store_word(PAGE, 0).await;
    live.store_word(3 * PAGE, 30).await;
    let full = live.capture(&mut images, 10).await;
    assert_eq!(full.base, ImageBase::Full);
    let full_pages = full.memories[0].pages.clone();
    assert_eq!(full_pages, vec![1, 3]);

    // A link stores only the pages written since the full image, including a grown page.
    live.store_word(5 * PAGE, 50).await;
    live.call0("grow").await;
    live.store_word(17 * PAGE, 170).await;
    let first_link = live.capture(&mut images, 20).await;
    assert_eq!(
        first_link.base,
        ImageBase::Link {
            base: OplogIndex::from_u64(10)
        }
    );
    assert_eq!(first_link.memories[0].pages, vec![5, 17]);

    live.store_word(3 * PAGE, 31).await;
    let second_link = live.capture(&mut images, 30).await;
    assert_eq!(second_link.memories[0].pages, vec![3]);
    // After two links the next image is full again.
    live.store_word(5 * PAGE, 51).await;
    let next = live.capture(&mut images, 40).await;
    assert_eq!(next.base, ImageBase::Full);
    let count = live.count().await;

    let chain = [
        (OplogIndex::from_u64(10), full),
        (OplogIndex::from_u64(20), first_link),
        (OplogIndex::from_u64(30), second_link),
    ];
    let mut fresh = Agent::start(&engine, &component, GUEST).await;
    let mut restored = fresh.images();
    let dropped = restored
        .restore(
            &mut fresh.store.as_context_mut(),
            &fresh.instance,
            &chain,
            &HashMap::new(),
            1 << 30,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(dropped.is_empty());
    assert_eq!(fresh.load(PAGE).await, 0);
    assert_eq!(fresh.load(3 * PAGE).await, 31);
    assert_eq!(fresh.load(5 * PAGE).await, 50);
    assert_eq!(fresh.load(17 * PAGE).await, 170);
    assert_eq!(fresh.count().await, count - 1);

    // The restored chain already holds two links, so the restored agent's next image is full,
    // and the one after it is a link on that image.
    fresh.store_word(7 * PAGE, 70).await;
    let full_again = fresh.capture(&mut restored, 50).await;
    assert_eq!(full_again.base, ImageBase::Full);
    fresh.store_word(9 * PAGE, 90).await;
    let link = fresh.capture(&mut restored, 60).await;
    assert_eq!(
        link.base,
        ImageBase::Link {
            base: OplogIndex::from_u64(50)
        }
    );
    assert_eq!(link.memories[0].pages, vec![9]);
}

#[test]
async fn a_chain_never_grows_past_what_a_restore_reads() {
    let engine =
        Engine::new(&golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache())
            .unwrap();
    let component = Component::new(&engine, GUEST).unwrap();
    let mut live = Agent::start(&engine, &component, GUEST).await;
    let mut images = live.images();

    let mut bases = Vec::new();
    for index in 1..=(MAX_CHAIN_LEN as u64 + 1) {
        live.store_word(PAGE, index as u32).await;
        bases.push(live.capture_with(&mut images, index, u32::MAX).await.base);
    }
    assert_eq!(bases[0], ImageBase::Full);
    assert!(
        bases[1..MAX_CHAIN_LEN]
            .iter()
            .all(|base| matches!(base, ImageBase::Link { .. })),
        "the full image takes {} links",
        MAX_CHAIN_LEN - 1
    );
    assert_eq!(
        bases[MAX_CHAIN_LEN],
        ImageBase::Full,
        "the image after the longest chain that a restore reads is full"
    );
}

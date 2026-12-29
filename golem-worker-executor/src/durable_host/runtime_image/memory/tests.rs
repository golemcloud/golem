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
use wasmtime::component::{Component, Instance, Linker};
use wasmtime::{Engine, Memory, Store};

/// A memory of 32 pages whose pages 1 to 3 are a data image of the bytes 7.
const MEMORY: &str = r#"
(component
  (core module $m
    (memory 2)
    (data (i32.const 4096) "\07\07\07\07")
    (data (i32.const 8192) "\07\07\07\07")
    (data (i32.const 12288) "\07\07\07\07")
    (func (export "store") (param i32 i32) (i32.store (local.get 0) (local.get 1)))
    (func (export "grow") (drop (memory.grow (i32.const 1))))
    (func (export "load") (param i32) (result i32) (i32.load (local.get 0))))
  (core instance $i (instantiate $m))
  (func (export "store") (param "a" u32) (param "v" u32) (canon lift (core func $i "store")))
  (func (export "grow") (canon lift (core func $i "grow")))
  (func (export "load") (param "a" u32) (result u32) (canon lift (core func $i "load"))))
"#;

async fn start(engine: &Engine, component: &Component) -> (Store<()>, Instance, Memory) {
    let mut store = Store::new(engine, ());
    store.set_fuel(u64::MAX).unwrap();
    store.epoch_deadline_async_yield_and_update(1);
    let instance = Linker::new(engine)
        .instantiate_async(&mut store, component)
        .await
        .unwrap();
    let core = instance.snapshot_core_instances(&mut store)[0];
    let memory = core.snapshot_memories(&mut store)[0].1;
    (store, instance, memory)
}

async fn store_word(store: &mut Store<()>, instance: &Instance, address: usize, value: u32) {
    instance
        .get_typed_func::<(u32, u32), ()>(&mut *store, "store")
        .unwrap()
        .call_async(&mut *store, (address as u32, value))
        .await
        .unwrap();
}

async fn grow(store: &mut Store<()>, instance: &Instance) {
    instance
        .get_typed_func::<(), ()>(&mut *store, "grow")
        .unwrap()
        .call_async(&mut *store, ())
        .await
        .unwrap();
}

fn initial(store: &Store<()>, memory: &Memory) -> MemoryBase {
    let plan = InitialPlan::new(
        memory.data(store),
        memory
            .snapshot_data_image(store)
            .map_err(|error| error.to_string()),
    );
    MemoryBase::initial(memory.data(store), plan)
}

#[test]
async fn agents_share_the_data_image_but_not_the_pages_their_guests_wrote() {
    let engine =
        Engine::new(&golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache())
            .unwrap();
    let component = Component::new(&engine, MEMORY).unwrap();

    // The first agent writes a data page, a zero page and a page that it grew before its base
    // is taken.
    let (mut first, first_instance, first_memory) = start(&engine, &component).await;
    store_word(&mut first, &first_instance, 2 * PAGE, 99).await;
    store_word(&mut first, &first_instance, 5 * PAGE, 55).await;
    grow(&mut first, &first_instance).await;
    store_word(&mut first, &first_instance, 40 * PAGE, 40).await;
    let first_base = initial(&first, &first_memory);

    let (mut second, second_instance, second_memory) = start(&engine, &component).await;
    store_word(&mut second, &second_instance, 3 * PAGE + 8, 33).await;
    let second_base = initial(&second, &second_memory);
    // Where the pagemap can be read, a base copies only the pages that the pagemap lists, and
    // the candidates hold at least the written page. A host page larger than 4 KiB lists its
    // neighbours too, and a zero page that was only read may count as written. Where Wasmtime
    // gives the data image, both bases read the one image that the module keeps.
    let tracks = second_base.candidates(second_memory.data(&second));
    if let Some(candidates) = &tracks {
        assert!(candidates.contains(&3), "candidates {candidates:?}");
        for page in second_base.pages.keys() {
            assert!(
                candidates.contains(page),
                "page {page}, candidates {candidates:?}"
            );
        }
        if let (Under::DataImage(Some(first_image)), Under::DataImage(Some(second_image))) =
            (&first_base.under, &second_base.under)
        {
            assert_eq!(first_image.bytes().as_ptr(), second_image.bytes().as_ptr());
        }
    }

    // Each base holds the bytes of its own memory, with tracking and with the copy of every page
    // that a host without a readable pagemap takes.
    let first_copy = MemoryBase::copy(first_memory.data(&first));
    let second_copy = MemoryBase::copy(second_memory.data(&second));
    assert_eq!(second_copy.candidates(second_memory.data(&second)), None);
    for (base, memory) in [
        (&first_base, first_memory.data(&first)),
        (&second_base, second_memory.data(&second)),
        (&first_copy, first_memory.data(&first)),
        (&second_copy, second_memory.data(&second)),
    ] {
        assert_eq!(base.byte_len(), memory.len());
        for page in 0..memory.len() / PAGE {
            assert_eq!(base.page(page), memory.page(page), "page {page}");
        }
    }
    assert_eq!(
        second_base.page(2)[0],
        7,
        "the second agent did not write page 2"
    );
    assert_eq!(
        second_base.page(5)[0],
        0,
        "the second agent did not write page 5"
    );

    // A base keeps its bytes when the guest writes on, and takes the pages it is updated with.
    store_word(&mut second, &second_instance, 4 * PAGE, 44).await;
    let mut next = second_base.clone();
    assert_eq!(next.page(4)[0], 0);
    if tracks.is_some() {
        let candidates = next.candidates(second_memory.data(&second)).unwrap();
        assert!(
            candidates.contains(&3) && candidates.contains(&4),
            "candidates {candidates:?}"
        );
    }
    next.update(second_memory.data(&second), &[4]);
    assert_eq!(next.page(4)[0], 44);
    assert_eq!(second_base.page(4)[0], 0);

    // The second agent grows over the page that the first agent grew and wrote.
    grow(&mut second, &second_instance).await;
    next.update(second_memory.data(&second), &[]);
    assert_eq!(next.byte_len(), 48 * PAGE);
    assert_eq!(
        next.page(40),
        second_memory.data(&second).page(40),
        "a grown page is zero in the base, whatever another agent wrote there"
    );
}

#[test]
async fn a_memory_that_instantiation_wrote_has_no_data_image_and_its_base_keeps_the_writes() {
    let mut config = golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache();
    config.memory_init_cow(false);
    let engine = Engine::new(&config).unwrap();
    let component = Component::new(&engine, MEMORY).unwrap();
    let (mut store, instance, memory) = start(&engine, &component).await;
    store_word(&mut store, &instance, 5 * PAGE, 55).await;
    assert!(matches!(memory.snapshot_data_image(&store), Ok(None)));
    let base = initial(&store, &memory);

    // Where the pagemap can be read, the base reads no image and keeps the pages that
    // instantiation wrote as pages of its own; only a host without a pagemap copies every page.
    if super::written_pages(memory.data(&store)).is_some() {
        assert!(matches!(base.under, Under::DataImage(None)));
        for page in [1, 2, 3, 5] {
            assert!(base.pages.contains_key(&page), "page {page}");
        }
    }
    let data = memory.data(&store);
    for page in 0..data.len() / PAGE {
        assert_eq!(base.page(page), data.page(page), "page {page}");
    }
    assert_eq!(base.page(2)[0], 7);
}

#[test]
async fn a_memory_that_moved_on_growth_before_its_base_keeps_the_module_image_and_every_page() {
    // A reservation of exactly the initial two Wasm pages makes the first growth move the memory.
    let mut config = golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache();
    config
        .memory_reservation(2 * 65536)
        .memory_reservation_for_growth(0)
        .memory_guard_size(0)
        .memory_may_move(true);
    let engine = Engine::new(&config).unwrap();
    let component = Component::new(&engine, MEMORY).unwrap();
    let (mut store, instance, memory) = start(&engine, &component).await;
    store_word(&mut store, &instance, 5 * PAGE, 55).await;
    // Whether the module has an image depends on the host (Wasmtime keeps in-memory data in a
    // memfd on Linux only), but the growth must not change it.
    let has_image = memory.snapshot_data_image(&store).unwrap().is_some();
    let before = memory.data_ptr(&store);
    grow(&mut store, &instance).await;
    assert_ne!(
        memory.data_ptr(&store),
        before,
        "the growth moved the memory"
    );
    assert_eq!(
        memory.snapshot_data_image(&store).unwrap().is_some(),
        has_image
    );
    let base = initial(&store, &memory);

    // The move copied every page into a new mapping, so the pagemap lists them all, and the base
    // reads the module's image, if any, under them; only a host without a pagemap copies every
    // page.
    if let Some(candidates) = super::written_pages(memory.data(&store)) {
        assert!(matches!(&base.under, Under::DataImage(image) if image.is_some() == has_image));
        for page in [1, 2, 3, 5] {
            assert!(candidates.contains(&page), "candidates {candidates:?}");
        }
    }
    let data = memory.data(&store);
    assert_eq!(base.byte_len(), 3 * 65536);
    for page in 0..data.len() / PAGE {
        assert_eq!(base.page(page), data.page(page), "page {page}");
    }
    assert_eq!(base.page(2)[0], 7);
    assert_eq!(base.page(5)[0], 55);
}

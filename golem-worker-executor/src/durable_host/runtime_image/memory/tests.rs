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

#[test]
async fn agents_share_the_data_image_but_not_the_pages_their_guests_wrote() {
    let engine =
        Engine::new(&golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache())
            .unwrap();
    let component = Component::new(&engine, MEMORY).unwrap();
    let key = (Hash::new(blake3::hash(b"shared-data-image")), 0, 0);

    // The first agent writes a data page, a zero page and a page that it grew before its base
    // is taken, so the shared copy holds bytes that are not the data image's.
    let (mut first, first_instance, first_memory) = start(&engine, &component).await;
    store_word(&mut first, &first_instance, 2 * PAGE, 99).await;
    store_word(&mut first, &first_instance, 5 * PAGE, 55).await;
    grow(&mut first, &first_instance).await;
    store_word(&mut first, &first_instance, 40 * PAGE, 40).await;
    let first_base = MemoryBase::initial(key, first_memory.data(&first));

    let (mut second, second_instance, second_memory) = start(&engine, &component).await;
    store_word(&mut second, &second_instance, 3 * PAGE + 8, 33).await;
    let second_base = MemoryBase::initial(key, second_memory.data(&second));
    // Where the pagemap can be read, the agents share one copy, and the candidates hold at least
    // the written page. A host page larger than 4 KiB lists its neighbours too, and a zero page
    // that was only read may count as written.
    let tracks = second_base.candidates(second_memory.data(&second));
    if let Some(candidates) = &tracks {
        assert!(Arc::ptr_eq(&first_base.shared, &second_base.shared));
        assert!(candidates.contains(&3), "candidates {candidates:?}");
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
        "a grown page is zero in the base, whatever the first agent wrote there"
    );
}

#[cfg(unix)]
#[test]
fn callers_that_miss_the_cache_at_the_same_time_share_one_copy() {
    const CALLERS: usize = 8;
    const PAGES: usize = 64;
    // SAFETY: `sysconf` has no preconditions.
    let host_page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let len = PAGES * PAGE.max(host_page);
    let data: Vec<u8> = (0..len).map(|i| (i / PAGE) as u8 | 1).collect();
    let mut file = tempfile::tempfile().unwrap();
    std::io::Write::write_all(&mut file, &data).unwrap();
    let key = (Hash::new(blake3::hash(b"concurrent-shared-copy")), 0, 0);
    let barrier = std::sync::Barrier::new(CALLERS);

    let bases: Vec<(MemoryBase, bool)> = std::thread::scope(|scope| {
        let callers: Vec<_> = (0..CALLERS)
            .map(|caller| {
                let (file, data, barrier) = (&file, &data, &barrier);
                scope.spawn(move || {
                    // SAFETY: a fresh private mapping of a file this test owns; it is unmapped
                    // below before the thread ends.
                    let ptr = unsafe {
                        libc::mmap(
                            std::ptr::null_mut(),
                            len,
                            libc::PROT_READ | libc::PROT_WRITE,
                            libc::MAP_PRIVATE,
                            std::os::fd::AsRawFd::as_raw_fd(file),
                            0,
                        )
                    };
                    assert_ne!(ptr, libc::MAP_FAILED);
                    // SAFETY: the mapping is `len` bytes long and lives until the munmap below.
                    let memory = unsafe { std::slice::from_raw_parts_mut(ptr.cast::<u8>(), len) };
                    // Each caller writes its own page, as an initializer does.
                    memory[caller * PAGE] = 0xf0 + caller as u8;
                    let tracks = written_pages(memory).is_some();
                    barrier.wait();
                    let base = MemoryBase::initial(key, memory);
                    let mut expected = data.clone();
                    expected[caller * PAGE] = 0xf0 + caller as u8;
                    for page in 0..len / PAGE {
                        assert_eq!(base.page(page), expected.page(page), "page {page}");
                    }
                    // SAFETY: unmaps the mapping created above; `memory` is not used afterwards.
                    assert_eq!(unsafe { libc::munmap(ptr, len) }, 0);
                    (base, tracks)
                })
            })
            .collect();
        callers
            .into_iter()
            .map(|caller| caller.join().unwrap())
            .collect()
    });

    if bases.iter().all(|(_, tracks)| *tracks) {
        let (first, _) = &bases[0];
        for (base, _) in &bases[1..] {
            assert!(
                Arc::ptr_eq(&first.shared, &base.shared),
                "every caller holds the one shared copy"
            );
        }
    }
}

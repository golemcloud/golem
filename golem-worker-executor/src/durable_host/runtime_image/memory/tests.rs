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
use crate::durable_host::runtime_image::codec::PAGE;
use test_r::test;
use wasmtime::component::{Component, Linker};
use wasmtime::{Engine, Store};

const MEMORY: &str = r#"
(component
  (core module $m
    (memory 2)
    (data (i32.const 8) "\2a")
    (func (export "store") (param i32 i32) (i32.store (local.get 0) (local.get 1)))
    (func (export "load") (param i32) (result i32) (i32.load (local.get 0))))
  (core instance $i (instantiate $m))
  (func (export "store") (param "a" u32) (param "v" u32) (canon lift (core func $i "store")))
  (func (export "load") (param "a" u32) (result u32) (canon lift (core func $i "load"))))
"#;

#[test]
async fn a_mapped_base_keeps_the_bytes_and_lists_only_pages_written_since() {
    let engine =
        Engine::new(&golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache())
            .unwrap();
    let component = Component::new(&engine, MEMORY).unwrap();
    let mut store = Store::new(&engine, ());
    store.set_fuel(u64::MAX).unwrap();
    store.epoch_deadline_async_yield_and_update(1);
    let instance = Linker::new(&engine)
        .instantiate_async(&mut store, &component)
        .await
        .unwrap();
    let write = instance
        .get_typed_func::<(u32, u32), ()>(&mut store, "store")
        .unwrap();
    let load = instance
        .get_typed_func::<(u32,), (u32,)>(&mut store, "load")
        .unwrap();
    write
        .call_async(&mut store, (3 * PAGE as u32, 77))
        .await
        .unwrap();

    let core = instance.snapshot_core_instances(&mut store)[0];
    let memory = core.snapshot_memories(&mut store)[0].1;
    let base = MemoryBase::new(memory.data(&store)).unwrap();
    assert_eq!(base.bytes(), memory.data(&store));
    base.map(&mut store, &memory).unwrap();
    assert_eq!(load.call_async(&mut store, (8,)).await.unwrap().0, 42);
    assert_eq!(
        load.call_async(&mut store, (3 * PAGE as u32,))
            .await
            .unwrap()
            .0,
        77
    );

    write
        .call_async(&mut store, (5 * PAGE as u32 + 4, 9))
        .await
        .unwrap();
    let current = memory.data(&store);
    if cfg!(target_os = "linux") {
        assert_eq!(base.candidates(current), Some(vec![5]));
    } else {
        assert_eq!(base.candidates(current), None);
    }
    // The base keeps the bytes it was made from.
    assert_eq!(base.bytes()[5 * PAGE + 4], 0);
    assert_eq!(base.bytes()[3 * PAGE], 77);
}

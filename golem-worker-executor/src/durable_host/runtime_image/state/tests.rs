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
use wasmtime::AsContextMut;
use wasmtime::component::{Component, Linker};
use wasmtime::{Engine, Store};

/// A guest whose state lives outside its memory too: a mutable global, a funcref table that
/// grows and changes, a dropped passive data segment, a struct referenced from a global, and a
/// handle of its own resource.
const STATE: &str = r#"
(component
  (type $g (resource (rep i32)))
  (core func $gnew (canon resource.new $g))
  (core func $grep (canon resource.rep $g))
  (core module $m
    (import "" "gnew" (func $gnew (param i32) (result i32)))
    (import "" "grep" (func $grep (param i32) (result i32)))
    (type $t (func (result i32)))
    (type $s (struct (field i32)))
    (memory 1)
    (global $counter (mut i32) (i32.const 0))
    (global $boxed (mut anyref) (ref.null any))
    (global $handle (mut i32) (i32.const 0))
    (table $tab 1 funcref)
    (elem (table $tab) (i32.const 0) func $one)
    (elem declare func $two $three)
    (data $d "\07")
    (func $one (result i32) i32.const 1)
    (func $two (result i32) i32.const 2)
    (func $three (result i32) i32.const 3)
    (func (export "mutate")
      (global.set $counter (i32.const 40))
      (global.set $boxed (struct.new $s (i32.const 500)))
      (global.set $handle (call $gnew (i32.const 6000)))
      (drop (table.grow $tab (ref.func $three) (i32.const 2)))
      (table.set $tab (i32.const 0) (ref.func $two))
      (i32.store (i32.const 64) (i32.const 70000))
      data.drop $d)
    (func (export "read") (result i32)
      (i32.add
        (i32.add
          (i32.add (global.get $counter) (i32.load (i32.const 64)))
          (struct.get $s 0 (ref.cast (ref $s) (global.get $boxed))))
        (i32.add
          (call $grep (global.get $handle))
          (i32.add
            (i32.mul (table.size $tab) (i32.const 100000))
            (i32.add
              (call_indirect (type $t) (i32.const 0))
              (call_indirect (type $t) (i32.const 2)))))))
    (func (export "init-data") (result i32)
      (memory.init $d (i32.const 0) (i32.const 0) (i32.const 1))
      (i32.load8_u (i32.const 0))))
  (core instance $i (instantiate $m (with "" (instance
    (export "gnew" (func $gnew))
    (export "grep" (func $grep))))))
  (func (export "mutate") (canon lift (core func $i "mutate")))
  (func (export "read") (result u32) (canon lift (core func $i "read")))
  (func (export "init-data") (result u32) (canon lift (core func $i "init-data"))))
"#;

/// What `read` returns after `mutate`, computed by hand: the counter, the stored word, the
/// struct field, the resource rep, three table entries, and `two` plus `three` from the table.
const MUTATED: u32 = 40 + 70000 + 500 + 6000 + 300000 + 2 + 3;

fn engine() -> Engine {
    Engine::new(&golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache()).unwrap()
}

async fn instantiate(engine: &Engine, component: &Component) -> (Store<()>, Instance) {
    let mut store = Store::new(engine, ());
    store.set_fuel(u64::MAX).unwrap();
    store.epoch_deadline_async_yield_and_update(1);
    let instance = Linker::new(engine)
        .instantiate_async(&mut store, component)
        .await
        .unwrap();
    (store, instance)
}

async fn call(store: &mut Store<()>, instance: &Instance, name: &str) -> wasmtime::Result<u32> {
    let func = instance.get_func(&mut *store, name).unwrap();
    let mut results = vec![wasmtime::component::Val::Bool(false); func.ty(&*store).results().len()];
    func.call_async(&mut *store, &[], &mut results).await?;
    Ok(match results.first() {
        Some(wasmtime::component::Val::U32(v)) => *v,
        _ => 0,
    })
}

#[test]
async fn the_state_outside_memory_restores_into_a_fresh_instance() {
    let engine = engine();
    let component = Component::new(&engine, STATE).unwrap();
    let (mut live, instance) = instantiate(&engine, &component).await;
    call(&mut live, &instance, "mutate").await.unwrap();
    assert_eq!(call(&mut live, &instance, "read").await.unwrap(), MUTATED);

    let captured = capture(&mut live.as_context_mut(), &instance, 0, |_| 0)
        .await
        .unwrap();
    assert!(captured.host_handles.is_empty());
    assert_eq!(captured.dropped_segments.len(), 1);
    assert!(captured.gc_heap.is_some());
    let memories: Vec<_> = captured
        .memories
        .iter()
        .map(|(position, index, memory)| (*position, *index, memory.data(&live).to_vec()))
        .collect();

    let (mut fresh, restored) = instantiate(&engine, &component).await;
    for (position, index, bytes) in &memories {
        let core = restored.snapshot_core_instances(&mut fresh)[*position as usize];
        let (_, memory) = core
            .snapshot_memories(&mut fresh)
            .into_iter()
            .find(|(i, _)| i == index)
            .unwrap();
        memory.data_mut(&mut fresh).copy_from_slice(bytes);
    }
    let image = StateImage {
        globals: &captured.globals,
        tables: &captured.tables,
        dropped_segments: &captured.dropped_segments,
        gc_heap: captured.gc_heap.as_ref(),
        handles: &captured.handles,
    };
    let dropped = restore(
        &mut fresh.as_context_mut(),
        &restored,
        &image,
        &HashMap::new(),
    )
    .await
    .unwrap();
    assert!(dropped.is_empty());

    assert_eq!(call(&mut fresh, &restored, "read").await.unwrap(), MUTATED);
    // The dropped data segment stays dropped: `memory.init` traps.
    assert!(call(&mut fresh, &restored, "init-data").await.is_err());
}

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

//! Capture and restore of the Wasm state of a component instance, except the bytes of its linear
//! memories: globals, tables, dropped segments, the GC heap, the handle tables and the guest tasks
//! that wait in their async callback.
//!
//! A capture reads the state through the Wasmtime fork's `snapshot` API, without calling the
//! guest. A restore writes it into a fresh instance of the same component. A restore that fails
//! after its first write leaves the instance broken, and the caller drops it.

use super::codec::{
    Decline, DroppedSegments, FuncRef, GcHeapImage, GlobalImage, GlobalValue, HandleSlot,
    InstanceHandles, TableImage, TypeKey,
};
use super::suspended;
use std::collections::HashMap;
use wasmtime::component::{Instance, TaskGroupId};
use wasmtime::snapshot::{
    self, FuncRefId, FuncRefIds, HandleInfo, HandleTablesImage, SuspendedImage, SuspendedLocals,
};
use wasmtime::{HeapTopType, Memory, Mutability, Ref, RefType, StoreContextMut, Val, ValType};

/// The captured state of an instance, and its memories, which the caller encodes.
pub struct CapturedState {
    /// Each defined memory, by core instance position and memory index.
    pub memories: Vec<(u32, u32, Memory)>,
    pub globals: Vec<GlobalImage>,
    pub tables: Vec<TableImage>,
    pub dropped_segments: Vec<DroppedSegments>,
    pub gc_heap: Option<GcHeapImage>,
    pub handles: Vec<InstanceHandles>,
    /// Each held `own` handle of a host-defined resource. The caller records how to recreate it.
    pub host_handles: Vec<HandleInfo>,
    /// The waiting guest tasks, and what only this Store knows of them.
    pub guest_tasks: SuspendedImage,
    pub guest_locals: SuspendedLocals,
}

/// The state a restore writes, without memories.
pub struct StateImage<'a> {
    pub globals: &'a [GlobalImage],
    pub tables: &'a [TableImage],
    pub dropped_segments: &'a [DroppedSegments],
    pub gc_heap: Option<&'a GcHeapImage>,
    pub handles: &'a [InstanceHandles],
}

/// An allowance for the parts of a capture whose length only the copy tells: the dropped
/// segments, the handle tables, and the function and type lists of the GC heap, which hold one
/// entry for each distinct function or type that the heap refers to. A capture reserves what the
/// copy holds beyond the bound before it allocates anything else.
const STATE_ALLOWANCE: usize = 4 << 20;

/// A bound of the executor memory that [`capture`] copies from `instance`, read before the copy:
/// the GC heap, which is at most `gc_heap_capacity` bytes, the entries of every table, the
/// globals, the guest tasks with what they wait for, and [`STATE_ALLOWANCE`] for the rest.
pub fn copy_bound<T: Send>(
    store: &mut StoreContextMut<'_, T>,
    instance: &Instance,
    gc_heap_capacity: usize,
) -> usize {
    let mut table_entries = 0;
    let mut globals = 0;
    for core in instance.snapshot_core_instances(&mut *store) {
        for (_, table) in core.snapshot_tables(&mut *store) {
            table_entries += table.size(&*store) as usize;
        }
        globals += core.snapshot_globals(&mut *store).len();
    }
    // Each task, waitable set, host call and end of a stream or future has an entry of its own.
    let suspended_entries = store
        .concurrent_resource_table()
        .map_or(0, |table| table.iter_mut().count());
    gc_heap_capacity
        + table_entries * std::mem::size_of::<Option<FuncRef>>()
        + globals * std::mem::size_of::<GlobalImage>()
        + suspended_entries * suspended::SUSPENDED_ENTRY_BYTES
        + STATE_ALLOWANCE
}

impl CapturedState {
    /// The bytes that the copied state holds, by the capacity of its buffers.
    pub fn held_bytes(&self) -> usize {
        use std::mem::size_of;
        let tables: usize = self
            .tables
            .iter()
            .map(|table| table.entries.capacity() * size_of::<Option<FuncRef>>())
            .sum();
        let dropped: usize = self
            .dropped_segments
            .iter()
            .map(|dropped| (dropped.data.capacity() + dropped.elements.capacity()) * 4)
            .sum();
        let gc_heap = self.gc_heap.as_ref().map_or(0, |heap| {
            heap.bytes.capacity()
                + heap.func_refs.capacity() * size_of::<Option<FuncRef>>()
                + heap.types.capacity() * size_of::<(u32, TypeKey)>()
        });
        let handles: usize = self
            .handles
            .iter()
            .map(|handles| handles.slots.capacity() * size_of::<HandleSlot>())
            .sum();
        self.memories.capacity() * size_of::<(u32, u32, Memory)>()
            + self.globals.capacity() * size_of::<GlobalImage>()
            + tables
            + self.tables.capacity() * size_of::<TableImage>()
            + dropped
            + self.dropped_segments.capacity() * size_of::<DroppedSegments>()
            + gc_heap
            + handles
            + self.handles.capacity() * size_of::<InstanceHandles>()
            + self.host_handles.capacity() * size_of::<HandleInfo>()
            + suspended::suspended_bytes(&self.guest_tasks, &self.guest_locals)
    }
}

/// Captures the state of `instance`, whose guest tasks must all wait in their async callback.
/// `host_futures` counts the futures that the executor itself has in the Store, and `rank` orders
/// the guest tasks by their task group. The GC heap is imaged as it is, dead
/// objects included: a collection here is not in the oplog, and it would change how the live
/// heap grows after it compared with a restore or a replay.
pub async fn capture<T: Send, K: Ord>(
    store: &mut StoreContextMut<'_, T>,
    instance: &Instance,
    host_futures: usize,
    rank: impl FnMut(TaskGroupId) -> K,
) -> Result<CapturedState, Decline> {
    let (handle_tables, guest_tasks, guest_locals) = instance
        .capture_suspended(&mut *store, host_futures, rank)
        .map_err(decline)?;
    let ids = instance.snapshot_func_ref_ids(&mut *store);
    let gc_heap = instance
        .snapshot_gc_heap(&mut *store, &ids)
        .map_err(decline)?
        .map(gc_heap_image);

    let mut memories = Vec::new();
    let mut globals = Vec::new();
    let mut tables = Vec::new();
    let mut dropped_segments = Vec::new();
    for (position, core) in instance
        .snapshot_core_instances(&mut *store)
        .into_iter()
        .enumerate()
    {
        let position = position as u32;
        for (index, memory) in core.snapshot_memories(&mut *store) {
            memories.push((position, index, memory));
        }
        for (index, global) in core.snapshot_globals(&mut *store) {
            if let Some(value) = global_value(store, &ids, &global)? {
                globals.push(GlobalImage {
                    instance: position,
                    index,
                    value,
                });
            }
        }
        for (index, table) in core.snapshot_tables(&mut *store) {
            tables.push(TableImage {
                instance: position,
                index,
                entries: table_entries(store, &ids, &table)?,
            });
        }
        let dropped = core
            .snapshot_dropped_segments(&mut *store)
            .map_err(decline)?;
        if !dropped.data.is_empty() || !dropped.elements.is_empty() {
            dropped_segments.push(DroppedSegments {
                instance: position,
                data: dropped.data,
                elements: dropped.elements,
            });
        }
    }

    let host_handles = instance
        .handle_infos(&mut *store, &handle_tables)
        .map_err(decline)?
        .into_iter()
        .filter(|info| info.ty.is_host_defined())
        .collect();
    Ok(CapturedState {
        memories,
        globals,
        tables,
        dropped_segments,
        gc_heap,
        handles: handle_tables
            .instances
            .into_iter()
            .map(|table| InstanceHandles {
                backpressure: table.backpressure,
                next_free: table.next_free,
                slots: table
                    .slots
                    .into_iter()
                    .map(|slot| match slot {
                        snapshot::HandleSlot::Free { next } => HandleSlot::Free { next },
                        snapshot::HandleSlot::Own { table, rep } => HandleSlot::Own { table, rep },
                    })
                    .collect(),
            })
            .collect(),
        host_handles,
        guest_tasks,
        guest_locals,
    })
}

/// The `own` handles of host-defined resources that `instance` holds now.
pub fn held_host_handles<T>(
    store: &mut StoreContextMut<'_, T>,
    instance: &Instance,
) -> Result<Vec<HandleInfo>, String> {
    let tables = instance
        .capture_handle_tables(&mut *store)
        .map_err(|error| format!("{error:#}"))?;
    Ok(instance
        .handle_infos(&mut *store, &tables)
        .map_err(|error| format!("{error:#}"))?
        .into_iter()
        .filter(|info| info.ty.is_host_defined())
        .collect())
}

/// The `own` handles of host-defined resources that `handles`, the handle tables of an image,
/// hold, resolved against `instance`.
pub fn image_host_handles<T>(
    store: &mut StoreContextMut<'_, T>,
    instance: &Instance,
    handles: &[InstanceHandles],
) -> Result<Vec<HandleInfo>, String> {
    Ok(instance
        .handle_infos(&mut *store, &handle_tables_image(handles))
        .map_err(|error| format!("{error:#}"))?
        .into_iter()
        .filter(|info| info.ty.is_host_defined())
        .collect())
}

/// Writes `image` into `instance`, a fresh instance of the component it was captured from whose
/// memories the caller has already restored. `host_reps` gives the representation of each
/// recreated host resource, by (sub)instance and guest handle index. Returns the host handles
/// that the instance held before, which the caller deletes.
pub async fn restore<T: Send>(
    store: &mut StoreContextMut<'_, T>,
    instance: &Instance,
    image: &StateImage<'_>,
    host_reps: &HashMap<(u32, u32), u32>,
) -> Result<Vec<HandleInfo>, String> {
    let cores = instance.snapshot_core_instances(&mut *store);
    let core = |position: u32| {
        cores
            .get(position as usize)
            .copied()
            .ok_or_else(|| format!("the image names core instance {position}, which is missing"))
    };

    if let Some(heap) = image.gc_heap {
        let heap = snapshot::GcHeapImage {
            state: heap.state,
            bytes: heap.bytes.clone(),
            capacity: heap.capacity,
            last_post_gc_allocated_bytes: heap.last_post_gc_allocated_bytes,
            func_refs: heap
                .func_refs
                .iter()
                .map(|id| id.map(func_ref_id))
                .collect(),
            types: heap
                .types
                .iter()
                .map(|(ty, key)| {
                    (
                        *ty,
                        snapshot::TypeKey {
                            instance: key.instance,
                            ty: key.ty,
                        },
                    )
                })
                .collect(),
        };
        // SAFETY: the image was captured from an instance of the same component, which the
        // binding of the image checks, and every reference global is restored below before the
        // instance runs or collects.
        unsafe { instance.snapshot_restore_gc_heap(&mut *store, &heap) }
            .await
            .map_err(|error| format!("{error:#}"))?;
    }

    for global in image.globals {
        let (_, handle) = core(global.instance)?
            .snapshot_globals(&mut *store)
            .into_iter()
            .find(|(index, _)| *index == global.index)
            .ok_or_else(|| {
                format!(
                    "core instance {} has no global {}",
                    global.instance, global.index
                )
            })?;
        let value = match &global.value {
            GlobalValue::GcRef(raw) => {
                // SAFETY: `raw` is a reference global of the restored heap, read at capture.
                unsafe { handle.snapshot_set_gc_ref(&mut *store, *raw) }
                    .map_err(|error| format!("{error:#}"))?;
                continue;
            }
            GlobalValue::I32(v) => Val::I32(*v),
            GlobalValue::I64(v) => Val::I64(*v),
            GlobalValue::F32(v) => Val::F32(*v),
            GlobalValue::F64(v) => Val::F64(*v),
            GlobalValue::V128(v) => Val::V128((*v).into()),
            GlobalValue::FuncRef(id) => Val::FuncRef(match id {
                Some(id) => Some(
                    instance
                        .snapshot_func(&mut *store, func_ref_id(*id))
                        .map_err(|error| format!("{error:#}"))?,
                ),
                None => None,
            }),
        };
        handle
            .set(&mut *store, value)
            .map_err(|error| format!("{error:#}"))?;
    }

    for table in image.tables {
        let (_, handle) = core(table.instance)?
            .snapshot_tables(&mut *store)
            .into_iter()
            .find(|(index, _)| *index == table.index)
            .ok_or_else(|| {
                format!(
                    "core instance {} has no table {}",
                    table.instance, table.index
                )
            })?;
        let element = handle.ty(&*store).element().clone();
        let null = Ref::null(element.heap_type());
        let size = handle.size(&*store);
        let wanted = table.entries.len() as u64;
        if wanted < size {
            return Err(format!(
                "table {} of core instance {} shrank from {size} to {wanted} entries",
                table.index, table.instance
            ));
        }
        let value_of = |store: &mut StoreContextMut<'_, T>, id: &Option<_>| match id {
            Some(id) => instance
                .snapshot_func(&mut *store, func_ref_id(*id))
                .map(|func| Ref::Func(Some(func)))
                .map_err(|error| format!("{error:#}")),
            None => Ok(null.clone()),
        };
        if wanted > size {
            // A table of non-nullable references grows only with a function, so the growth
            // uses the first added entry; the loop below writes every entry.
            let init = value_of(&mut *store, &table.entries[size as usize])?;
            handle
                .grow_async(&mut *store, wanted - size, init)
                .await
                .map_err(|error| format!("{error:#}"))?;
        }
        for (entry, id) in table.entries.iter().enumerate() {
            let value = value_of(&mut *store, id)?;
            handle
                .set(&mut *store, entry as u64, value)
                .map_err(|error| format!("{error:#}"))?;
        }
    }

    for dropped in image.dropped_segments {
        core(dropped.instance)?
            .snapshot_drop_segments(
                &mut *store,
                &snapshot::DroppedSegments {
                    data: dropped.data.clone(),
                    elements: dropped.elements.clone(),
                },
            )
            .map_err(|error| format!("{error:#}"))?;
    }

    instance
        .restore_handle_tables(&mut *store, &handle_tables_image(image.handles), |info| {
            host_reps
                .get(&(info.instance, info.index))
                .copied()
                .ok_or_else(|| {
                    wasmtime::format_err!(
                        "no recreated host resource for handle {} of instance {}",
                        info.index,
                        info.instance
                    )
                })
        })
        .map_err(|error| format!("{error:#}"))
}

fn decline(error: wasmtime::Error) -> Decline {
    Decline(format!("{error:#}"))
}

fn gc_heap_image(heap: snapshot::GcHeapImage) -> GcHeapImage {
    GcHeapImage {
        state: heap.state,
        bytes: heap.bytes,
        capacity: heap.capacity,
        last_post_gc_allocated_bytes: heap.last_post_gc_allocated_bytes,
        func_refs: heap
            .func_refs
            .into_iter()
            .map(|id| id.map(func_ref))
            .collect(),
        types: heap
            .types
            .into_iter()
            .map(|(ty, key)| {
                (
                    ty,
                    TypeKey {
                        instance: key.instance,
                        ty: key.ty,
                    },
                )
            })
            .collect(),
    }
}

fn func_ref(id: FuncRefId) -> FuncRef {
    match id {
        FuncRefId::Core { instance, func } => FuncRef::Core { instance, func },
        FuncRefId::Trampoline(index) => FuncRef::Trampoline(index),
    }
}

fn func_ref_id(id: FuncRef) -> FuncRefId {
    match id {
        FuncRef::Core { instance, func } => FuncRefId::Core { instance, func },
        FuncRef::Trampoline(index) => FuncRefId::Trampoline(index),
    }
}

fn top(ty: &RefType) -> HeapTopType {
    ty.heap_type().top()
}

/// The value of a global that a fresh instance may not have: a mutable global, or a reference
/// into the GC heap, which a restore replaces. `None` for an immutable global of another type.
fn global_value<T>(
    store: &mut StoreContextMut<'_, T>,
    ids: &FuncRefIds,
    global: &wasmtime::Global,
) -> Result<Option<GlobalValue>, Decline> {
    let ty = global.ty(&*store);
    let gc_ref = match ty.content() {
        ValType::Ref(r) => matches!(top(r), HeapTopType::Any | HeapTopType::Extern),
        _ => false,
    };
    if gc_ref {
        return global
            .snapshot_gc_ref(&mut *store)
            .map(|raw| Some(GlobalValue::GcRef(raw)))
            .map_err(decline);
    }
    if ty.mutability() == Mutability::Const {
        return Ok(None);
    }
    Ok(Some(match global.get(&mut *store) {
        Val::I32(v) => GlobalValue::I32(v),
        Val::I64(v) => GlobalValue::I64(v),
        Val::F32(v) => GlobalValue::F32(v),
        Val::F64(v) => GlobalValue::F64(v),
        Val::V128(v) => GlobalValue::V128(v.into()),
        Val::FuncRef(f) => GlobalValue::FuncRef(match f {
            Some(f) => Some(func_ref(ids.id(&*store, &f).ok_or_else(|| {
                Decline("a global refers to a function outside the instance".to_string())
            })?)),
            None => None,
        }),
        other => {
            return Err(Decline(format!(
                "a mutable global holds a value that an image cannot carry: {:?}",
                other.ty(&*store)
            )));
        }
    }))
}

/// The entries of a funcref table, or all nulls for a GC table, which the capture of the GC heap
/// has already checked holds no reference.
fn table_entries<T>(
    store: &mut StoreContextMut<'_, T>,
    ids: &FuncRefIds,
    table: &wasmtime::Table,
) -> Result<Vec<Option<FuncRef>>, Decline> {
    let element = table.ty(&*store).element().clone();
    let size = table.size(&*store);
    match top(&element) {
        HeapTopType::Func => (0..size)
            .map(|entry| match table.get(&mut *store, entry) {
                Some(Ref::Func(Some(f))) => ids
                    .id(&*store, &f)
                    .map(|id| Some(func_ref(id)))
                    .ok_or_else(|| {
                        Decline("a table refers to a function outside the instance".to_string())
                    }),
                Some(Ref::Func(None)) => Ok(None),
                _ => Err(Decline(format!("table entry {entry} cannot be read"))),
            })
            .collect(),
        HeapTopType::Any | HeapTopType::Extern => Ok(vec![None; size as usize]),
        other => Err(Decline(format!(
            "a table of {other:?} references cannot be imaged"
        ))),
    }
}

fn handle_tables_image(handles: &[InstanceHandles]) -> HandleTablesImage {
    HandleTablesImage {
        instances: handles
            .iter()
            .map(|table| snapshot::InstanceHandlesImage {
                backpressure: table.backpressure,
                next_free: table.next_free,
                slots: table
                    .slots
                    .iter()
                    .map(|slot| match *slot {
                        HandleSlot::Free { next } => snapshot::HandleSlot::Free { next },
                        HandleSlot::Own { table, rep } => snapshot::HandleSlot::Own { table, rep },
                    })
                    .collect(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests;

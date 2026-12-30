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

//! The images of one resident agent: the bases its next image is encoded against, a capture,
//! and a restore from a chain of images.
//!
//! A full image is encoded against the memories right after the core initializer. The initializer
//! replays the same recorded inputs on every start of the agent, so a restore finds the same
//! bytes there. A link is encoded against the last full image, so a restore reads at most two
//! images: the full image and the last link. A link holds every page that changed since the full
//! image, so links grow; once a link holds as many bytes as its full image, the next image is
//! full. Both kinds compare only the pages that the guest wrote since the instance was created,
//! and a restore writes only the pages that the chain stores (see [`super::memory`]).

use super::codec::Decline;
use super::codec::{
    ENCODE_SLACK, GuestTasks, HostState, ImageBase, ImageBinding, ImageMiss, MemoryDelta, PAGE,
    RuntimeImage, StoreImage, apply_chain,
};
use super::memory::{InitialPlan, MemoryBase, MemoryBases};
use super::state::{self, StateImage};
use super::suspended::suspended_bytes;
use crate::services::active_agents::MemoryGrant;
use golem_common::base_model::oplog::RuntimeImageOpenEntries;
use golem_common::model::oplog::OplogIndex;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use wasmtime::component::{Instance, TaskGroupId};
use wasmtime::snapshot::{HandleInfo, SuspendedImage, SuspendedLocals};
use wasmtime::{Memory, StoreContextMut};

/// The bases of one resident agent.
pub struct AgentImages {
    /// The memories right after the core initializer: the base of full images.
    initial: MemoryBases,
    /// The last full image written or restored: the base of the next link.
    last: Option<LastFull>,
    /// The executor memory that the bases hold, beside the agent's own memory.
    retained: MemoryGrant,
}

struct LastFull {
    index: OplogIndex,
    /// The memories at the full image.
    bases: MemoryBases,
    /// Links written on top of the full image.
    links: u32,
    /// The compressed page bytes of the full image, and of its last link.
    full_bytes: usize,
    link_bytes: usize,
}

/// A captured image whose record is not written yet.
pub struct PendingImage {
    pub image: RuntimeImage,
    pub host_handles: Vec<HandleInfo>,
    /// The guest tasks with the waitable sets and streams of the guest, which the caller adds to the
    /// image.
    pub guest_tasks: SuspendedImage,
    pub guest_locals: SuspendedLocals,
    /// The executor memory for the fields above and the pages that the full image adds to the
    /// bases, and after [`Self::reserve_write`] for the stored copies of the image while it is
    /// written. It is the last field, so it is released after them.
    pub(crate) grant: MemoryGrant,
}

/// The stored copies of an image that exist at once beside it while it is written: its bytes and
/// the serialized payload, then the payload and the copy that the payload store makes.
const WRITTEN_COPIES: usize = 2;

/// The bytes that the serialized payload adds to the bytes of an image: its version byte and the
/// length of the bytes.
const PAYLOAD_PREFIX: usize = 16;

/// The memories of all core instances of an instance right after the core initializer, as
/// [`AgentImages::after_initializer`] keeps them.
pub struct InitialBases(Vec<((u32, u32), InitialPlan)>);

impl InitialBases {
    /// The executor memory that the bases keep.
    pub fn bytes(&self) -> u64 {
        self.0.iter().map(|(_, plan)| plan.bytes() as u64).sum()
    }
}

/// Makes `grant` hold `target` bytes: it shrinks, or takes the missing bytes from `acquire`.
/// Returns `false`, with `grant` unchanged, when `acquire` gives none.
async fn fit(
    grant: &mut MemoryGrant,
    target: u64,
    acquire: impl AsyncFnOnce(u64) -> Option<MemoryGrant>,
) -> bool {
    match target.checked_sub(grant.bytes()) {
        Some(missing) if missing > 0 => match acquire(missing).await {
            Some(more) => {
                grant.merge(more);
                true
            }
            None => false,
        },
        _ => {
            grant.shrink_to(target);
            true
        }
    }
}

impl PendingImage {
    /// The executor memory that the image, the guest tasks beside it and the pages that its full
    /// image adds to the bases take.
    fn resident_bytes(&self) -> Result<u64, Decline> {
        let held = self
            .image
            .held_bytes()
            .map_err(|error| Decline(error.to_string()))?;
        let base = match self.image.base {
            ImageBase::Full => self
                .image
                .store()
                .memories
                .iter()
                .map(|delta| delta.pages.len() * PAGE)
                .sum(),
            ImageBase::Link { .. } => 0,
        };
        let handles = self.host_handles.capacity() * std::mem::size_of::<HandleInfo>();
        let tasks = suspended_bytes(&self.guest_tasks, &self.guest_locals);
        Ok((held + base + handles + tasks) as u64)
    }

    /// Adds `bytes` to the grant before the caller copies that much into the image, and declines
    /// when `acquire` gives no memory for them.
    pub(crate) async fn reserve_more(
        &mut self,
        bytes: u64,
        acquire: impl AsyncFnOnce(u64) -> Option<MemoryGrant>,
    ) -> Result<(), Decline> {
        let more = acquire(bytes).await.ok_or_else(|| {
            Decline(format!(
                "the executor has no memory for the {bytes} bytes that the image takes next"
            ))
        })?;
        self.grant.merge(more);
        Ok(())
    }

    /// Drops the host handles, once the caller recorded their resources.
    pub(crate) fn recorded_host_handles(&mut self) {
        self.host_handles = Vec::new();
    }

    /// Makes the grant hold the complete image, and its stored copies while it is written, by
    /// their exact sizes. It is called after the last field of the image is set, and declines
    /// when `acquire` gives no memory for it.
    pub(crate) async fn reserve_write(
        &mut self,
        acquire: impl AsyncFnOnce(u64) -> Option<MemoryGrant>,
    ) -> Result<(), Decline> {
        let written = self
            .image
            .serialized_len()
            .map_err(|error| Decline(error.to_string()))?;
        let target = self.resident_bytes()? + (WRITTEN_COPIES * (written + PAYLOAD_PREFIX)) as u64;
        if fit(&mut self.grant, target, acquire).await {
            Ok(())
        } else {
            Err(Decline(format!(
                "the executor has no memory for the {target} bytes that writing the image takes"
            )))
        }
    }
}

/// The compressed page bytes of `image`, which decide when a link has grown as large as its full
/// image.
fn page_bytes(image: &RuntimeImage) -> usize {
    image
        .store()
        .memories
        .iter()
        .map(|delta| delta.xored.len())
        .sum()
}

/// A restore that succeeded: the host handles the instance held before, which the caller
/// deletes, and how long each part of the restore took.
pub struct Restored {
    pub dropped: Vec<HandleInfo>,
    /// Applying the chain to the pages it stores, with their decompression.
    pub decode: Duration,
    /// Writing those pages into the memories.
    pub write: Duration,
    /// Restoring the globals, tables, segments, GC heap and handle tables.
    pub state: Duration,
}

/// A restore that wrote into the instance and then failed. The instance is broken.
#[derive(Debug)]
pub struct BrokenRestore(pub String);

impl AgentImages {
    /// What [`Self::after_initializer`] keeps of `instance`, whose core initializer has just run.
    pub fn plan_initial<T: Send + 'static>(
        store: &mut StoreContextMut<'_, T>,
        instance: &Instance,
    ) -> InitialBases {
        InitialBases(
            memories(store, instance)
                .into_iter()
                .map(|(position, index, memory)| {
                    let image = memory
                        .snapshot_data_image(&*store)
                        .map_err(|error| error.to_string());
                    (
                        (position, index),
                        InitialPlan::new(memory.data(&*store), image),
                    )
                })
                .collect(),
        )
    }

    /// Keeps the memories of `instance` that `plan` describes as the base of full images. No
    /// guest code may run between [`Self::plan_initial`] and this. `grant` is the executor memory
    /// for [`InitialBases::bytes`] of the plan.
    pub(crate) fn after_initializer<T: Send + 'static>(
        store: &mut StoreContextMut<'_, T>,
        instance: &Instance,
        plan: InitialBases,
        grant: MemoryGrant,
    ) -> AgentImages {
        // No guest code ran since the plan, so the instance has the same memories in its order.
        let initial = memories(store, instance)
            .into_iter()
            .zip(plan.0)
            .map(|((position, index, memory), (key, plan))| {
                debug_assert_eq!(key, (position, index));
                let base = MemoryBase::initial(memory.data(&*store), plan);
                ((position, index), base)
            })
            .collect();
        let mut images = AgentImages {
            initial: MemoryBases(initial),
            last: None,
            retained: grant,
        };
        images.settle_retained();
        images
    }

    /// The executor memory that the bases keep.
    pub fn retained_bytes(&self) -> u64 {
        let last = self
            .last
            .as_ref()
            .map_or(0, |last| last.bases.bytes_beside(Some(&self.initial)));
        (self.initial.bytes_beside(None) + last) as u64
    }

    /// Releases the part of the retained grant that the bases no longer keep.
    fn settle_retained(&mut self) {
        let bytes = self.retained_bytes();
        self.retained.shrink_to(bytes);
    }

    /// Captures `instance`, whose guest tasks must all wait in their async callback; see
    /// [`state::capture`] for `host_futures` and `rank`. The image is a link on the last full image while
    /// fewer than `links_per_full` links follow it and its last link holds fewer page bytes than
    /// it, and a full image otherwise. `binding` names what the image restores into.
    ///
    /// `unread_bytes` is the length of the unread stream data that the caller adds to the image. The
    /// grant holds memory for it from before the first copy.
    ///
    /// `acquire` gives executor memory, and the capture declines when it gives none. Before the
    /// state is copied, the capture takes a bound of the copy and of the candidate page lists,
    /// from `gc_heap_capacity`, the capacity of the store's GC heap, and the table sizes. Before
    /// the pages are encoded, it takes a bound of the encoded pages and of the pages its full
    /// image adds to the bases. After the encoding, the grant shrinks to what the image holds and
    /// the unread data. The caller reserves the stored copies with [`PendingImage::reserve_write`].
    pub(crate) async fn capture<
        T: Send + 'static,
        K: Ord,
        A: Future<Output = Option<MemoryGrant>>,
    >(
        &self,
        store: &mut StoreContextMut<'_, T>,
        instance: &Instance,
        binding: ImageBinding,
        links_per_full: u32,
        host_futures: usize,
        rank: impl FnMut(TaskGroupId) -> K,
        unread_bytes: usize,
        gc_heap_capacity: usize,
        mut acquire: impl FnMut(u64) -> A,
    ) -> Result<PendingImage, Decline> {
        let candidate_lists: usize = memories(store, instance)
            .iter()
            .map(|(_, _, memory)| memory.data_size(&*store) / PAGE * 4)
            .sum();
        let copy =
            state::copy_bound(store, instance, gc_heap_capacity) + candidate_lists + unread_bytes;
        let mut grant = acquire(copy as u64).await.ok_or_else(|| {
            Decline(format!(
                "the executor has no memory for the {copy} bytes that copying the state may take"
            ))
        })?;
        let captured = state::capture(store, instance, host_futures, rank).await?;
        // The allowance of the bound covers the lists whose length the capture learns only from
        // the copy, such as the handle tables; more than it must still be reserved.
        let copied = captured.held_bytes() + candidate_lists + unread_bytes;
        if copied as u64 > grant.bytes() {
            let missing = copied as u64 - grant.bytes();
            let more = acquire(missing).await.ok_or_else(|| {
                Decline(format!(
                    "the executor has no memory for the {copied} bytes of the copied state"
                ))
            })?;
            grant.merge(more);
        }
        let link = self
            .last
            .as_ref()
            .filter(|last| last.links < links_per_full && last.link_bytes < last.full_bytes);
        let bases = link.map_or(&self.initial, |last| &last.bases);
        let mut planned = Vec::with_capacity(captured.memories.len());
        let mut page_bytes_bound = 0;
        let mut base_bytes_bound = 0;
        for (position, index, memory) in &captured.memories {
            let current = memory.data(&*store);
            let base = bases.get(*position, *index).ok_or_else(|| {
                Decline(format!(
                    "memory {index} of core instance {position} has no base"
                ))
            })?;
            let candidates = base.candidates(current);
            let bytes = candidates
                .as_ref()
                .map_or(current.len(), |candidates| candidates.len() * PAGE);
            page_bytes_bound += zstd::zstd_safe::compress_bound(bytes) + ENCODE_SLACK;
            if link.is_none() {
                base_bytes_bound += bytes;
            }
            planned.push((*position, *index, *memory, base, candidates));
        }
        let bound = page_bytes_bound + base_bytes_bound;
        let encoding = acquire(bound as u64).await.ok_or_else(|| {
            Decline(format!(
                "the executor has no memory for the {bound} bytes that encoding the image may take"
            ))
        })?;
        grant.merge(encoding);
        let mut memories = Vec::with_capacity(planned.len());
        for (position, index, memory, base, candidates) in planned {
            let delta = MemoryDelta::encode(
                position,
                index,
                base,
                memory.data(&*store),
                candidates.as_deref(),
            )
            .map_err(|error| Decline(error.to_string()))?;
            memories.push(delta);
        }
        let (base, links) = match link {
            Some(last) => (ImageBase::Link { base: last.index }, last.links + 1),
            None => (ImageBase::Full, 0),
        };
        let mut pending = PendingImage {
            image: RuntimeImage {
                binding,
                base,
                links,
                open_entries_through: OplogIndex::NONE,
                open_entries: RuntimeImageOpenEntries::default(),
                stores: vec![StoreImage {
                    memories,
                    globals: captured.globals,
                    tables: captured.tables,
                    dropped_segments: captured.dropped_segments,
                    gc_heap: captured.gc_heap,
                    handles: captured.handles,
                    host_resources: Vec::new(),
                    guest_tasks: GuestTasks::default(),
                    invocations: Vec::new(),
                    bodies: Vec::new(),
                    transmissions: Vec::new(),
                    inputs: Vec::new(),
                    outputs: Vec::new(),
                    tcp_streams: Vec::new(),
                }],
                host_state: HostState::default(),
            },
            host_handles: captured.host_handles,
            grant,
            guest_tasks: captured.guest_tasks,
            guest_locals: captured.guest_locals,
        };
        // The image can hold more than the bound of the copy, which counts the guest tasks by the
        // entries of Wasmtime's table.
        let target = pending.resident_bytes()? + unread_bytes as u64;
        if fit(&mut pending.grant, target, async |bytes| {
            acquire(bytes).await
        })
        .await
        {
            Ok(pending)
        } else {
            Err(Decline(format!(
                "the executor has no memory for the {target} bytes that the image holds"
            )))
        }
    }

    /// Records that the image of `pending` is written at `index`: a full image becomes the base
    /// of the next link, and a link counts towards the next full image. The instance must not
    /// have run since the capture.
    pub fn adopt<T: Send + 'static>(
        &mut self,
        store: &mut StoreContextMut<'_, T>,
        instance: &Instance,
        pending: PendingImage,
        index: OplogIndex,
    ) {
        let bytes = page_bytes(&pending.image);
        self.retained.merge(pending.grant);
        match pending.image.base {
            ImageBase::Full => {
                let mut bases = self.initial.clone();
                for (position, memory_index, memory) in memories(store, instance) {
                    let delta =
                        pending.image.store().memories.iter().find(|delta| {
                            (delta.instance, delta.index) == (position, memory_index)
                        });
                    if let (Some(delta), Some(base)) =
                        (delta, bases.get_mut(position, memory_index))
                    {
                        base.update(memory.data(&*store), &delta.pages);
                    }
                }
                self.last = Some(LastFull {
                    index,
                    bases,
                    links: 0,
                    full_bytes: bytes,
                    link_bytes: 0,
                });
            }
            ImageBase::Link { base } => match &mut self.last {
                Some(last) if last.index == base => {
                    last.links = pending.image.links;
                    last.link_bytes = bytes;
                }
                _ => self.last = None,
            },
        }
        self.settle_retained();
    }

    /// Restores `chain`, a full image and the links on top of it with the oplog index of each,
    /// into `instance`, whose core initializer has just run and whose memories are the bases
    /// `self` was made from. `host_reps` gives the representation of each recreated host
    /// resource; `max_bytes` bounds the total length of the restored memories. `grant` is the
    /// executor memory for the decoded pages and the copy of the GC heap, at least
    /// [`restore_bytes`] of `chain`; the bases keep what they need of it. The caller keeps the
    /// memory of the chain itself until it drops the chain.
    ///
    /// A miss is found before the first write. Any other failure leaves the instance broken.
    pub(crate) async fn restore<T: Send + 'static>(
        &mut self,
        store: &mut StoreContextMut<'_, T>,
        instance: &Instance,
        chain: &[(OplogIndex, RuntimeImage)],
        host_reps: &HashMap<(u32, u32), u32>,
        max_bytes: u64,
        grant: MemoryGrant,
    ) -> Result<Result<Restored, BrokenRestore>, ImageMiss> {
        let started = Instant::now();
        let ((full_index, full), (_, last)) = chain
            .first()
            .zip(chain.last())
            .ok_or_else(|| ImageMiss::Shape("the image chain is empty".to_string()))?;
        let restored = apply_chain(
            chain,
            |position, index| self.initial.get(position, index),
            max_bytes,
        )?;
        let live = memories(store, instance);
        let decode = started.elapsed();
        if live.len() != restored.len() {
            return Err(ImageMiss::Shape(format!(
                "the image holds {} memories, the instance {}",
                restored.len(),
                live.len()
            )));
        }

        self.last = None;
        self.retained.merge(grant);
        let mut bases = self.initial.clone();
        let result = async {
            let started = Instant::now();
            for (position, index, memory) in &live {
                let (_, restored) = restored
                    .iter()
                    .find(|(key, _)| *key == (*position, *index))
                    .ok_or_else(|| {
                        format!("the image has no memory {index} of core instance {position}")
                    })?;
                grow_to(store, memory, restored.last.byte_len).await?;
                let data = memory.data_mut(&mut *store);
                for (page, bytes) in &restored.last.pages {
                    let start = *page as usize * PAGE;
                    data[start..start + PAGE].copy_from_slice(&bytes[..]);
                }
                if let Some(base) = bases.get_mut(*position, *index) {
                    // The next link is encoded against the full image. Every page in which the
                    // full image differs from the fresh memory was written above.
                    base.insert(
                        restored.full.byte_len,
                        restored
                            .full
                            .pages
                            .iter()
                            .map(|(page, bytes)| (*page, bytes.clone())),
                    );
                }
            }
            let write = started.elapsed();
            let started = Instant::now();
            let dropped = state::restore(
                store,
                instance,
                &StateImage {
                    globals: &last.store().globals,
                    tables: &last.store().tables,
                    dropped_segments: &last.store().dropped_segments,
                    gc_heap: last.store().gc_heap.as_ref(),
                    handles: &last.store().handles,
                },
                host_reps,
            )
            .await?;
            Ok::<_, String>((dropped, write, started.elapsed()))
        }
        .await;
        let outcome = match result {
            Ok((dropped, write, state)) => {
                self.last = Some(LastFull {
                    index: *full_index,
                    bases,
                    links: last.links,
                    full_bytes: page_bytes(full),
                    link_bytes: if chain.len() > 1 { page_bytes(last) } else { 0 },
                });
                Ok(Restored {
                    dropped,
                    decode,
                    write,
                    state,
                })
            }
            Err(error) => Err(BrokenRestore(error)),
        };
        drop(restored);
        self.settle_retained();
        Ok(outcome)
    }
}

/// A bound of the executor memory that restoring `chain` takes beside its decoded images: the
/// pages that the full image and the last image of the chain hold, and the copy of the last
/// image's GC heap that the restore hands to Wasmtime.
pub fn restore_bytes(chain: &[(OplogIndex, RuntimeImage)]) -> u64 {
    let pages = |image: &RuntimeImage| -> usize {
        let memories = &image.store().memories;
        memories.iter().map(|delta| delta.pages.len()).sum()
    };
    let full = chain.first().map_or(0, |(_, image)| pages(image));
    let all: usize = chain.iter().map(|(_, image)| pages(image)).sum();
    let gc_heap = chain
        .last()
        .and_then(|(_, image)| image.store().gc_heap.as_ref())
        .map_or(0, |heap| heap.bytes.len());
    ((full + all) * PAGE + gc_heap) as u64
}

fn memories<T>(store: &mut StoreContextMut<'_, T>, instance: &Instance) -> Vec<(u32, u32, Memory)> {
    let mut out = Vec::new();
    for (position, core) in instance
        .snapshot_core_instances(&mut *store)
        .into_iter()
        .enumerate()
    {
        for (index, memory) in core.snapshot_memories(&mut *store) {
            out.push((position as u32, index, memory));
        }
    }
    out
}

async fn grow_to<T: Send + 'static>(
    store: &mut StoreContextMut<'_, T>,
    memory: &Memory,
    byte_len: usize,
) -> Result<(), String> {
    let current = memory.data_size(&*store);
    if byte_len < current {
        return Err(format!(
            "the image's memory has {byte_len} bytes, fewer than the instance's {current}"
        ));
    }
    let page = memory.page_size(&*store) as usize;
    if !(byte_len - current).is_multiple_of(page) {
        return Err(format!(
            "the image's memory length {byte_len} is not a whole number of pages"
        ));
    }
    if byte_len > current {
        memory
            .grow_async(&mut *store, ((byte_len - current) / page) as u64)
            .await
            .map_err(|error| format!("{error:#}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;

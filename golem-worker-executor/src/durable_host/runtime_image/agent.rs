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
//! bytes there. A link is encoded against the image before it. Both compare only the pages that
//! the guest wrote since the instance was created, and a restore writes only the pages that the
//! chain stores (see [`super::memory`]).

use super::codec::Decline;
use super::codec::{
    HostState, ImageBase, ImageBinding, ImageMiss, MAX_CHAIN_LEN, MemoryDelta, PAGE, RuntimeImage,
    apply_chain,
};
use super::memory::{MemoryBase, MemoryBases};
use super::state::{self, StateImage};
use golem_common::model::oplog::OplogIndex;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use wasmtime::component::Instance;
use wasmtime::snapshot::HandleInfo;
use wasmtime::{Memory, StoreContextMut};

/// The bases of one resident agent.
pub struct AgentImages {
    /// The memories right after the core initializer: the base of full images.
    initial: MemoryBases,
    /// The last image written or restored: the base of the next link.
    last: Option<LastImage>,
}

struct LastImage {
    index: OplogIndex,
    bases: MemoryBases,
    /// Links written on top of the last full image.
    links: u32,
}

/// A captured image whose record is not written yet.
pub struct PendingImage {
    pub image: RuntimeImage,
    pub host_handles: Vec<HandleInfo>,
    links: u32,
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
    /// Keeps the memories of `instance`, whose core initializer has just run, as the base of full
    /// images.
    pub fn after_initializer<T: Send + 'static>(
        store: &mut StoreContextMut<'_, T>,
        instance: &Instance,
    ) -> AgentImages {
        let initial = memories(store, instance)
            .into_iter()
            .map(|(position, index, memory)| {
                let image = memory
                    .snapshot_data_image(&*store)
                    .map_err(|error| error.to_string());
                let base = MemoryBase::initial(memory.data(&*store), image);
                ((position, index), base)
            })
            .collect();
        AgentImages {
            initial: MemoryBases(initial),
            last: None,
        }
    }

    /// Captures `instance`, which must be idle. The image is a link on top of the last image
    /// while fewer than `links_per_full` links follow the last full image, and a full image
    /// otherwise. `binding` names what the image restores into.
    pub async fn capture<T: Send + 'static>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        instance: &Instance,
        binding: ImageBinding,
        links_per_full: u32,
    ) -> Result<PendingImage, Decline> {
        let captured = state::capture(store, instance).await?;
        // A restore reads at most `MAX_CHAIN_LEN` images: the full image and its links.
        let links_per_full = links_per_full.min(MAX_CHAIN_LEN as u32 - 1);
        let link = self
            .last
            .as_ref()
            .filter(|last| last.links < links_per_full);
        let bases = link.map_or(&self.initial, |last| &last.bases);
        let mut memories = Vec::with_capacity(captured.memories.len());
        for (position, index, memory) in &captured.memories {
            let current = memory.data(&*store);
            let base = bases.get(*position, *index).ok_or_else(|| {
                Decline(format!(
                    "memory {index} of core instance {position} has no base"
                ))
            })?;
            let delta = MemoryDelta::encode(
                *position,
                *index,
                base,
                current,
                base.candidates(current).as_deref(),
            )
            .map_err(|error| Decline(error.to_string()))?;
            memories.push(delta);
        }
        let (base, links) = match link {
            Some(last) => (ImageBase::Link { base: last.index }, last.links + 1),
            None => (ImageBase::Full, 0),
        };
        Ok(PendingImage {
            image: RuntimeImage {
                binding,
                base,
                memories,
                globals: captured.globals,
                tables: captured.tables,
                dropped_segments: captured.dropped_segments,
                gc_heap: captured.gc_heap,
                handles: captured.handles,
                host_resources: Vec::new(),
                host_state: HostState::default(),
            },
            host_handles: captured.host_handles,
            links,
        })
    }

    /// Makes the image of `pending`, whose record is written at `index`, the base of the next
    /// link. The instance must not have run since the capture.
    pub fn adopt<T: Send + 'static>(
        &mut self,
        store: &mut StoreContextMut<'_, T>,
        instance: &Instance,
        pending: PendingImage,
        index: OplogIndex,
    ) {
        let mut bases = match pending.image.base {
            ImageBase::Full => self.initial.clone(),
            ImageBase::Link { base } => match self.last.take() {
                Some(last) if last.index == base => last.bases,
                _ => return,
            },
        };
        for (position, memory_index, memory) in memories(store, instance) {
            let delta = pending
                .image
                .memories
                .iter()
                .find(|delta| (delta.instance, delta.index) == (position, memory_index));
            if let (Some(delta), Some(base)) = (delta, bases.get_mut(position, memory_index)) {
                base.update(memory.data(&*store), &delta.pages);
            }
        }
        self.last = Some(LastImage {
            index,
            bases,
            links: pending.links,
        });
    }

    /// Restores `chain`, a full image and the links on top of it with the oplog index of each,
    /// into `instance`, whose core initializer has just run and whose memories are the bases
    /// `self` was made from. `host_reps` gives the representation of each recreated host
    /// resource; `max_bytes` bounds the total length of the restored memories.
    ///
    /// A miss is found before the first write. Any other failure leaves the instance broken.
    pub async fn restore<T: Send + 'static>(
        &mut self,
        store: &mut StoreContextMut<'_, T>,
        instance: &Instance,
        chain: &[(OplogIndex, RuntimeImage)],
        host_reps: &HashMap<(u32, u32), u32>,
        max_bytes: u64,
    ) -> Result<Result<Restored, BrokenRestore>, ImageMiss> {
        let started = Instant::now();
        let (last_index, last) = chain
            .last()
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
        let mut bases = self.initial.clone();
        let result = async {
            let started = Instant::now();
            for (position, index, memory) in &live {
                let (_, written) = restored
                    .iter()
                    .find(|(key, _)| *key == (*position, *index))
                    .ok_or_else(|| {
                        format!("the image has no memory {index} of core instance {position}")
                    })?;
                grow_to(store, memory, written.byte_len).await?;
                let data = memory.data_mut(&mut *store);
                for (page, bytes) in &written.pages {
                    let start = *page as usize * PAGE;
                    data[start..start + PAGE].copy_from_slice(&bytes[..]);
                }
                let pages: Vec<u32> = written.pages.keys().copied().collect();
                if let Some(base) = bases.get_mut(*position, *index) {
                    base.update(memory.data(&*store), &pages);
                }
            }
            let write = started.elapsed();
            let started = Instant::now();
            let dropped = state::restore(
                store,
                instance,
                &StateImage {
                    globals: &last.globals,
                    tables: &last.tables,
                    dropped_segments: &last.dropped_segments,
                    gc_heap: last.gc_heap.as_ref(),
                    handles: &last.handles,
                },
                host_reps,
            )
            .await?;
            Ok::<_, String>((dropped, write, started.elapsed()))
        }
        .await;
        Ok(match result {
            Ok((dropped, write, state)) => {
                self.last = Some(LastImage {
                    index: *last_index,
                    bases,
                    links: (chain.len() - 1) as u32,
                });
                Ok(Restored {
                    dropped,
                    decode,
                    write,
                    state,
                })
            }
            Err(error) => Err(BrokenRestore(error)),
        })
    }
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

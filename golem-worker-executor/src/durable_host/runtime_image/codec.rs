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

//! The stored form of a runtime image: the state of an idle agent's component instance.
//!
//! Each linear memory is stored as the 4 KiB pages that differ from a base, each page XORed with
//! the base's page and the whole run compressed with zstd. The base of a full image is the
//! memory a fresh instance starts with; the base of a link is the memory of the previous image.
//! Globals, tables, dropped segments, the GC heap and the handle tables are small and are stored
//! whole in every image. An image names what it may restore into ([`ImageBinding`]); anything else is a miss.

use desert_rust::BinaryCodec;
use golem_common::base_model::diff::Hash;
use golem_common::model::component::ComponentRevision;
use golem_common::model::oplog::OplogIndex;
use golem_common::model::{AgentFingerprint, AgentId};

/// The format of the images this executor writes and reads. An image of another format is a
/// miss.
pub const FORMAT_VERSION: u32 = 1;

/// The page size of the delta encoding. Wasm pages are 64 KiB, so every memory length is a
/// multiple of it.
pub const PAGE: usize = 4096;

const ZSTD_LEVEL: i32 = 1;

/// What an image may restore into.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct ImageBinding {
    pub format_version: u32,
    pub agent_id: AgentId,
    pub fingerprint: AgentFingerprint,
    /// The index of the `Snapshot` entry that holds the image.
    pub oplog_index: OplogIndex,
    pub component_revision: ComponentRevision,
    pub wasm_hash: Hash,
}

/// Why an image does not restore. Every reason is a miss: recovery falls back to the previous
/// record or a full replay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageMiss {
    Binding {
        expected: Box<ImageBinding>,
        found: Box<ImageBinding>,
    },
    Decode(String),
    Shape(String),
}

impl std::fmt::Display for ImageMiss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImageMiss::Binding { expected, found } => {
                write!(f, "the image is bound to {found:?}, not to {expected:?}")
            }
            ImageMiss::Decode(reason) => write!(f, "the image does not decode: {reason}"),
            ImageMiss::Shape(reason) => {
                write!(f, "the image does not match the instance: {reason}")
            }
        }
    }
}

/// A memory as the pages that differ from its base.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct MemoryDelta {
    /// The position of the core instance in the component's core instance list.
    pub instance: u32,
    /// The index of the memory in that instance's memory index space.
    pub index: u32,
    /// The length of the memory, in bytes.
    pub byte_len: u64,
    /// The numbers of the stored pages, ascending.
    pub pages: Vec<u32>,
    /// The stored pages, each XORed with the base's page, concatenated and compressed.
    pub xored: Vec<u8>,
}

impl MemoryDelta {
    /// Encodes `current` against `base`. `candidates` lists the only pages that can differ, such
    /// as the pages written since `base` was mapped; `None` compares every page. A page past the
    /// end of `base` is compared with zeros.
    pub fn encode(
        instance: u32,
        index: u32,
        base: &[u8],
        current: &[u8],
        candidates: Option<&[u32]>,
    ) -> MemoryDelta {
        debug_assert_eq!(current.len() % PAGE, 0);
        let page_count = current.len() / PAGE;
        let differs = |page: usize| {
            let range = page * PAGE..(page + 1) * PAGE;
            match base.get(range.clone()) {
                Some(base_page) => base_page != &current[range],
                None => current[range].iter().any(|byte| *byte != 0),
            }
        };
        let pages: Vec<u32> = match candidates {
            Some(candidates) => candidates
                .iter()
                .copied()
                .filter(|page| (*page as usize) < page_count && differs(*page as usize))
                .collect(),
            None => (0..page_count)
                .filter(|page| differs(*page))
                .map(|page| page as u32)
                .collect(),
        };
        let mut raw = Vec::with_capacity(pages.len() * PAGE);
        for page in &pages {
            let start = *page as usize * PAGE;
            let current_page = &current[start..start + PAGE];
            match base.get(start..start + PAGE) {
                Some(base_page) => raw.extend(
                    current_page
                        .iter()
                        .zip(base_page)
                        .map(|(current, base)| current ^ base),
                ),
                None => raw.extend_from_slice(current_page),
            }
        }
        MemoryDelta {
            instance,
            index,
            byte_len: current.len() as u64,
            pages,
            xored: zstd::bulk::compress(&raw, ZSTD_LEVEL)
                .expect("compressing to memory cannot fail"),
        }
    }

    /// Applies this delta to `memory`, which holds the base, and leaves the encoded memory in it.
    pub fn apply(&self, memory: &mut Vec<u8>) -> Result<(), ImageMiss> {
        let byte_len = usize::try_from(self.byte_len)
            .map_err(|_| ImageMiss::Decode("memory length overflows".to_string()))?;
        if byte_len % PAGE != 0 {
            return Err(ImageMiss::Decode(format!(
                "memory length {byte_len} is not a whole number of pages"
            )));
        }
        if byte_len < memory.len() {
            return Err(ImageMiss::Shape(format!(
                "memory {} of instance {} shrank from {} to {byte_len} bytes",
                self.index,
                self.instance,
                memory.len()
            )));
        }
        let raw = zstd::bulk::decompress(&self.xored, self.pages.len() * PAGE)
            .map_err(|error| ImageMiss::Decode(error.to_string()))?;
        if raw.len() != self.pages.len() * PAGE {
            return Err(ImageMiss::Decode(format!(
                "{} bytes of pages for {} pages",
                raw.len(),
                self.pages.len()
            )));
        }
        memory.resize(byte_len, 0);
        for (page, xored) in self.pages.iter().zip(raw.chunks_exact(PAGE)) {
            let start = *page as usize * PAGE;
            let target = memory.get_mut(start..start + PAGE).ok_or_else(|| {
                ImageMiss::Decode(format!("page {page} is past the end of the memory"))
            })?;
            for (byte, x) in target.iter_mut().zip(xored) {
                *byte ^= x;
            }
        }
        Ok(())
    }
}

/// A store-independent function reference, as `wasmtime::snapshot::FuncRefId`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
pub enum FuncRef {
    Core { instance: u32, func: u32 },
    Trampoline(u32),
}

/// The value of a mutable global.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub enum GlobalValue {
    I32(i32),
    I64(i64),
    /// The bits of an `f32`.
    F32(u32),
    /// The bits of an `f64`.
    F64(u64),
    V128(u128),
    FuncRef(Option<FuncRef>),
    /// A raw GC heap reference of the `any` or `extern` hierarchy, 0 for null.
    GcRef(u32),
}

#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct GlobalImage {
    pub instance: u32,
    pub index: u32,
    pub value: GlobalValue,
}

/// A funcref table, entry by entry.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct TableImage {
    pub instance: u32,
    pub index: u32,
    pub entries: Vec<Option<FuncRef>>,
}

/// The segments of a core instance that `data.drop` and `elem.drop` dropped, as
/// `wasmtime::snapshot::DroppedSegments`.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct DroppedSegments {
    pub instance: u32,
    pub data: Vec<u32>,
    pub elements: Vec<u32>,
}

/// A core module type, as `wasmtime::snapshot::TypeKey`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
pub struct TypeKey {
    pub instance: u32,
    pub ty: u32,
}

/// The copying collector's heap, as `wasmtime::snapshot::GcHeapImage`.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct GcHeapImage {
    pub state: Vec<u32>,
    pub bytes: Vec<u8>,
    pub func_refs: Vec<Option<FuncRef>>,
    pub types: Vec<(u32, TypeKey)>,
}

/// One slot of a component instance's handle table, as `wasmtime::snapshot::HandleSlot`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
pub enum HandleSlot {
    Free { next: u32 },
    Own { table: u32, rep: u32 },
}

/// The handle table of one (sub)instance, as `wasmtime::snapshot::InstanceHandlesImage`.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct InstanceHandles {
    pub backpressure: u16,
    pub next_free: u32,
    pub slots: Vec<HandleSlot>,
}

/// What a held host resource was, so that a restore can recreate it. The executor's recipes
/// write and read the payload; the codec stores it as it is.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct HostResourceRecord {
    /// The (sub)instance and the guest handle index that hold the resource.
    pub instance: u32,
    pub handle: u32,
    /// The name of the recipe that recreates the resource.
    pub recipe: String,
    pub payload: Vec<u8>,
}

/// Whether an image stands alone or applies on top of an earlier image.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
pub enum ImageBase {
    /// The memories are encoded against a fresh instance.
    Full,
    /// The memories are encoded against the image at this oplog index.
    Link { base: OplogIndex },
}

/// A runtime image as stored in the oplog payload of a `Snapshot` entry.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct RuntimeImage {
    pub binding: ImageBinding,
    pub base: ImageBase,
    pub memories: Vec<MemoryDelta>,
    pub globals: Vec<GlobalImage>,
    pub tables: Vec<TableImage>,
    pub dropped_segments: Vec<DroppedSegments>,
    pub gc_heap: Option<GcHeapImage>,
    pub handles: Vec<InstanceHandles>,
    pub host_resources: Vec<HostResourceRecord>,
}

impl RuntimeImage {
    pub fn to_bytes(&self) -> Vec<u8> {
        desert_rust::serialize_to_byte_vec(self).expect("serializing to memory cannot fail")
    }

    /// Decodes an image and checks that it is bound to `expected`.
    pub fn from_bytes(bytes: &[u8], expected: &ImageBinding) -> Result<RuntimeImage, ImageMiss> {
        let image: RuntimeImage = desert_rust::deserialize(bytes)
            .map_err(|error| ImageMiss::Decode(error.to_string()))?;
        if &image.binding != expected {
            return Err(ImageMiss::Binding {
                expected: Box::new(expected.clone()),
                found: Box::new(image.binding),
            });
        }
        Ok(image)
    }
}

/// Rebuilds the memories of the last image of a chain. `chain` starts with a full image and
/// continues with links, each on top of the one before it; `fresh` gives the memory of a fresh
/// instance, by core instance position and memory index.
pub fn apply_chain(
    chain: &[RuntimeImage],
    mut fresh: impl FnMut(u32, u32) -> Option<Vec<u8>>,
) -> Result<Vec<((u32, u32), Vec<u8>)>, ImageMiss> {
    let (first, links) = chain
        .split_first()
        .ok_or_else(|| ImageMiss::Shape("the image chain is empty".to_string()))?;
    if first.base != ImageBase::Full {
        return Err(ImageMiss::Shape(
            "the image chain does not start with a full image".to_string(),
        ));
    }
    let mut memories: Vec<((u32, u32), Vec<u8>)> = Vec::new();
    for delta in &first.memories {
        let key = (delta.instance, delta.index);
        let mut memory = fresh(delta.instance, delta.index).ok_or_else(|| {
            ImageMiss::Shape(format!(
                "instance {} has no memory {}",
                delta.instance, delta.index
            ))
        })?;
        delta.apply(&mut memory)?;
        memories.push((key, memory));
    }
    let mut previous = first;
    for link in links {
        if link.base
            != (ImageBase::Link {
                base: previous.binding.oplog_index,
            })
        {
            return Err(ImageMiss::Shape(format!(
                "the link at {} is not based on the image at {}",
                link.binding.oplog_index, previous.binding.oplog_index
            )));
        }
        if link.memories.len() != memories.len() {
            return Err(ImageMiss::Shape(
                "a link holds other memories than its base".to_string(),
            ));
        }
        for delta in &link.memories {
            let memory = memories
                .iter_mut()
                .find(|(key, _)| *key == (delta.instance, delta.index))
                .map(|(_, memory)| memory)
                .ok_or_else(|| {
                    ImageMiss::Shape("a link holds other memories than its base".to_string())
                })?;
            delta.apply(memory)?;
        }
        previous = link;
    }
    Ok(memories)
}

#[cfg(test)]
mod tests;

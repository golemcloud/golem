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

//! The memory that an image is encoded against.
//!
//! An agent keeps the bytes of each linear memory at two points: right after its core
//! initializer, the base of full images, and at its last image, the base of the next link. A base
//! is a shared copy of the memory's data image and the pages in which the base differs from it.
//!
//! Wasmtime maps the data image of a memory copy-on-write. A page that the guest has not written
//! since the instance was created still holds the data image's bytes, and
//! [`super::pagemap::written_pages`] lists the pages that were written. Every page in which a base
//! differs from the data image was written in the live memory before the base was taken, and a
//! written page stays written, because the live memory is never mapped again. So a page that the
//! pagemap does not list holds the same bytes in the live memory and in every base of the agent,
//! and only the listed pages need a comparison or a copy.
//!
//! The data image is the same for every instance of a component, so one copy of it is shared by
//! the agents of the component in this process. The copy is taken from the first instance, whose
//! guest may already have written some pages; those pages are not the data image's, so each
//! agent copies them from its own memory. Where the pagemap cannot be read, a base is a copy of
//! the whole memory, and a link compares every page.

use super::codec::{PAGE, Pages};
use super::pagemap::written_pages;
use golem_common::base_model::diff::Hash;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, Weak};

/// The bytes of one page.
pub type Page = [u8; PAGE];

/// The bytes of a memory at one point.
#[derive(Clone)]
pub struct MemoryBase {
    byte_len: usize,
    shared: Arc<SharedCell>,
    /// The pages that differ from `shared`.
    pages: HashMap<u32, Arc<Page>>,
    /// Whether the pages that the pagemap does not list in the live memory hold this base's
    /// bytes.
    tracks_writes: bool,
}

/// A copy of a memory, which several bases may share.
struct SharedImage {
    /// The copied bytes. Zero pages are not written, so they cost no memory.
    bytes: Box<[u8]>,
    /// The pages that the guest had written when the copy was taken. The copy holds zeros there,
    /// like every page past the data image, because a memory that grows over such a page later
    /// gets a zero page.
    written: Vec<u32>,
}

/// The shared copy of one memory. The first caller that finds the cell empty takes the copy;
/// the other callers for the same memory wait for it and share it.
type SharedCell = OnceLock<SharedImage>;

/// The memory that the shared data images belong to: the component's code, the core instance
/// position and the memory index.
pub type ImageKey = (Hash, u32, u32);

/// The cells of the shared copies, by memory. The lock is held only to find or add a cell, never
/// while a copy is taken, so the copy of one memory does not block another memory. The bases that
/// share a copy hold its cell; the map holds only a weak reference.
static SHARED: LazyLock<Mutex<HashMap<ImageKey, Weak<SharedCell>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

impl MemoryBase {
    /// The base of `memory`, a live memory whose guest has not run since its instance was
    /// created except for the core initializer. `key` names the memory's data image.
    pub fn initial(key: ImageKey, memory: &[u8]) -> MemoryBase {
        let Some(written) = written_pages(memory) else {
            return MemoryBase::copy(memory);
        };
        let cell = {
            let mut cells = SHARED
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match cells.get(&key).and_then(Weak::upgrade) {
                Some(cell) => cell,
                None => {
                    let cell = Arc::new(SharedCell::new());
                    cells.retain(|_, cell| cell.strong_count() > 0);
                    cells.insert(key, Arc::downgrade(&cell));
                    cell
                }
            }
        };
        let shared = cell.get_or_init(|| SharedImage::new(memory, written.clone()));
        let page_count = memory.len() / PAGE;
        let pages = written
            .iter()
            .chain(&shared.written)
            .filter(|page| (**page as usize) < page_count)
            .map(|page| (*page, page_of(memory, *page as usize)))
            .collect();
        MemoryBase {
            byte_len: memory.len(),
            shared: cell,
            pages,
            tracks_writes: true,
        }
    }

    /// A base that holds a copy of every page of `memory`.
    fn copy(memory: &[u8]) -> MemoryBase {
        MemoryBase {
            byte_len: memory.len(),
            shared: Arc::new(SharedCell::from(SharedImage::new(memory, Vec::new()))),
            pages: HashMap::new(),
            tracks_writes: false,
        }
    }

    /// Makes this base hold `pages` of `memory`, whose length it takes. Each other page must
    /// already hold the bytes of `memory`.
    pub fn update(&mut self, memory: &[u8], pages: &[u32]) {
        self.byte_len = memory.len();
        for page in pages {
            self.pages.insert(*page, page_of(memory, *page as usize));
        }
    }

    /// The pages of `current`, the live memory this base was made from, that may differ from this
    /// base, or `None` for every page.
    pub fn candidates(&self, current: &[u8]) -> Option<Vec<u32>> {
        if self.tracks_writes {
            written_pages(current)
        } else {
            None
        }
    }
}

impl MemoryBase {
    fn shared(&self) -> &SharedImage {
        self.shared
            .get()
            .expect("a base holds a cell only after its copy was taken")
    }
}

impl Pages for MemoryBase {
    fn byte_len(&self) -> usize {
        self.byte_len
    }

    fn page(&self, page: usize) -> &[u8] {
        if page >= self.byte_len / PAGE {
            return &ZERO;
        }
        match self.pages.get(&(page as u32)) {
            Some(bytes) => &bytes[..],
            None => self.shared().bytes.page(page),
        }
    }
}

static ZERO: Page = [0; PAGE];

impl SharedImage {
    fn new(memory: &[u8], written: Vec<u32>) -> SharedImage {
        let mut bytes = vec![0u8; memory.len()].into_boxed_slice();
        for (to, from) in bytes
            .as_chunks_mut::<PAGE>()
            .0
            .iter_mut()
            .zip(memory.as_chunks::<PAGE>().0)
        {
            if from.iter().any(|byte| *byte != 0) {
                to.copy_from_slice(from);
            }
        }
        for page in &written {
            bytes[*page as usize * PAGE..(*page as usize + 1) * PAGE].fill(0);
        }
        SharedImage { bytes, written }
    }
}

fn page_of(memory: &[u8], page: usize) -> Arc<Page> {
    let mut bytes = [0u8; PAGE];
    bytes.copy_from_slice(&memory[page * PAGE..(page + 1) * PAGE]);
    Arc::new(bytes)
}

/// The bases of every memory of an agent, by core instance position and memory index.
#[derive(Clone, Default)]
pub struct MemoryBases(pub Vec<((u32, u32), MemoryBase)>);

impl MemoryBases {
    pub fn get(&self, instance: u32, index: u32) -> Option<&MemoryBase> {
        self.0
            .iter()
            .find(|(key, _)| *key == (instance, index))
            .map(|(_, base)| base)
    }

    pub fn get_mut(&mut self, instance: u32, index: u32) -> Option<&mut MemoryBase> {
        self.0
            .iter_mut()
            .find(|(key, _)| *key == (instance, index))
            .map(|(_, base)| base)
    }
}

#[cfg(test)]
mod tests;

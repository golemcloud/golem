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
//! initializer, the base of full images, and at its last full image, the base of the next links.
//! A base is the data image of the memory's module and the pages in which the base differs from
//! it.
//!
//! Wasmtime maps the data image of a memory copy-on-write when it creates the instance, and the
//! module keeps the image's bytes. A page that the guest has not written since then still holds
//! the image's bytes, or zeros outside the image, and [`super::pagemap::written_pages`] lists the
//! pages that were written. Where Wasmtime maps no image, it writes the data segments into the
//! memory, so the pagemap lists those pages and the base copies them over a memory of zeros.
//! Every page in which a base differs from the data image was written in
//! the live memory before the base was taken, and a written page stays written, because the live
//! memory is never mapped again. So a page that the pagemap does not list holds the same bytes in
//! the live memory and in every base of the agent, and only the listed pages need a comparison or
//! a copy. A base reads the data image where the module keeps it, so the agents of a module share
//! it and no base copies it. Where the pagemap cannot be read, a base is a copy of the whole
//! memory, and a link compares every page.

use super::codec::{PAGE, Pages};
use super::pagemap::written_pages;
use std::collections::HashMap;
use std::sync::Arc;
use wasmtime::snapshot::DataImage;

/// The bytes of one page.
pub type Page = [u8; PAGE];

/// The bytes of a memory at one point.
#[derive(Clone)]
pub struct MemoryBase {
    byte_len: usize,
    /// The bytes of every page that is not in `pages`.
    under: Under,
    /// The pages that differ from `under`.
    pages: HashMap<u32, Arc<Page>>,
}

#[derive(Clone)]
enum Under {
    /// The data image of the module, which the pages that the pagemap does not list in the live
    /// memory still hold. Every page outside it is zero.
    DataImage(Option<DataImage>),
    /// A copy of the whole memory, taken where the pagemap cannot be read.
    Copy(Arc<[u8]>),
}

/// What [`MemoryBase::initial`] keeps of a memory. The pagemap is read once, so the bytes that
/// the plan gives are the bytes that the base copies.
pub struct InitialPlan {
    byte_len: usize,
    /// The data image and the written pages, or `None` when the base copies the whole memory.
    image: Option<(Option<DataImage>, Vec<u32>)>,
}

impl InitialPlan {
    /// The plan for `memory`, a live memory whose guest has not run since its instance was
    /// created except for the core initializer. `image` is the data image that Wasmtime mapped
    /// into it, `None` when it mapped none, or `Err` when Wasmtime cannot tell.
    pub fn new(memory: &[u8], image: Result<Option<DataImage>, String>) -> InitialPlan {
        let page_count = memory.len() / PAGE;
        let image = image.ok().and_then(|image| {
            let written = written_pages(memory)?
                .into_iter()
                .filter(|page| (*page as usize) < page_count)
                .collect();
            Some((image, written))
        });
        InitialPlan {
            byte_len: memory.len(),
            image,
        }
    }

    /// The bytes that the base of this plan keeps.
    pub fn bytes(&self) -> usize {
        match &self.image {
            Some((_, written)) => written.len() * PAGE,
            None => self.byte_len,
        }
    }
}

impl MemoryBase {
    /// The base of `memory` that `plan` describes. The memory must not have changed since the
    /// plan was made.
    pub fn initial(memory: &[u8], plan: InitialPlan) -> MemoryBase {
        let Some((image, written)) = plan.image else {
            return MemoryBase::copy(memory);
        };
        let pages = written
            .into_iter()
            .map(|page| (page, page_of(memory, page as usize)))
            .collect();
        MemoryBase {
            byte_len: memory.len(),
            under: Under::DataImage(image),
            pages,
        }
    }

    /// The bytes that this base keeps and `other` does not share with it. The data image belongs
    /// to the module, so no base keeps it.
    pub fn bytes_beside(&self, other: Option<&MemoryBase>) -> usize {
        let under = match (&self.under, other.map(|other| &other.under)) {
            (Under::Copy(bytes), Some(Under::Copy(theirs))) if Arc::ptr_eq(bytes, theirs) => 0,
            (Under::Copy(bytes), _) => bytes.len(),
            (Under::DataImage(_), _) => 0,
        };
        let pages = self
            .pages
            .iter()
            .filter(|(page, bytes)| {
                !other
                    .and_then(|other| other.pages.get(page))
                    .is_some_and(|theirs| Arc::ptr_eq(bytes, theirs))
            })
            .count();
        under + pages * PAGE
    }

    /// A base that holds a copy of every page of `memory`.
    fn copy(memory: &[u8]) -> MemoryBase {
        MemoryBase {
            byte_len: memory.len(),
            under: Under::Copy(Arc::from(memory)),
            pages: HashMap::new(),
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

    /// Makes this base hold `pages`, the bytes at those pages of a memory of `byte_len` bytes,
    /// whose length it takes. Each other page must already hold the bytes of that memory.
    pub fn insert(&mut self, byte_len: usize, pages: impl IntoIterator<Item = (u32, Arc<Page>)>) {
        self.byte_len = byte_len;
        self.pages.extend(pages);
    }

    /// The pages of `current`, the live memory this base was made from, that may differ from this
    /// base, or `None` for every page.
    pub fn candidates(&self, current: &[u8]) -> Option<Vec<u32>> {
        match self.under {
            Under::DataImage(_) => written_pages(current),
            Under::Copy(_) => None,
        }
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
        if let Some(bytes) = self.pages.get(&(page as u32)) {
            return &bytes[..];
        }
        match &self.under {
            Under::Copy(bytes) => bytes.page(page),
            Under::DataImage(None) => &ZERO,
            Under::DataImage(Some(image)) => (page * PAGE)
                .checked_sub(image.offset())
                .and_then(|start| image.bytes().get(start..start + PAGE))
                .unwrap_or(&ZERO),
        }
    }
}

static ZERO: Page = [0; PAGE];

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

    /// The bytes that these bases keep and `other` does not share with them.
    pub fn bytes_beside(&self, other: Option<&MemoryBases>) -> usize {
        self.0
            .iter()
            .map(|((instance, index), base)| {
                base.bytes_beside(other.and_then(|other| other.get(*instance, *index)))
            })
            .sum()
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

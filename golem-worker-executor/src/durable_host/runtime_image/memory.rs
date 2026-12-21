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
//! An agent keeps the bytes of each linear memory at two points: right after its core initializer,
//! the base of full images, and at its last image, the base of the next link. On Linux each base
//! is a sealed in-memory file, and the live memory is mapped copy-on-write onto the base of the
//! next link. A page the guest has not written since then is still the file's page, so
//! [`super::pagemap::written_pages`] lists the only pages a link must compare, and the base's bytes
//! are read through a shared mapping of the file instead of a copy in the heap. Elsewhere a base is
//! a copy of the bytes, and a link compares every page.

use super::pagemap::written_pages;
use std::sync::Arc;
use wasmtime::{AsContextMut, Memory};

/// The bytes of a memory at one point.
pub struct MemoryBase {
    bytes: BaseBytes,
}

enum BaseBytes {
    #[cfg(target_os = "linux")]
    File(linux::SealedFile),
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    Heap(Vec<u8>),
}

impl MemoryBase {
    /// Copies `bytes`.
    pub fn new(bytes: &[u8]) -> std::io::Result<MemoryBase> {
        #[cfg(target_os = "linux")]
        {
            linux::SealedFile::new(bytes).map(|file| MemoryBase {
                bytes: BaseBytes::File(file),
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            Ok(MemoryBase {
                bytes: BaseBytes::Heap(bytes.to_vec()),
            })
        }
    }

    pub fn bytes(&self) -> &[u8] {
        match &self.bytes {
            #[cfg(target_os = "linux")]
            BaseBytes::File(file) => file.bytes(),
            BaseBytes::Heap(bytes) => bytes,
        }
    }

    /// Makes `memory`, which has this base's length, hold this base's bytes. Where bases are
    /// files the memory is mapped copy-on-write onto the file, so that
    /// [`MemoryBase::candidates`] lists the pages written after this call; elsewhere the bytes
    /// are copied.
    pub fn map<T: 'static>(
        &self,
        store: impl AsContextMut<Data = T>,
        memory: &Memory,
    ) -> wasmtime::Result<()> {
        match &self.bytes {
            #[cfg(target_os = "linux")]
            BaseBytes::File(file) if file.bytes().is_empty() => Ok(()),
            #[cfg(target_os = "linux")]
            BaseBytes::File(file) => memory.snapshot_map_image(store, &file.image()?),
            BaseBytes::Heap(bytes) => {
                let mut store = store;
                memory
                    .data_mut(store.as_context_mut())
                    .copy_from_slice(bytes);
                Ok(())
            }
        }
    }

    /// The pages of `current` that may differ from this base, or `None` for every page. Only a
    /// memory that [`MemoryBase::map`] mapped onto this base, and that has not been remapped
    /// since, has candidates.
    pub fn candidates(&self, current: &[u8]) -> Option<Vec<u32>> {
        match &self.bytes {
            #[cfg(target_os = "linux")]
            BaseBytes::File(_) => written_pages(current),
            BaseBytes::Heap(_) => None,
        }
    }
}

/// The bases of every memory of an agent, by core instance position and memory index.
#[derive(Clone, Default)]
pub struct MemoryBases(pub Vec<((u32, u32), Arc<MemoryBase>)>);

impl MemoryBases {
    pub fn get(&self, instance: u32, index: u32) -> Option<&Arc<MemoryBase>> {
        self.0
            .iter()
            .find(|(key, _)| *key == (instance, index))
            .map(|(_, base)| base)
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};
    use std::fs::File;
    use std::os::unix::fs::FileExt;

    /// An in-memory file whose contents can no longer change, with a shared read-only mapping.
    pub(super) struct SealedFile {
        file: File,
        ptr: *const u8,
        len: usize,
    }

    // SAFETY: the mapping is read-only and the file is sealed, so the bytes never change.
    unsafe impl Send for SealedFile {}
    // SAFETY: as above.
    unsafe impl Sync for SealedFile {}

    impl SealedFile {
        pub(super) fn new(bytes: &[u8]) -> std::io::Result<SealedFile> {
            let file = File::from(memfd_create(
                "golem-runtime-image",
                MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
            )?);
            file.set_len(bytes.len() as u64)?;
            // Zero pages stay holes in the file, so they cost no memory.
            for (page, chunk) in bytes.chunks(super::super::codec::PAGE).enumerate() {
                if chunk.iter().any(|byte| *byte != 0) {
                    file.write_all_at(chunk, (page * super::super::codec::PAGE) as u64)?;
                }
            }
            fcntl_add_seals(
                &file,
                SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE,
            )?;
            let len = bytes.len();
            let ptr = if len == 0 {
                std::ptr::NonNull::<u8>::dangling().as_ptr().cast_const()
            } else {
                // SAFETY: maps the whole sealed file read-only; the mapping lives until drop.
                let ptr = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        len,
                        libc::PROT_READ,
                        libc::MAP_SHARED,
                        std::os::fd::AsRawFd::as_raw_fd(&file),
                        0,
                    )
                };
                if ptr == libc::MAP_FAILED {
                    return Err(std::io::Error::last_os_error());
                }
                ptr.cast::<u8>().cast_const()
            };
            Ok(SealedFile { file, ptr, len })
        }

        pub(super) fn bytes(&self) -> &[u8] {
            // SAFETY: `ptr` maps `len` bytes of a sealed file until drop.
            unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
        }

        pub(super) fn image(&self) -> wasmtime::Result<wasmtime::snapshot::MemoryImage> {
            // SAFETY: the file is sealed against writes, shrinking and growing, so its contents
            // never change while any mapping of it lives.
            unsafe { wasmtime::snapshot::MemoryImage::from_file(self.file.try_clone()?) }
        }
    }

    impl Drop for SealedFile {
        fn drop(&mut self) {
            if self.len != 0 {
                // SAFETY: unmaps the mapping made in `new`; no borrow of it outlives `self`.
                unsafe { libc::munmap(self.ptr.cast_mut().cast(), self.len) };
            }
        }
    }
}

#[cfg(test)]
mod tests;

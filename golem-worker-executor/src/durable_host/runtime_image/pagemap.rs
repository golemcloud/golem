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

//! Finds the pages of a linear memory that may have changed since its image was mapped.
//!
//! Wasmtime maps a memory's image copy-on-write from a file. A page that was written since then
//! is a private anonymous page; a page that was only read is still the file's page or the shared
//! zero page. `/proc/self/pagemap` tells them apart without touching the memory. The result is a
//! superset of the changed pages: the encoder compares every candidate with its base.

#[cfg(any(target_os = "linux", test))]
use super::codec::PAGE;

#[cfg(any(target_os = "linux", test))]
const PRESENT: u64 = 1 << 63;
#[cfg(any(target_os = "linux", test))]
const SWAPPED: u64 = 1 << 62;
#[cfg(any(target_os = "linux", test))]
const FILE_OR_SHARED_ANON: u64 = 1 << 61;

/// The numbers of the [`PAGE`](super::codec::PAGE)-sized pages of `memory` that were written since it was mapped,
/// or `None` when this host cannot tell, in which case every page is a candidate.
pub fn written_pages(memory: &[u8]) -> Option<Vec<u32>> {
    #[cfg(target_os = "linux")]
    {
        linux::written_pages(memory.as_ptr() as usize, memory.len())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = memory;
        None
    }
}

/// Whether the pagemap entry of a host page shows a page that may differ from the mapped file.
/// A swapped-out page is anonymous, so it was written. A present page was written when it is not
/// the file's page. Such a page is not always mapped exclusively: a forked process shares it
/// until either side writes. The shared zero page also counts, which only adds a comparison.
#[cfg(any(target_os = "linux", test))]
fn written(entry: u64) -> bool {
    entry & SWAPPED != 0 || (entry & PRESENT != 0 && entry & FILE_OR_SHARED_ANON == 0)
}

/// Appends to `out` the [`PAGE`] numbers of the host pages that [`written`] accepts in
/// `entries`, the pagemap entries of the host pages from number `first` on.
#[cfg(any(target_os = "linux", test))]
fn expand(entries: &[u64], first: usize, host_page: usize, out: &mut Vec<u32>) {
    let per_host_page = host_page / PAGE;
    for (host, _) in entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| written(**entry))
    {
        let host = first + host;
        out.extend((host * per_host_page..(host + 1) * per_host_page).map(|page| page as u32));
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::os::unix::fs::FileExt;

    /// The pagemap entries read at once.
    pub(super) const CHUNK: usize = 1024;

    pub(super) fn written_pages(start: usize, len: usize) -> Option<Vec<u32>> {
        // SAFETY: `sysconf` has no preconditions.
        let host_page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
        if !host_page.is_multiple_of(PAGE)
            || !start.is_multiple_of(host_page)
            || !len.is_multiple_of(host_page)
        {
            return None;
        }
        let file = std::fs::File::open("/proc/self/pagemap").ok()?;
        let count = len / host_page;
        let first = start / host_page;
        // The entries are read in chunks, so the scratch stays the same size for any memory.
        let mut bytes = [0u8; CHUNK * 8];
        let mut entries = [0u64; CHUNK];
        let mut pages = Vec::new();
        for chunk in (0..count).step_by(CHUNK) {
            let len = CHUNK.min(count - chunk);
            file.read_exact_at(&mut bytes[..len * 8], ((first + chunk) * 8) as u64)
                .ok()?;
            for (entry, bytes) in entries.iter_mut().zip(bytes[..len * 8].as_chunks::<8>().0) {
                *entry = u64::from_ne_bytes(*bytes);
            }
            expand(&entries[..len], chunk, host_page, &mut pages);
        }
        Some(pages)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    const EXCLUSIVE: u64 = 1 << 56;

    #[test]
    fn anonymous_and_swapped_pages_are_candidates_and_file_pages_are_not() {
        let entries = [
            0,                                         // never touched
            PRESENT | FILE_OR_SHARED_ANON,             // read from the image file
            PRESENT | FILE_OR_SHARED_ANON | EXCLUSIVE, // the file's page, mapped only here
            PRESENT | EXCLUSIVE,                       // written
            PRESENT,                                   // written, shared with a forked child
            SWAPPED | FILE_OR_SHARED_ANON,             // written, then swapped out
        ];
        let expanded = |first, host_page| {
            let mut out = vec![99];
            expand(&entries, first, host_page, &mut out);
            out
        };
        assert_eq!(expanded(0, PAGE), vec![99, 3, 4, 5]);
        assert_eq!(expanded(10, PAGE), vec![99, 13, 14, 15]);
        assert_eq!(
            expanded(0, 4 * PAGE),
            vec![99, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_write_into_a_private_file_mapping_is_found() {
        use std::io::Write;
        // SAFETY: `sysconf` has no preconditions.
        let host_page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        // More than two chunks of pagemap entries, so the reader crosses chunk boundaries.
        let host_pages = 2 * linux::CHUNK + 3;
        let len = host_pages * host_page;
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&vec![7u8; len]).unwrap();
        // SAFETY: a fresh private mapping of a file this test owns.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE,
                std::os::fd::AsRawFd::as_raw_fd(&file),
                0,
            )
        };
        assert_ne!(ptr, libc::MAP_FAILED);
        // SAFETY: the mapping is `len` bytes long and lives until the munmap below.
        let memory = unsafe { std::slice::from_raw_parts_mut(ptr.cast::<u8>(), len) };
        let read: u64 = memory.iter().map(|byte| u64::from(*byte)).sum();
        assert_eq!(read, 7 * len as u64);
        let hosts = [2, linux::CHUNK + 1, 2 * linux::CHUNK + 2];
        for host in hosts {
            memory[host * host_page + 1] = 1;
        }
        let found = written_pages(memory);
        // SAFETY: unmaps the mapping created above; `memory` is not used afterwards.
        assert_eq!(unsafe { libc::munmap(ptr, len) }, 0);
        let per = (host_page / PAGE) as u32;
        let expected: Vec<u32> = hosts
            .iter()
            .flat_map(|host| *host as u32 * per..(*host as u32 + 1) * per)
            .collect();
        assert_eq!(found, Some(expected));
    }
}

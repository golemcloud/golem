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

//! The request body of an HTTP `send`, as the frames under its `Start` record it.

use crate::timeline::PageStart;
use golem_common::model::oplog::payload::HostRequestP3HttpClientRequestBodyFrame;
use golem_common::model::oplog::payload::types::SerializableP3HttpRequestBodyFrame;
use golem_common::model::oplog::{OplogCursor, OplogIndex};
use golem_common::schema::{FromSchema, TypedSchemaValue};
use serde::ser::SerializeStruct;
use serde::{Serialize, Serializer};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

/// The most data frames that a body holds while it waits for the bytes before them. The worker
/// records at most four frames of a body at a time, so the frames of one recording need at most
/// three; the rest leaves room for frames that a restart recorded again.
const MAX_HELD: usize = 16;

/// The most data frames that hold the bytes of a body after the last full block of SHA-256.
/// A cursor names these frames instead of their bytes, so it holds no byte of the body; a body
/// whose bytes there come from more frames is not compared.
const MAX_TAIL_FRAMES: usize = 16;

/// The most bytes that SHA-256 hashes: their length in bits fits in 64 bits.
const MAX_LENGTH: u64 = u64::MAX / 8;

/// The request body of a send, from the frames under its `Start` before its `End`: the SHA-256
/// of its bytes, merged from its `Data` frames by offset, its first trailers and its terminal
/// frame, `End` or `Error`. The worker records the frames by concurrent appends, so the oplog
/// can hold them in another order than their offsets, and the terminal frame before the last
/// data. A data frame after the covered bytes waits until the bytes before it come. Two bodies
/// with the same bytes, trailers and terminal frame are equal, however the worker cut the bytes
/// into frames and in whatever order it recorded them. A restart that resumed the recording at
/// an offset that an earlier frame covered adds only the bytes after the covered part, as the
/// guest produces the same bytes again.
///
/// The diff compares a body only where the oplog shows that it is complete
/// ([`RequestBody::finish`]); otherwise the output marks it as not compared.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RequestBody {
    bytes: Sha256Stream,
    /// The data frames that hold the bytes after the last full block, in the order in which
    /// their bytes were hashed. After a cursor, the bytes of the stream after the last full
    /// block are empty until a page reads these frames again.
    tail: Vec<HeldFrame>,
    /// The data frames after the covered bytes, until the bytes before them come.
    held: Vec<HeldFrame>,
    /// The SHA-256 of the payload of the first trailers frame.
    trailers: Option<[u8; 32]>,
    terminal: Option<Terminal>,
    /// The frames do not show the body: a frame that the diff cannot read, more than
    /// [`MAX_HELD`] held frames or [`MAX_TAIL_FRAMES`] frames after the last full block, or a
    /// frame that a later page did not find again.
    lost: bool,
    /// Whether the diff compares the body.
    compared: bool,
}

/// A data frame of a body that a cursor names by its offset and its index.
#[derive(Debug, Clone, PartialEq)]
struct HeldFrame {
    offset: u64,
    /// Where a page that reads the frame again starts: the index of the frame, with the
    /// component revision there when the diff knows it.
    at: PageStart,
    /// The bytes of the frame, or `None` after a cursor until a page reads the frame again.
    bytes: Option<Vec<u8>>,
}

/// The terminal frame of a body: an `Error` holds the SHA-256 of its payload.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Terminal {
    End,
    Error([u8; 32]),
}

impl RequestBody {
    /// Adds the frame at `index` with `payload`, a frame of the body, as the worker records it.
    /// The first trailers count, and an `Error` counts over an `End`, as for the worker.
    pub(crate) fn add(&mut self, index: OplogIndex, payload: &TypedSchemaValue) {
        if self.lost {
            return;
        }
        use SerializableP3HttpRequestBodyFrame as F;
        let frame = HostRequestP3HttpClientRequestBodyFrame::from_value(payload.value());
        match frame.map(|recorded| recorded.frame) {
            Ok(F::Data { offset, bytes }) => {
                self.held.push(HeldFrame {
                    offset,
                    at: PageStart::From(index),
                    bytes: Some(bytes),
                });
                self.release();
            }
            Ok(F::Trailers(_)) => {
                self.trailers.get_or_insert_with(|| digest(payload));
            }
            Ok(F::End) => {
                self.terminal.get_or_insert(Terminal::End);
            }
            Ok(F::Error(_)) => self.terminal = Some(Terminal::Error(digest(payload))),
            Err(_) => self.lose(),
        }
    }

    /// Hashes the held frames that the covered bytes reach, in the order of their offsets.
    fn release(&mut self) {
        self.held.sort_by_key(|frame| frame.offset);
        while let Some(frame) = self.held.first()
            && frame.offset <= self.bytes.length
        {
            let frame = self.held.remove(0);
            let Some(bytes) = &frame.bytes else {
                return self.lose();
            };
            let covered = (self.bytes.length - frame.offset) as usize;
            let Some(new) = bytes.get(covered..).filter(|new| !new.is_empty()) else {
                continue;
            };
            if !self.bytes.update(new) {
                return self.lose();
            }
            self.tail.push(frame);
            let block_end = self.bytes.length - self.bytes.tail.len() as u64;
            self.tail.retain(|frame| frame.end() > block_end);
        }
        if self.held.len() > MAX_HELD || self.tail.len() > MAX_TAIL_FRAMES {
            self.lose();
        }
    }

    /// Puts back the bytes after the last full block from the frames of `tail`, once a page
    /// read each of them again.
    fn restore_tail(&mut self) {
        if !self.bytes.tail.is_empty() || self.tail.iter().any(|frame| frame.bytes.is_none()) {
            return;
        }
        let length = self.bytes.length;
        let mut at = length / 64 * 64;
        let mut tail = Vec::new();
        for frame in &self.tail {
            let bytes = frame.bytes.as_deref().unwrap_or_default();
            let skip = at.checked_sub(frame.offset).map(|skip| skip as usize);
            let Some(new) = skip.and_then(|skip| bytes.get(skip..)) else {
                return self.lose();
            };
            let new = &new[..new.len().min((length - at) as usize)];
            tail.extend_from_slice(new);
            at += new.len() as u64;
        }
        if at != length {
            return self.lose();
        }
        self.bytes.tail = tail;
    }

    fn lose(&mut self) {
        *self = Self {
            lost: true,
            ..Self::default()
        };
    }

    /// Ends the body at the end of its send, whose result has `recording_complete_at_end` set
    /// to `complete_at_end`. The oplog shows the body complete when the flag is true, so that
    /// every frame lies before the `End`, and those frames hold the terminal frame and every
    /// byte up to the last. Only then does the diff compare the body.
    pub(crate) fn finish(&mut self, complete_at_end: Option<bool>) {
        self.compared = complete_at_end == Some(true)
            && !self.lost
            && self.held.is_empty()
            && self.terminal.is_some();
        if self.compared {
            // A finished body goes into no cursor, and where its frames lie does not count.
            self.tail.clear();
        } else {
            self.lose();
        }
    }

    /// Whether the diff compares the body.
    pub(crate) fn compared(&self) -> bool {
        self.compared
    }

    /// Sets where a page reads each held frame again, from `starts`, the starts of the entries
    /// that the diff read, so that the worker does not scan the oplog before a frame for its
    /// component revision.
    pub(crate) fn locate(&mut self, starts: &HashMap<OplogIndex, PageStart>) {
        for frame in self.held.iter_mut().chain(&mut self.tail) {
            if let PageStart::From(index) = frame.at
                && let Some(start) = starts.get(&index)
            {
                frame.at = start.clone();
            }
        }
    }

    /// Where a page reads again each frame that a cursor left without its bytes.
    pub(crate) fn unread(&self) -> Vec<PageStart> {
        self.tail
            .iter()
            .chain(&self.held)
            .filter(|frame| frame.bytes.is_none())
            .map(|frame| frame.at.clone())
            .collect()
    }

    /// Puts back the bytes of the frame at `at` from `payload`, the payload of the frame of this
    /// body that a page read there, or `None` when the page read no such frame. Once every frame
    /// after the last full block is back, the body has its bytes there again.
    pub(crate) fn read_again(&mut self, at: &PageStart, payload: Option<&TypedSchemaValue>) {
        if self.lost {
            return;
        }
        let frame = payload.and_then(|payload| {
            HostRequestP3HttpClientRequestBodyFrame::from_value(payload.value()).ok()
        });
        let unread = self
            .tail
            .iter_mut()
            .chain(&mut self.held)
            .find(|frame| &frame.at == at && frame.bytes.is_none());
        match (unread, frame) {
            (
                Some(unread),
                Some(HostRequestP3HttpClientRequestBodyFrame {
                    frame: SerializableP3HttpRequestBodyFrame::Data { offset, bytes },
                }),
            ) if offset == unread.offset => unread.bytes = Some(bytes),
            _ => return self.lose(),
        }
        self.restore_tail();
    }

    /// The length of the body in bytes.
    pub fn length(&self) -> u64 {
        self.bytes.length
    }

    /// The SHA-256 of the bytes of the body.
    pub fn sha256(&self) -> [u8; 32] {
        self.bytes.finalize()
    }

    /// The SHA-256 of the trailers and the terminal frame of the body.
    fn trailers_sha256(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        match &self.trailers {
            Some(trailers) => {
                hash.update([1]);
                hash.update(trailers);
            }
            None => hash.update([0]),
        }
        match &self.terminal {
            Some(Terminal::End) => hash.update([1]),
            Some(Terminal::Error(error)) => {
                hash.update([2]);
                hash.update(error);
            }
            None => hash.update([0]),
        }
        hash.finalize().into()
    }

    /// The body as a part of a diff cursor: `x` for a lost body, and otherwise
    /// `<length>-<state>-<tail>-<trailers>-<terminal>-<held>`. The state of the digest and the
    /// digest of the trailers are hexadecimal. The frames that hold the bytes after the last full
    /// block (`tail`) and the held frames are `<offset>@<index>`, with `r<revision>` when the
    /// component revision at the frame is known, separated by `,`, so the cursor holds no byte
    /// of the body. `n` stands for no such frame, no trailers or no terminal frame. The terminal
    /// frame is `e` for `End` and `f<digest>` for `Error`.
    pub(crate) fn to_cursor(&self) -> String {
        if self.lost {
            return "x".to_string();
        }
        let state = self
            .bytes
            .state
            .iter()
            .map(|word| format!("{word:08x}"))
            .collect::<String>();
        let trailers = self
            .trailers
            .as_ref()
            .map_or("n".to_string(), |trailers| hex(trailers));
        let terminal = match &self.terminal {
            None => "n".to_string(),
            Some(Terminal::End) => "e".to_string(),
            Some(Terminal::Error(error)) => format!("f{}", hex(error)),
        };
        format!(
            "{}-{state}-{}-{trailers}-{terminal}-{}",
            self.bytes.length,
            frames_to_cursor(&self.tail),
            frames_to_cursor(&self.held)
        )
    }

    /// The body that [`RequestBody::to_cursor`] wrote, or `None` when `value` is not one. Its
    /// held frames have no bytes until a page reads them again.
    pub(crate) fn from_cursor(value: &str) -> Option<Self> {
        if value == "x" {
            return Some(Self {
                lost: true,
                ..Self::default()
            });
        }
        let [length, state, tail, trailers, terminal, held] =
            value.split('-').collect::<Vec<_>>()[..]
        else {
            return None;
        };
        let length = length
            .parse::<u64>()
            .ok()
            .filter(|length| *length <= MAX_LENGTH)?;
        let state = unhex(state)?;
        if state.len() != 32 {
            return None;
        }
        let mut words = [0u32; 8];
        for (word, bytes) in words.iter_mut().zip(state.as_chunks::<4>().0) {
            *word = u32::from_be_bytes(*bytes);
        }
        let tail = frames_from_cursor(tail)?;
        // The frames after the last full block are in the order in which their bytes were
        // hashed, which a restart that recorded a part again can make another order than their
        // offsets. The first starts at or before the block, and a body after a full block has
        // none. A frame whose bytes do not continue the ones before loses the body on the page
        // that reads it again.
        let block_end = length / 64 * 64;
        let fits = match tail.first() {
            None => block_end == length,
            Some(first) => first.offset <= block_end && block_end < length,
        };
        if tail.len() > MAX_TAIL_FRAMES || !fits || tail.iter().any(|frame| frame.offset >= length)
        {
            return None;
        }
        let trailers = match trailers {
            "n" => None,
            trailers => Some(<[u8; 32]>::try_from(unhex(trailers)?).ok()?),
        };
        let terminal = match terminal {
            "n" => None,
            "e" => Some(Terminal::End),
            error => Some(Terminal::Error(
                <[u8; 32]>::try_from(unhex(error.strip_prefix('f')?)?).ok()?,
            )),
        };
        let held = frames_from_cursor(held)?;
        // A frame waits only for bytes before it, and a body holds a bounded number of frames.
        if held.len() > MAX_HELD || held.iter().any(|frame| frame.offset <= length) {
            return None;
        }
        Some(Self {
            bytes: Sha256Stream {
                state: words,
                tail: Vec::new(),
                length,
            },
            tail,
            held,
            trailers,
            terminal,
            lost: false,
            compared: false,
        })
    }

    /// The body of `bytes` as the frames before the `End` of a send record it, with its terminal
    /// frame `End` when `complete`, and compared when the frames show it complete.
    #[cfg(test)]
    pub(crate) fn of(bytes: &[u8], complete: bool) -> Self {
        let mut body = Self::default();
        assert!(body.bytes.update(bytes));
        if complete {
            body.terminal = Some(Terminal::End);
        }
        body.finish(Some(true));
        body
    }

    /// A body whose recording is still open, with `bytes`, whose bytes after the last full
    /// block come from the frames of `tail` (offset and where a page reads it), and a data frame
    /// at `offset` held from the frame at `at`, as a cursor reads it back.
    #[cfg(test)]
    pub(crate) fn open(
        bytes: &[u8],
        tail: Vec<(u64, PageStart)>,
        offset: u64,
        at: PageStart,
    ) -> Self {
        let mut body = Self::default();
        assert!(body.bytes.update(bytes));
        body.bytes.tail.clear();
        let frame = |(offset, at)| HeldFrame {
            offset,
            at,
            bytes: None,
        };
        body.tail = tail.into_iter().map(frame).collect();
        body.held.push(frame((offset, at)));
        body
    }
}

impl Serialize for RequestBody {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if !self.compared {
            let mut body = serializer.serialize_struct("RequestBody", 1)?;
            body.serialize_field("compared", &false)?;
            return body.end();
        }
        let mut body = serializer.serialize_struct("RequestBody", 4)?;
        body.serialize_field("compared", &true)?;
        body.serialize_field("length", &self.length())?;
        body.serialize_field("sha256", &hex(&self.sha256()))?;
        body.serialize_field("trailersSha256", &hex(&self.trailers_sha256()))?;
        body.end()
    }
}

impl HeldFrame {
    /// The offset after the last byte of the frame, or its offset when the diff does not hold its
    /// bytes.
    fn end(&self) -> u64 {
        self.offset + self.bytes.as_ref().map_or(0, |bytes| bytes.len() as u64)
    }
}

/// `frames` as a part of a cursor: `<offset>@<index>`, with `r<revision>` when the component
/// revision at the frame is known, separated by `,`, or `n` for none.
fn frames_to_cursor(frames: &[HeldFrame]) -> String {
    if frames.is_empty() {
        return "n".to_string();
    }
    frames
        .iter()
        .map(|frame| match &frame.at {
            PageStart::Cursor(cursor) => format!(
                "{}@{}r{}",
                frame.offset, cursor.next_oplog_index, cursor.current_component_revision
            ),
            PageStart::From(index) => format!("{}@{index}", frame.offset),
            PageStart::RetainedStart => unreachable!("a frame of a body has an index"),
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// The frames that [`frames_to_cursor`] wrote, without their bytes.
fn frames_from_cursor(value: &str) -> Option<Vec<HeldFrame>> {
    if value == "n" {
        return Some(Vec::new());
    }
    value
        .split(',')
        .map(|frame| {
            let (offset, at) = frame.split_once('@')?;
            let at = match at.split_once('r') {
                Some((index, revision)) => PageStart::Cursor(OplogCursor {
                    next_oplog_index: index.parse().ok()?,
                    current_component_revision: revision.parse().ok()?,
                    query_hash: String::new(),
                }),
                None => PageStart::From(OplogIndex::from_u64(at.parse().ok()?)),
            };
            Some(HeldFrame {
                offset: offset.parse().ok()?,
                at,
                bytes: None,
            })
        })
        .collect()
}

/// The SHA-256 of the JSON of `payload`, with the entries of each map in the order of their keys.
fn digest(payload: &TypedSchemaValue) -> [u8; 32] {
    let value = super::with_sorted_maps(payload.clone());
    Sha256::digest(serde_json::to_vec(value.value()).unwrap_or_default()).into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).ok())
        .collect()
}

/// A SHA-256 whose state can be stored, so that a later diff page can go on hashing.
#[derive(Debug, Clone, PartialEq)]
struct Sha256Stream {
    state: [u32; 8],
    /// The bytes after the last full block, fewer than 64.
    tail: Vec<u8>,
    length: u64,
}

impl Default for Sha256Stream {
    fn default() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            tail: Vec::new(),
            length: 0,
        }
    }
}

impl Sha256Stream {
    /// Hashes `bytes` after the bytes before, or returns `false` when the body would grow longer
    /// than SHA-256 hashes.
    #[must_use]
    fn update(&mut self, bytes: &[u8]) -> bool {
        let Some(length) = self
            .length
            .checked_add(bytes.len() as u64)
            .filter(|length| *length <= MAX_LENGTH)
        else {
            return false;
        };
        self.length = length;
        self.tail.extend_from_slice(bytes);
        let full = self.tail.len() / 64 * 64;
        compress(&mut self.state, &self.tail[..full]);
        self.tail.drain(..full);
        true
    }

    fn finalize(&self) -> [u8; 32] {
        let mut state = self.state;
        let mut last = self.tail.clone();
        last.push(0x80);
        while last.len() % 64 != 56 {
            last.push(0);
        }
        last.extend_from_slice(&(self.length * 8).to_be_bytes());
        compress(&mut state, &last);
        let mut digest = [0; 32];
        for (word, bytes) in state.iter().zip(digest.as_chunks_mut::<4>().0) {
            bytes.copy_from_slice(&word.to_be_bytes());
        }
        digest
    }
}

/// Compresses `blocks`, a whole number of 64-byte blocks, into `state`.
fn compress(state: &mut [u32; 8], blocks: &[u8]) {
    let blocks = blocks
        .as_chunks::<64>()
        .0
        .iter()
        .map(|block| sha2::digest::generic_array::GenericArray::clone_from_slice(block))
        .collect::<Vec<_>>();
    sha2::compress256(state, &blocks);
}

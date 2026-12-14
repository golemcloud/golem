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

use golem_common::model::oplog::payload::HostRequestP3HttpClientRequestBodyFrame;
use golem_common::model::oplog::payload::types::SerializableP3HttpRequestBodyFrame;
use golem_common::schema::{FromSchema, TypedSchemaValue};
use serde::ser::SerializeStruct;
use serde::{Serialize, Serializer};
use sha2::{Digest, Sha256};

/// The request body of a send: the SHA-256 of its bytes, merged from its `Data` frames by offset,
/// and a SHA-256 chain over its other frames, the trailers and the terminal frame. Two bodies
/// with the same bytes and the same other frames are equal, however the worker cut the bytes
/// into frames. A restart that resumed the recording at an offset that an earlier frame covered
/// adds only the bytes after the covered part, as the guest produces the same bytes again.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RequestBody {
    bytes: Sha256Stream,
    /// The chain over the frames that are not `Data` at the end of the covered bytes, in frame
    /// order.
    trailers: Option<[u8; 32]>,
    /// Whether the body has its terminal frame, `End` or `Error`.
    complete: bool,
}

impl RequestBody {
    /// Adds the frame `payload`, the next frame of the body, as the worker records it. A frame
    /// after the terminal frame does not count.
    pub(crate) fn add(&mut self, payload: &TypedSchemaValue) {
        if self.complete {
            return;
        }
        use SerializableP3HttpRequestBodyFrame as F;
        let frame = HostRequestP3HttpClientRequestBodyFrame::from_value(payload.value());
        match frame.map(|recorded| recorded.frame) {
            Ok(F::Data { offset, bytes }) if offset <= self.bytes.length => {
                let covered = (self.bytes.length - offset) as usize;
                if let Some(new) = bytes.get(covered..) {
                    self.bytes.update(new);
                }
            }
            Ok(F::End | F::Error(_)) => {
                self.chain(payload);
                self.complete = true;
            }
            _ => self.chain(payload),
        }
    }

    fn chain(&mut self, payload: &TypedSchemaValue) {
        let value = super::with_sorted_maps(payload.clone());
        let mut hash = Sha256::new();
        hash.update(self.trailers.unwrap_or_default());
        hash.update(serde_json::to_vec(value.value()).unwrap_or_default());
        self.trailers = Some(hash.finalize().into());
    }

    /// Whether the body has its terminal frame.
    pub(crate) fn complete(&self) -> bool {
        self.complete
    }

    /// The length of the body in bytes.
    pub fn length(&self) -> u64 {
        self.bytes.length
    }

    /// The SHA-256 of the bytes of the body.
    pub fn sha256(&self) -> [u8; 32] {
        self.bytes.finalize()
    }

    /// The body as a part of a diff cursor: `<length>-<state>-<tail>-<trailers>-<complete>`.
    /// The state of the digest, the bytes after its last full block and the chain over the
    /// trailers are hexadecimal, `n` stands for no trailers, and `c` or `o` for a body that has
    /// or has not its terminal frame.
    pub(crate) fn to_cursor(&self) -> String {
        let state = self
            .bytes
            .state
            .iter()
            .map(|word| format!("{word:08x}"))
            .collect::<String>();
        let trailers = self
            .trailers
            .as_ref()
            .map_or("n".to_string(), |chain| hex(chain));
        let complete = if self.complete { "c" } else { "o" };
        format!(
            "{}-{state}-{}-{trailers}-{complete}",
            self.bytes.length,
            hex(&self.bytes.tail)
        )
    }

    /// The body that [`RequestBody::to_cursor`] wrote, or `None` when `value` is not one.
    pub(crate) fn from_cursor(value: &str) -> Option<Self> {
        let [length, state, tail, trailers, complete] = value.split('-').collect::<Vec<_>>()[..]
        else {
            return None;
        };
        let length = length.parse::<u64>().ok()?;
        let state = unhex(state)?;
        if state.len() != 32 {
            return None;
        }
        let mut words = [0u32; 8];
        for (word, bytes) in words.iter_mut().zip(state.as_chunks::<4>().0) {
            *word = u32::from_be_bytes(*bytes);
        }
        let tail = unhex(tail)?;
        if tail.len() as u64 != length % 64 {
            return None;
        }
        let trailers = match trailers {
            "n" => None,
            chain => Some(<[u8; 32]>::try_from(unhex(chain)?).ok()?),
        };
        let complete = match complete {
            "c" => true,
            "o" => false,
            _ => return None,
        };
        Some(Self {
            bytes: Sha256Stream {
                state: words,
                tail,
                length,
            },
            trailers,
            complete,
        })
    }

    /// The body of `bytes`, with its terminal frame `End` when `complete`.
    #[cfg(test)]
    pub(crate) fn of(bytes: &[u8], complete: bool) -> Self {
        use golem_common::schema::IntoTypedSchemaValue;
        let mut body = Self::default();
        body.bytes.update(bytes);
        if complete {
            let frame = SerializableP3HttpRequestBodyFrame::End;
            body.add(
                &HostRequestP3HttpClientRequestBodyFrame { frame }
                    .into_typed_schema_value()
                    .unwrap(),
            );
        }
        body
    }
}

impl Serialize for RequestBody {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut body = serializer.serialize_struct("RequestBody", 3)?;
        body.serialize_field("length", &self.length())?;
        body.serialize_field("sha256", &hex(&self.sha256()))?;
        if let Some(trailers) = &self.trailers {
            body.serialize_field("trailersSha256", &hex(trailers))?;
        } else {
            body.skip_field("trailersSha256")?;
        }
        body.end()
    }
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
    fn update(&mut self, bytes: &[u8]) {
        self.length += bytes.len() as u64;
        self.tail.extend_from_slice(bytes);
        let full = self.tail.len() / 64 * 64;
        compress(&mut self.state, &self.tail[..full]);
        self.tail.drain(..full);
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

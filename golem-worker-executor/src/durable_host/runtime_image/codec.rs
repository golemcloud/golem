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

//! The stored form of a runtime image: the state of an agent's component instance, and of the
//! invocations that were in flight in it.
//!
//! Each linear memory is stored as the 4 KiB pages that differ from a base, each page XORed with
//! the base's page and the whole run compressed with zstd. The encoder and the decoder stream the
//! run one page at a time, so neither holds the uncompressed run. The base of a full image is the
//! memory a fresh instance starts with; the base of a link is the memory of the last full image,
//! and each link records its ordinal on that full image.
//! Globals, tables, dropped segments, the GC heap, the handle tables and the agent-wide host
//! state are small and are stored whole in every image. An image names what it may restore into
//! ([`ImageBinding`]); anything else is a miss.
//!
//! An image holds a list of Stores ([`StoreImage`]). It has exactly one, the agent's own.

use crate::durable_host::TcpSocketStreamDirection;
use crate::durable_host::golem::recipe::SpanChainRecord;
use crate::durable_host::p3::http::ResendRecord;
use desert_rust::{
    BinaryCodec, BinaryDeserializer, BinaryInput, BinarySerializer, DeserializationContext, Options,
};
use golem_common::base_model::diff::Hash;
use golem_common::base_model::oplog::RuntimeImageOpenEntries;
use golem_common::model::component::ComponentRevision;
use golem_common::model::durable_stream::{
    SessionStreamRole, StreamOffset, StreamRegistrationInvocation,
};
use golem_common::model::invocation_context::SpanId;
use golem_common::model::oplog::{DurableInvocationId, OplogIndex};
use golem_common::model::retry_policy::NamedRetryPolicy;
use golem_common::model::{AgentFingerprint, AgentId, InvocationId};
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::io::{Read, Write};
use std::sync::Arc;

/// The format of the images this executor writes and reads. An image of another format is a
/// miss.
pub const FORMAT_VERSION: u32 = 11;

/// The page size of the delta encoding. Wasm pages are 64 KiB, so every memory length is a
/// multiple of it.
pub const PAGE: usize = 4096;

/// The largest memory an image holds: the largest 32-bit linear memory.
pub const MAX_MEMORY_BYTES: u64 = 1 << 32;

/// The most images in a chain: a full image and its links. The executor writes a full image
/// long before a chain gets this long.
pub const MAX_CHAIN_LEN: usize = 256;

const ZSTD_LEVEL: i32 = 1;

/// The bytes that the encoder of a memory may write beyond `zstd::zstd_safe::compress_bound` of
/// its input: the frame header and the epilogue of a streamed frame.
pub const ENCODE_SLACK: usize = 1024;

/// A buffer that takes writes only up to the capacity that it was made with, so it never
/// allocates more than that.
struct CappedBuffer(Vec<u8>);

impl std::io::Write for CappedBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.len() > self.0.capacity() - self.0.len() {
            return Err(std::io::Error::other(
                "the encoded pages outgrow the buffer that the capture reserved",
            ));
        }
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The most bytes that one node of a retry policy tree, with its allocation, holds in memory.
/// Each node takes at least one byte of its serialized form, so a policy holds at most this many
/// bytes per serialized byte.
const POLICY_NODE_BYTES: usize = 128;

/// The bytes that one entry of a `BTreeMap` holds beside its key and value.
const MAP_ENTRY_BYTES: usize = 64;

/// A bound of the bytes that the trees and strings of `policy` hold in memory.
pub(crate) fn policy_bytes(policy: &NamedRetryPolicy) -> Result<usize, EncodeError> {
    desert_rust::serialized_size(policy)
        .map(|size| size * POLICY_NODE_BYTES)
        .map_err(|error| EncodeError(error.to_string()))
}

/// A bound of the bytes that `mutations`, the retry policy overlay of an agent, holds in memory.
pub fn retry_policy_mutation_bytes(
    mutations: &BTreeMap<String, Option<NamedRetryPolicy>>,
) -> Result<usize, EncodeError> {
    let mut bytes = 0;
    for (name, policy) in mutations {
        let tree = match policy {
            Some(policy) => policy_bytes(policy)?,
            None => 0,
        };
        bytes += MAP_ENTRY_BYTES
            + std::mem::size_of::<(String, Option<NamedRetryPolicy>)>()
            + name.capacity()
            + tree;
    }
    Ok(bytes)
}

/// What an image may restore into. The oplog index of the image is not part of it: the image is
/// written before its `Snapshot` entry gets an index, and a restore takes the index from the
/// entry.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct ImageBinding {
    pub format_version: u32,
    pub agent_id: AgentId,
    pub fingerprint: AgentFingerprint,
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
    /// The bytes are not the bytes the oplog entry recorded.
    Digest,
    Decode(String),
    Shape(String),
}

impl std::fmt::Display for ImageMiss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImageMiss::Binding { expected, found } => {
                write!(f, "the image is bound to {found:?}, not to {expected:?}")
            }
            ImageMiss::Digest => write!(f, "the image bytes do not match the recorded digest"),
            ImageMiss::Decode(reason) => write!(f, "the image does not decode: {reason}"),
            ImageMiss::Shape(reason) => {
                write!(f, "the image does not match the instance: {reason}")
            }
        }
    }
}

/// Why an idle instance cannot be imaged now. The agent takes no snapshot this interval.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decline(pub String);

impl std::fmt::Display for Decline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why an image cannot be written.
#[derive(Debug)]
pub struct EncodeError(pub String);

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the image cannot be encoded: {}", self.0)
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
    /// The numbers of the stored pages, strictly ascending.
    pub pages: Vec<u32>,
    /// The stored pages, each XORed with the base's page, concatenated and compressed.
    pub xored: Vec<u8>,
}

/// The pages of a memory that a delta is encoded against or applied to.
pub trait Pages {
    /// The length of the memory, in bytes.
    fn byte_len(&self) -> usize;

    /// The bytes of `page`, or zeros past the end of the memory.
    fn page(&self, page: usize) -> &[u8];
}

static ZERO_PAGE: [u8; PAGE] = [0; PAGE];

impl Pages for [u8] {
    fn byte_len(&self) -> usize {
        self.len()
    }

    fn page(&self, page: usize) -> &[u8] {
        self.get(page * PAGE..(page + 1) * PAGE)
            .unwrap_or(&ZERO_PAGE)
    }
}

/// A memory as its length and the bytes of the pages that deltas wrote on top of a base.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WrittenPages {
    pub byte_len: usize,
    pub pages: BTreeMap<u32, Arc<[u8; PAGE]>>,
}

impl MemoryDelta {
    /// Encodes `current` against `base`. `candidates` lists the only pages that can differ, such
    /// as the pages written since `base` was taken, in any order; `None` compares every page. A
    /// page past the end of `base` is compared with zeros.
    pub fn encode(
        instance: u32,
        index: u32,
        base: &(impl Pages + ?Sized),
        current: &[u8],
        candidates: Option<&[u32]>,
    ) -> Result<MemoryDelta, EncodeError> {
        if !current.len().is_multiple_of(PAGE) || current.len() as u64 > MAX_MEMORY_BYTES {
            return Err(EncodeError(format!(
                "memory {index} of core instance {instance} has {} bytes",
                current.len()
            )));
        }
        let page_count = current.len() / PAGE;
        let differs = |page: usize| base.page(page) != &current[page * PAGE..(page + 1) * PAGE];
        let pages: Vec<u32> = match candidates {
            Some(candidates) => {
                let mut candidates = candidates.to_vec();
                candidates.sort_unstable();
                candidates.dedup();
                candidates
                    .into_iter()
                    .filter(|page| (*page as usize) < page_count && differs(*page as usize))
                    .collect()
            }
            None => (0..page_count)
                .filter(|page| differs(*page))
                .map(|page| page as u32)
                .collect(),
        };
        let encode_error = |error: std::io::Error| EncodeError(error.to_string());
        // The output buffer holds the most that zstd writes, and it refuses to grow past what the
        // capture reserved for it.
        let output = CappedBuffer(Vec::with_capacity(
            zstd::zstd_safe::compress_bound(pages.len() * PAGE) + ENCODE_SLACK,
        ));
        let mut encoder = zstd::stream::Encoder::new(output, ZSTD_LEVEL).map_err(encode_error)?;
        encoder
            .set_pledged_src_size(Some((pages.len() * PAGE) as u64))
            .map_err(encode_error)?;
        let mut xored = [0u8; PAGE];
        for page in &pages {
            let start = *page as usize * PAGE;
            for ((xored, current), base) in xored
                .iter_mut()
                .zip(&current[start..start + PAGE])
                .zip(base.page(*page as usize))
            {
                *xored = current ^ base;
            }
            encoder.write_all(&xored).map_err(encode_error)?;
        }
        let CappedBuffer(mut xored) = encoder.finish().map_err(encode_error)?;
        xored.shrink_to_fit();
        Ok(MemoryDelta {
            instance,
            index,
            byte_len: current.len() as u64,
            pages,
            xored,
        })
    }

    /// Checks the length and the page list without decompressing anything.
    fn check(&self) -> Result<usize, ImageMiss> {
        if self.byte_len > MAX_MEMORY_BYTES || !self.byte_len.is_multiple_of(PAGE as u64) {
            return Err(ImageMiss::Decode(format!(
                "memory {} of instance {} has a length of {} bytes",
                self.index, self.instance, self.byte_len
            )));
        }
        let page_count = (self.byte_len / PAGE as u64) as usize;
        if self.pages.len() > page_count
            || self.pages.windows(2).any(|pair| pair[0] >= pair[1])
            || self
                .pages
                .last()
                .is_some_and(|page| *page as usize >= page_count)
        {
            return Err(ImageMiss::Decode(format!(
                "memory {} of instance {} lists pages that are not unique, ascending and inside \
                 its {page_count} pages",
                self.index, self.instance
            )));
        }
        Ok(self.byte_len as usize)
    }

    /// Applies this delta to `memory`, the pages written on top of `base`, which together hold
    /// the memory this delta was encoded against, and leaves the encoded memory in them.
    pub fn apply(
        &self,
        base: &(impl Pages + ?Sized),
        memory: &mut WrittenPages,
    ) -> Result<(), ImageMiss> {
        let byte_len = self.check()?;
        if byte_len < memory.byte_len {
            return Err(ImageMiss::Shape(format!(
                "memory {} of instance {} shrank from {} to {byte_len} bytes",
                self.index, self.instance, memory.byte_len
            )));
        }
        let short = |error: std::io::Error| {
            ImageMiss::Decode(format!(
                "the pages of memory {} of instance {} do not decode into its {} pages: {error}",
                self.index,
                self.instance,
                self.pages.len()
            ))
        };
        let mut decoder =
            zstd::stream::read::Decoder::with_buffer(&self.xored[..]).map_err(short)?;
        // A failure leaves `memory` partly written; the caller discards it with the chain.
        let mut xored = [0u8; PAGE];
        for page in &self.pages {
            decoder.read_exact(&mut xored).map_err(short)?;
            // A page that an earlier image of the chain wrote takes this delta in place.
            let bytes = match memory.pages.entry(*page) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let mut bytes = Arc::new([0u8; PAGE]);
                    Arc::make_mut(&mut bytes).copy_from_slice(base.page(*page as usize));
                    entry.insert(bytes)
                }
            };
            for (byte, x) in Arc::make_mut(bytes).iter_mut().zip(xored) {
                *byte ^= x;
            }
        }
        if decoder.read(&mut [0u8; 1]).map_err(short)? != 0 {
            return Err(ImageMiss::Decode(format!(
                "the pages of memory {} of instance {} decode into more than its {} pages",
                self.index,
                self.instance,
                self.pages.len()
            )));
        }
        memory.byte_len = byte_len;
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

/// A table, entry by entry. A table of GC references is stored as nulls: a capture declines
/// when such a table holds a reference, and when a table holds any other kind of reference.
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
    pub state: [u32; 5],
    pub bytes: Vec<u8>,
    pub func_refs: Vec<Option<FuncRef>>,
    pub types: Vec<(u32, TypeKey)>,
    pub capacity: u64,
    pub last_post_gc_allocated_bytes: Option<u64>,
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
    /// The representation of the resource at capture. A record of a resource that refers to
    /// another names it by this value.
    pub rep: u32,
    /// The name of the recipe that recreates the resource.
    pub recipe: String,
    pub payload: Vec<u8>,
    /// The capture-time representations of the resources this one refers to. They are
    /// recreated before it.
    pub depends: Vec<u32>,
}

/// The guest tasks that wait in their async callback, and what they wait for, as
/// `wasmtime::snapshot::SuspendedImage`. It is empty for an idle instance.
#[derive(Clone, Debug, Default, PartialEq, BinaryCodec)]
pub struct GuestTasks {
    pub tasks: Vec<GuestTaskImage>,
    pub sets: Vec<WaitableSet>,
    pub calls: Vec<HostCallImage>,
    pub streams: Vec<GuestStream>,
    pub host_ends: Vec<HostEndRecord>,
}

/// A waiting guest task, as `wasmtime::snapshot::TaskImage`, with its context slot.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
pub struct GuestTaskImage {
    pub instance: u32,
    pub export: u32,
    pub context_slots: Vec<u32>,
    pub thread: u32,
    pub set: u32,
    pub returned: bool,
    /// The retry policy scopes that the task has open, innermost last.
    pub retry_scopes: Vec<RetryScopeImage>,
}

#[derive(Clone, Debug, PartialEq, BinaryCodec)]
pub struct RetryScopeImage {
    pub scope_id: u64,
    pub policy: NamedRetryPolicy,
}

/// As `wasmtime::snapshot::WaitableSetImage`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
pub struct WaitableSet {
    pub instance: u32,
    pub handle: u32,
}

/// A host call that a guest task waits for, as `wasmtime::snapshot::CallImage`, with its entry.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct HostCallImage {
    /// The `Start` of the call.
    pub start: OplogIndex,
    /// Whether the guest made the call before the export of its invocation returned, so that the
    /// call keeps the scope card of the invocation.
    pub before_cut_off: bool,
    pub task: u32,
    pub handle: u32,
    pub set: Option<u32>,
    pub ty: u32,
    pub options: u32,
    pub retptr: u32,
    /// The `own` handles of the guest that the call borrows, in the order it borrowed them.
    pub lends: Vec<LentHandle>,
}

/// As `wasmtime::snapshot::LendImage`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
pub struct LentHandle {
    pub handle: u32,
    pub table: u32,
}

/// As `wasmtime::snapshot::TransmitType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
pub enum TransmitType {
    Stream(u32),
    Future(u32),
}

/// The guest's end of a stream or future whose other end is not in the guest, as
/// `wasmtime::snapshot::HostEndImage`, with what the host does at the other end.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
pub struct HostEndRecord {
    pub instance: u32,
    pub ty: TransmitType,
    pub end: StreamEnd,
    pub state: HostEndState,
    /// `None` exactly for an end that is done.
    pub host: Option<HostPart>,
}

/// As `wasmtime::snapshot::HostEndState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
pub enum HostEndState {
    Readable { pending: Option<StreamRead> },
    Writable { pending: Option<StreamWrite> },
    ReadableDone,
    WritableDone,
}

/// As `wasmtime::snapshot::StreamWriteImage`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
pub struct StreamWrite {
    pub options: u32,
    pub address: u32,
    pub count: u32,
}

/// What the host does at its end of a stream or future.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
pub enum HostPart {
    /// Produces the bytes of the HTTP response body at this position in [`StoreImage::bodies`].
    BodyStream(u32),
    /// Produces the trailers of that body.
    BodyTrailers(u32),
    /// Produces the result of the request transmission at this position in
    /// [`StoreImage::transmissions`].
    Transmission(u32),
    /// Takes the result that the guest gives to `consume-body`, and discards it.
    BodyResult,
    /// Tells the guest that the invocation with this `AgentInvocationStarted` has a cancel
    /// request.
    CancelRequested(OplogIndex),
    /// Produces the items of the durable stream at this position in [`StoreImage::inputs`].
    InputStream(u32),
    /// Produces the outcome of that stream.
    InputOutcome(u32),
    /// Takes the items that the guest writes to the result stream at this position in
    /// [`StoreImage::outputs`].
    OutputStream(u32),
    /// Takes the outcome of that stream.
    OutputOutcome(u32),
    /// Produces or takes the bytes of the TCP stream at this position in
    /// [`StoreImage::tcp_streams`].
    TcpStream(u32),
    /// Produces the result of that stream.
    TcpResult(u32),
}

/// A `send` or `receive` stream of a TCP socket that the guest holds, or whose result future it
/// still holds.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct TcpStreamImage {
    /// The `AgentInvocationStarted` of the invocation that made the call.
    pub invocation: OplogIndex,
    /// The `Start` of the `send` or `receive` call, and the identity it recorded.
    pub start: OplogIndex,
    pub id: DurableInvocationId,
    pub direction: TcpSocketStreamDirection,
    /// The rest of the last received chunk, which the guest has not read.
    pub buffered: Vec<u8>,
}

/// A stream in the result of an invocation, which the guest writes after the export returned.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct StreamOutputImage {
    /// The `AgentInvocationStarted` of the invocation that returned the stream.
    pub invocation: OplogIndex,
    pub role: SessionStreamRole,
    pub transport_stream_id: u64,
    /// How many items the host took from the guest. The history of the stream has all of them,
    /// unless it has a terminal.
    pub accepted: u64,
    /// The offset of the last of them, if the stream has no terminal.
    pub last: Option<StreamOffset>,
    /// Whether the history of the stream has its terminal, and the guest has nothing left to write
    /// that the history has.
    pub ended: bool,
    /// Whether the guest gave the outcome of the stream. Always `false` for a stream without a
    /// terminal.
    pub outcome_given: bool,
}

/// A durable stream that the guest reads, or whose outcome future it still holds.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct StreamInputImage {
    /// The `AgentInvocationStarted` and the ID of the invocation that reads the stream.
    pub invocation: OplogIndex,
    pub consumer: InvocationId,
    /// The session whose journal has the items that the guest consumed.
    pub session: StreamRegistrationInvocation,
    pub role: SessionStreamRole,
    pub transport_stream_id: u64,
    /// How many items, with the terminal, the guest has.
    pub consumed: u64,
}

/// An HTTP response body that the guest has not read to its end, or whose trailers future it
/// still holds.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
pub struct ResponseBodyImage {
    /// The `AgentInvocationStarted` of the invocation that opened the body.
    pub invocation: OplogIndex,
    /// The `Start` of the consume-body call, and the identity it recorded.
    pub start: OplogIndex,
    pub id: DurableInvocationId,
    /// The runs of bytes that the guest received, in their order.
    pub delivered: Vec<BodySegmentImage>,
    /// The last delivered bytes that are not in guest memory yet.
    pub buffered: Vec<u8>,
    /// The send that gave the response. `None` when the consume-body call has its result, which
    /// replay then gives to the guest without the send.
    pub(crate) send: Option<BodySendImage>,
}

/// An HTTP request whose transmission future the guest holds.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
pub struct TransmissionImage {
    /// The `Start` of the send.
    pub send: OplogIndex,
    /// The identity of the durable call that records the result, once the send has its own
    /// result.
    pub id: Option<DurableInvocationId>,
    /// The `Start` of that call.
    pub start: Option<OplogIndex>,
    /// Whether the guest read the future. A guest that did can still have cancelled the read.
    pub demanded: bool,
    /// Whether the request is transmitted. An image has no transmission that failed.
    pub transmitted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct BodySegmentImage {
    pub bytes: u64,
    pub digest: Hash,
}

/// The send of an open response body: its span, and how to send its request again.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
pub(crate) struct BodySendImage {
    pub span: SpanChainRecord,
    pub persisted: bool,
    pub send_start_index: OplogIndex,
    pub method: String,
    pub uri: String,
    pub resend: ResendRecord,
}

/// A stream or future with both ends in the guest, as `wasmtime::snapshot::StreamImage`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
pub struct GuestStream {
    pub instance: u32,
    pub ty: TransmitType,
    pub write: StreamEnd,
    pub read: StreamEnd,
    pub pending_read: Option<StreamRead>,
}

/// As `wasmtime::snapshot::StreamEndImage`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
pub struct StreamEnd {
    pub handle: u32,
    pub set: Option<u32>,
}

/// As `wasmtime::snapshot::StreamReadImage`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
pub struct StreamRead {
    pub task: u32,
    pub options: u32,
    pub address: u32,
    pub count: u32,
}

/// Whether the export of an invocation in flight returned before the image.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
pub enum InvocationReturn {
    /// It did not.
    Running,
    /// It did, and this entry records the result. Only the background work of the invocation goes
    /// on.
    Recorded(OplogIndex),
    /// It did, and the guest still writes the streams in the result. The session of the invocation
    /// `invocation` has the result, and its terminal comes when the guest work has ended.
    /// `consumed_fuel` is what the export consumed.
    Streaming {
        invocation: InvocationId,
        consumed_fuel: u64,
    },
}

impl InvocationReturn {
    /// The entry of the recorded result.
    pub fn terminal(&self) -> Option<OplogIndex> {
        match self {
            Self::Recorded(terminal) => Some(*terminal),
            Self::Running | Self::Streaming { .. } => None,
        }
    }
}

/// The host state of an invocation in flight that its `AgentInvocationStarted` does not give.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
pub struct InvocationImage {
    /// The `AgentInvocationStarted` of the invocation.
    pub start: OplogIndex,
    pub returned: InvocationReturn,
    /// The next ordinal of a guest import call under each anchor of the invocation.
    pub import_ordinals: Vec<(OplogIndex, u64)>,
    pub retry_point: OplogIndex,
    pub scope_card_mint_ordinal: u64,
    /// The next tool invocation attempt ordinal under each agent invocation.
    pub tool_attempt_ordinals: Vec<(OplogIndex, u64)>,
    pub trap_retry_scopes: Vec<RetryScopeImage>,
    /// The chain of each span that the invocation context holds.
    pub(crate) spans: Vec<SpanChainRecord>,
    pub current_span_id: SpanId,
    /// Whether the cancel request of the invocation reached the guest code.
    pub cancel_delivered: bool,
}

/// Whether an image stands alone or applies on top of an earlier image.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
pub enum ImageBase {
    /// The memories are encoded against a fresh instance.
    Full,
    /// The memories are encoded against the image at this oplog index.
    Link { base: OplogIndex },
}

/// The agent-wide host state that only the guest's host calls set. A full replay sets it again
/// when it replays those calls, and a restore skips them, so the image carries it.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
pub struct HostState {
    /// The retry policies that `set-retry-policy` set (`Some`) and `remove-retry-policy`
    /// removed (`None`), by name.
    pub retry_policy_mutations: BTreeMap<String, Option<NamedRetryPolicy>>,
    /// The setting of `allow-forwarding-trace-context-headers`.
    pub forward_trace_context_headers: bool,
    /// The ID of the next retry policy scope. An open scope can have a lower ID without a handle.
    pub next_retry_policy_scope_id: u64,
}

impl Default for HostState {
    /// The host state of a fresh agent.
    fn default() -> Self {
        HostState {
            retry_policy_mutations: BTreeMap::new(),
            forward_trace_context_headers: true,
            next_retry_policy_scope_id: 1,
        }
    }
}

/// A runtime image as stored in the oplog payload of a `Snapshot` entry.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
pub struct RuntimeImage {
    pub binding: ImageBinding,
    pub base: ImageBase,
    /// The ordinal of a link among the links on its full image, counting from 1, or 0 for a
    /// full image. A restore takes the count of links on the full image from it.
    pub links: u32,
    /// The last entry that the open entries of the record take into account. An entry of a call
    /// between it and the record makes the record unusable. `NONE` for an idle agent.
    pub open_entries_through: OplogIndex,
    /// The open entries that the record names. The digest covers this copy, so a record that names
    /// others is unusable.
    pub open_entries: RuntimeImageOpenEntries,
    /// The Stores of the agent: exactly one, which [`RuntimeImage::decode`] checks.
    pub stores: Vec<StoreImage>,
    pub host_state: HostState,
}

/// The state of one Store: of its component instance and of the host resources it holds.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
pub struct StoreImage {
    pub memories: Vec<MemoryDelta>,
    pub globals: Vec<GlobalImage>,
    pub tables: Vec<TableImage>,
    pub dropped_segments: Vec<DroppedSegments>,
    pub gc_heap: Option<GcHeapImage>,
    pub handles: Vec<InstanceHandles>,
    pub host_resources: Vec<HostResourceRecord>,
    /// The guest tasks that were in flight.
    pub guest_tasks: GuestTasks,
    /// The invocations of those tasks, in the order they started, which is the order of the
    /// tasks.
    pub invocations: Vec<InvocationImage>,
    /// The HTTP response bodies that the guest holds an end of.
    pub bodies: Vec<ResponseBodyImage>,
    /// The HTTP requests whose transmission future the guest holds.
    pub transmissions: Vec<TransmissionImage>,
    /// The durable streams that the guest reads.
    pub inputs: Vec<StreamInputImage>,
    /// The streams in the results of the invocations that returned
    /// ([`InvocationReturn::Streaming`]).
    pub outputs: Vec<StreamOutputImage>,
    /// The TCP streams that the guest holds an end of.
    pub tcp_streams: Vec<TcpStreamImage>,
}

/// The bytes of the buffer of `values`, without what its elements hold.
pub(crate) fn vec_bytes<T>(values: &Vec<T>) -> usize {
    values.capacity() * std::mem::size_of::<T>()
}

/// The buffer of `records`, and twice their serialized length for what they hold.
fn records_bytes<T: BinarySerializer>(records: &Vec<T>) -> Result<usize, EncodeError> {
    Ok(vec_bytes(records) + twice_serialized(records)?)
}

/// Twice the serialized length of `value`, which bounds the memory of its maps, lists and strings.
pub(crate) fn twice_serialized<T: BinarySerializer>(value: &T) -> Result<usize, EncodeError> {
    desert_rust::serialized_size(value)
        .map(|size| 2 * size)
        .map_err(|error| EncodeError(error.to_string()))
}

fn retry_scopes_bytes(scopes: &Vec<RetryScopeImage>) -> Result<usize, EncodeError> {
    let mut bytes = vec_bytes(scopes);
    for scope in scopes {
        bytes += policy_bytes(&scope.policy)?;
    }
    Ok(bytes)
}

impl StoreImage {
    /// The bytes of the streams that a restore copies out of the image.
    pub fn unread_bytes(&self) -> usize {
        let bodies = self.bodies.iter().map(|body| body.buffered.len());
        let streams = self.tcp_streams.iter().map(|stream| stream.buffered.len());
        bodies.chain(streams).sum()
    }

    /// The bytes that a restore copies out of the image while it exists: the unread stream data,
    /// the guest tasks for Wasmtime, the state of the invocations, and the records of the open
    /// streams. A response body has two copies of its request: its task resends it, and the next
    /// capture records it.
    pub fn restored_bytes(&self) -> Result<usize, EncodeError> {
        let mut bytes = self.unread_bytes() + self.task_bytes()? + self.stream_bytes()?;
        for send in self.bodies.iter().filter_map(|body| body.send.as_ref()) {
            bytes += send.resend.held_bytes()?;
        }
        Ok(bytes)
    }

    /// The bytes that the records of the open streams hold, without the unread stream data.
    fn stream_bytes(&self) -> Result<usize, EncodeError> {
        let mut bytes = records_bytes(&self.bodies)?
            + records_bytes(&self.transmissions)?
            + records_bytes(&self.inputs)?
            + records_bytes(&self.outputs)?
            + records_bytes(&self.tcp_streams)?;
        for body in &self.bodies {
            bytes += vec_bytes(&body.delivered);
            if let Some(send) = &body.send {
                bytes += send.span.held_bytes() + send.resend.held_bytes()?;
            }
        }
        // They are in their serialized length twice.
        Ok(bytes - 2 * self.unread_bytes())
    }

    /// The bytes that the guest tasks and their invocations hold.
    fn task_bytes(&self) -> Result<usize, EncodeError> {
        let guest = &self.guest_tasks;
        let mut nested = 0;
        for invocation in &self.invocations {
            let chains = invocation.spans.iter().map(SpanChainRecord::held_bytes);
            nested += vec_bytes(&invocation.spans)
                + chains.sum::<usize>()
                + vec_bytes(&invocation.import_ordinals)
                + vec_bytes(&invocation.tool_attempt_ordinals)
                + retry_scopes_bytes(&invocation.trap_retry_scopes)?;
        }
        for task in &guest.tasks {
            nested += vec_bytes(&task.context_slots) + retry_scopes_bytes(&task.retry_scopes)?;
        }
        for call in &guest.calls {
            nested += vec_bytes(&call.lends);
        }
        Ok(records_bytes(&guest.tasks)?
            + records_bytes(&guest.sets)?
            + records_bytes(&guest.calls)?
            + records_bytes(&guest.streams)?
            + records_bytes(&guest.host_ends)?
            + records_bytes(&self.invocations)?
            + nested)
    }

    /// The bytes that the buffers of the Store hold, by their capacity. The strings of the records
    /// of the work in flight are counted as twice the serialized length of the records.
    fn held_bytes(&self) -> Result<usize, EncodeError> {
        use std::mem::size_of;
        let capacity = |len: usize, element: usize| len * element;
        let memories: usize = self
            .memories
            .iter()
            .map(|delta| delta.xored.capacity() + capacity(delta.pages.capacity(), 4))
            .sum();
        let tables: usize = self
            .tables
            .iter()
            .map(|table| capacity(table.entries.capacity(), size_of::<Option<FuncRef>>()))
            .sum();
        let dropped: usize = self
            .dropped_segments
            .iter()
            .map(|dropped| capacity(dropped.data.capacity() + dropped.elements.capacity(), 4))
            .sum();
        let gc_heap = self.gc_heap.as_ref().map_or(0, |heap| {
            heap.bytes.capacity()
                + capacity(heap.func_refs.capacity(), size_of::<Option<FuncRef>>())
                + capacity(heap.types.capacity(), size_of::<(u32, TypeKey)>())
        });
        let handles: usize = self
            .handles
            .iter()
            .map(|handles| capacity(handles.slots.capacity(), size_of::<HandleSlot>()))
            .sum();
        let host_resources: usize = self
            .host_resources
            .iter()
            .map(|record| {
                record.recipe.capacity()
                    + record.payload.capacity()
                    + capacity(record.depends.capacity(), size_of::<u32>())
            })
            .sum();
        let in_flight = self.task_bytes()? + self.stream_bytes()? + self.unread_bytes();
        Ok(memories
            + capacity(self.memories.capacity(), size_of::<MemoryDelta>())
            + capacity(self.globals.capacity(), size_of::<GlobalImage>())
            + tables
            + capacity(self.tables.capacity(), size_of::<TableImage>())
            + dropped
            + capacity(
                self.dropped_segments.capacity(),
                size_of::<DroppedSegments>(),
            )
            + gc_heap
            + handles
            + capacity(self.handles.capacity(), size_of::<InstanceHandles>())
            + host_resources
            + capacity(
                self.host_resources.capacity(),
                size_of::<HostResourceRecord>(),
            )
            + in_flight)
    }
}

impl RuntimeImage {
    /// The image of the agent's own Store.
    pub fn store(&self) -> &StoreImage {
        &self.stores[0]
    }

    pub fn store_mut(&mut self) -> &mut StoreImage {
        &mut self.stores[0]
    }

    /// The bytes of the image, in a buffer of exactly their length: [`Self::held_bytes`] as a
    /// little-endian `u64`, which a reader reserves before it decodes the rest, and the image.
    pub fn to_bytes(&self) -> Result<Vec<u8>, EncodeError> {
        let held = self.held_bytes()? as u64;
        let mut bytes = Vec::with_capacity(self.serialized_len()?);
        bytes.extend_from_slice(&held.to_le_bytes());
        desert_rust::serialize(self, bytes).map_err(|error| EncodeError(error.to_string()))
    }

    /// The length of [`Self::to_bytes`], counted without writing the bytes.
    pub fn serialized_len(&self) -> Result<usize, EncodeError> {
        Ok(8 + desert_rust::serialized_size(self)
            .map_err(|error| EncodeError(error.to_string()))?)
    }

    /// The bytes that the buffers of the image hold, by their capacity. The host state is counted
    /// by [`retry_policy_mutation_bytes`], and the open entries twice, because the `Snapshot` entry
    /// has a copy.
    pub fn held_bytes(&self) -> Result<usize, EncodeError> {
        let open = &self.open_entries;
        let mut held = retry_policy_mutation_bytes(&self.host_state.retry_policy_mutations)?
            + 2 * (vec_bytes(&open.invocations) + vec_bytes(&open.calls))
            + vec_bytes(&self.stores);
        for store in &self.stores {
            held += store.held_bytes()?;
        }
        Ok(held)
    }

    /// The digest the `Snapshot` entry records for the image bytes.
    pub fn digest(bytes: &[u8]) -> Hash {
        Hash::new(blake3::hash(bytes))
    }

    /// Checks that `bytes` have `digest`, as recorded in the oplog entry, and returns the bytes
    /// that their image holds once [`Self::decode`] decodes it, as its writer recorded them.
    pub fn decoded_bound(bytes: &[u8], digest: &Hash) -> Result<u64, ImageMiss> {
        if &Self::digest(bytes) != digest {
            return Err(ImageMiss::Digest);
        }
        let prefix = bytes
            .first_chunk::<8>()
            .ok_or_else(|| ImageMiss::Decode("the image has no length prefix".to_string()))?;
        Ok(u64::from_le_bytes(*prefix))
    }

    /// Decodes the image of `bytes`, whose digest [`Self::decoded_bound`] checked, and checks
    /// that it is bound to `expected`.
    pub fn decode(bytes: &[u8], expected: &ImageBinding) -> Result<RuntimeImage, ImageMiss> {
        let bytes = bytes
            .get(8..)
            .ok_or_else(|| ImageMiss::Decode("the image has no length prefix".to_string()))?;
        let mut context = DeserializationContext::new(bytes, Options::default());
        let image = RuntimeImage::deserialize(&mut context)
            .map_err(|error| ImageMiss::Decode(error.to_string()))?;
        if context.read_u8().is_ok() {
            return Err(ImageMiss::Decode(
                "bytes follow the end of the image".to_string(),
            ));
        }
        if &image.binding != expected {
            return Err(ImageMiss::Binding {
                expected: Box::new(expected.clone()),
                found: Box::new(image.binding),
            });
        }
        if image.stores.len() != 1 {
            return Err(ImageMiss::Shape(format!(
                "the image holds {} Stores, not one",
                image.stores.len()
            )));
        }
        Ok(image)
    }

    fn memory_keys(&self) -> Result<Vec<(u32, u32)>, ImageMiss> {
        let mut keys: Vec<(u32, u32)> = self
            .store()
            .memories
            .iter()
            .map(|delta| (delta.instance, delta.index))
            .collect();
        keys.sort_unstable();
        if keys.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(ImageMiss::Decode(
                "an image holds the same memory twice".to_string(),
            ));
        }
        Ok(keys)
    }
}

/// A memory that a chain restores, as the pages that its full image and the whole chain wrote on
/// top of the memory of a fresh instance.
pub struct RestoredMemory {
    pub full: WrittenPages,
    pub last: WrittenPages,
}

/// The memories that a chain restores, by core instance position and memory index.
pub type RestoredMemories = Vec<((u32, u32), RestoredMemory)>;

/// Rebuilds the memories of the last image of a chain as the final bytes of each page that an
/// image of the chain stores; every other page keeps the bytes of the fresh instance. `chain`
/// holds a full image and the links on top of it, each with the oplog index of the entry that
/// holds it; `fresh` gives the memory of a fresh instance, by core instance position and memory
/// index. `max_bytes` bounds the total length of the memories of each image.
///
/// Every image of the chain must be bound to the same agent and hold the same memories, and each
/// link must be based on the image before it. The whole chain is checked before any memory is
/// built.
pub fn apply_chain<'a, P: Pages + ?Sized + 'a>(
    chain: &[(OplogIndex, RuntimeImage)],
    mut fresh: impl FnMut(u32, u32) -> Option<&'a P>,
    max_bytes: u64,
) -> Result<RestoredMemories, ImageMiss> {
    let ((_, first), links) = chain
        .split_first()
        .ok_or_else(|| ImageMiss::Shape("the image chain is empty".to_string()))?;
    if chain.len() > MAX_CHAIN_LEN {
        return Err(ImageMiss::Shape(format!(
            "the image chain holds {} images, more than {MAX_CHAIN_LEN}",
            chain.len()
        )));
    }
    if first.base != ImageBase::Full || first.links != 0 {
        return Err(ImageMiss::Shape(
            "the image chain does not start with a full image".to_string(),
        ));
    }
    if let Some((index, _)) = links.iter().find(|(_, image)| image.links == 0) {
        return Err(ImageMiss::Shape(format!(
            "the link at {index} has no link ordinal"
        )));
    }
    let keys = first.memory_keys()?;
    for (position, (index, image)) in chain.iter().enumerate() {
        if image.binding != first.binding {
            return Err(ImageMiss::Binding {
                expected: Box::new(first.binding.clone()),
                found: Box::new(image.binding.clone()),
            });
        }
        if position > 0 {
            let previous = chain[position - 1].0;
            if image.base != (ImageBase::Link { base: previous }) || *index <= previous {
                return Err(ImageMiss::Shape(format!(
                    "the image at {index} is not a link on the image at {previous}"
                )));
            }
            if image.memory_keys()? != keys {
                return Err(ImageMiss::Shape(format!(
                    "the link at {index} holds other memories than its base"
                )));
            }
        }
        let mut total: u64 = 0;
        for delta in &image.store().memories {
            total = total
                .checked_add(delta.check()? as u64)
                .filter(|total| *total <= max_bytes)
                .ok_or_else(|| {
                    ImageMiss::Shape(format!(
                        "the memories of the image at {index} exceed {max_bytes} bytes"
                    ))
                })?;
        }
    }

    let mut memories = Vec::with_capacity(keys.len());
    for delta in &first.store().memories {
        let base = fresh(delta.instance, delta.index).ok_or_else(|| {
            ImageMiss::Shape(format!(
                "instance {} has no memory {}",
                delta.instance, delta.index
            ))
        })?;
        let mut memory = WrittenPages {
            byte_len: base.byte_len(),
            pages: BTreeMap::new(),
        };
        delta.apply(base, &mut memory)?;
        // The pages are shared until a link changes one of them.
        let full = WrittenPages {
            byte_len: memory.byte_len,
            pages: memory.pages.clone(),
        };
        memories.push(((delta.instance, delta.index), base, full, memory));
    }
    for (_, link) in links {
        for delta in &link.store().memories {
            let (_, base, _, memory) = memories
                .iter_mut()
                .find(|(key, _, _, _)| *key == (delta.instance, delta.index))
                .ok_or_else(|| {
                    ImageMiss::Shape("a link holds other memories than its base".to_string())
                })?;
            delta.apply(*base, memory)?;
        }
    }
    Ok(memories
        .into_iter()
        .map(|(key, _, full, last)| (key, RestoredMemory { full, last }))
        .collect())
}

#[cfg(test)]
mod tests;

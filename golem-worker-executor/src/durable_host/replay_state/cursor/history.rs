use super::{DeletedRegions, OplogEntry, OplogIndex, ReplayCursor, WorkerExecutorError};
use crate::durable_host::concurrent::ReplayCallBytes;
use crate::services::agent_filesystem::ReplayScratch;
use golem_common::serialization::{SERIALIZATION_VERSION_V3, deserialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::{Arc, LazyLock, Mutex, RwLock, Weak};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const MIB: usize = 1024 * 1024;
const BLOCK: usize = MIB;
const MAX_RECORD: usize = 64 * MIB;
const FILE_LIMIT: usize = 16 * MIB;
const RESIDENT: usize = 8 * MIB;
const SCRATCH: usize = 1024 * MIB;
const RECORDS: usize = 2_000_000;

// Separate the working set from long-lived storage. In particular a full resident pool
// must never prevent reading back a page. Scratch permits count 4 KiB allocation units.
static MEMORY: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(256 * MIB)));
static DISK: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(8 * 1024 * (MIB / 4096))));
static DIRECTORY: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(8_000_000)));
static FILES: Semaphore = Semaphore::const_new(768);
static IO: Semaphore = Semaphore::const_new(16);
static WORK: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(256 * MIB)));
static ACTIVE: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(256 * MIB)));
// A full call pool must still allow the cursor to drain its terminals.
static HEADS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(256 * MIB)));

fn failure(reason: impl std::fmt::Display) -> WorkerExecutorError {
    WorkerExecutorError::recovery_required(format!("replay history: {reason}"))
}

fn reserve(
    pool: &Arc<Semaphore>,
    count: usize,
    resource: &str,
) -> Result<OwnedSemaphorePermit, WorkerExecutorError> {
    pool.clone()
        .try_acquire_many_owned(count as u32)
        .map_err(|_| {
            failure(format!(
                "{resource} requires {count}, available {}",
                pool.available_permits()
            ))
        })
}

#[derive(Debug)]
struct Charge {
    local: OwnedSemaphorePermit,
    global: OwnedSemaphorePermit,
}

impl Charge {
    fn new(
        local: &Arc<Semaphore>,
        global: &Arc<Semaphore>,
        count: usize,
        resource: &str,
    ) -> Result<Self, WorkerExecutorError> {
        Ok(Self {
            local: reserve(local, count, resource)?,
            global: reserve(global, count, resource)?,
        })
    }

    fn merge(&mut self, other: Self) {
        self.local.merge(other.local);
        self.global.merge(other.global);
    }
}

#[derive(Debug)]
struct SpillFile {
    // Close the anonymous file before crediting its storage. A cancelled waiter leaves
    // the blocking job's Arc alive, including the reservations for all earlier pages.
    file: std::fs::File,
    _handle: tokio::sync::SemaphorePermit<'static>,
    charge: Charge,
    len: usize,
}

type FileRef = Arc<Mutex<SpillFile>>;
type PageCache = Arc<tokio::sync::Mutex<Option<(Weak<Spill>, Arc<Page>)>>>;

#[derive(Debug)]
struct Page {
    bytes: Box<[u8]>,
    _work: OwnedSemaphorePermit,
}

#[derive(Debug)]
struct Spill {
    scratch: ReplayScratch,
    file: FileRef,
    offset: u64,
    len: usize,
    checksum: blake3::Hash,
    cache: PageCache,
}

impl Drop for Spill {
    fn drop(&mut self) {
        if let Ok(mut cache) = self.cache.try_lock()
            && cache
                .as_ref()
                .is_some_and(|(key, _)| std::ptr::eq(key.as_ptr(), self))
        {
            *cache = None;
        }
    }
}

impl Spill {
    async fn load(self: &Arc<Self>) -> Result<Arc<Page>, WorkerExecutorError> {
        let block = self.clone();
        tokio::spawn(async move { block.load_owned().await })
            .await
            .map_err(failure)?
    }

    async fn load_owned(self: Arc<Self>) -> Result<Arc<Page>, WorkerExecutorError> {
        // The job owns the cache lock. A waiter disappearing cannot cancel a shared load.
        let mut cache = self.cache.clone().lock_owned().await;
        if let Some((key, page)) = &*cache
            && key.ptr_eq(&Arc::downgrade(&self))
        {
            return Ok(page.clone());
        }
        *cache = None;
        let io = IO.acquire().await.map_err(failure)?;
        let lease = self.scratch.enter().map_err(failure)?;
        let block = self.clone();
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            let _io = io;
            let work = reserve(&WORK, block.len, "read bytes")?;
            let mut bytes = vec![0; block.len].into_boxed_slice();
            {
                let mut file = block.file.lock().unwrap();
                file.file
                    .seek(SeekFrom::Start(block.offset))
                    .map_err(failure)?;
                file.file.read_exact(&mut bytes).map_err(failure)?;
            }
            if blake3::hash(&bytes) != block.checksum {
                return Err(failure("scratch checksum mismatch"));
            }
            let page = Arc::new(Page { bytes, _work: work });
            if block.len <= BLOCK && WORK.available_permits() > 2 * MAX_RECORD {
                *cache = Some((Arc::downgrade(&block), page.clone()));
            }
            Ok(page)
        })
        .await
        .map_err(failure)?
    }
}

#[derive(Debug)]
enum Storage {
    Memory { bytes: Box<[u8]>, _charge: Charge },
    Disk(Arc<Spill>),
}

#[derive(Debug)]
struct Block {
    storage: Storage,
    _directory: Charge,
}

#[derive(Clone, Debug)]
struct Record {
    block: Arc<Block>,
    range: std::ops::Range<usize>,
}

impl Record {
    async fn load(&self) -> Result<OplogEntry, WorkerExecutorError> {
        let page;
        let bytes = match &self.block.storage {
            Storage::Memory { bytes, .. } => bytes,
            Storage::Disk(spill) => {
                page = spill.load().await?;
                &page.bytes
            }
        };
        let _decode = reserve(&WORK, self.range.len(), "decode bytes")?;
        deserialize(
            bytes
                .get(self.range.clone())
                .ok_or_else(|| failure("invalid record range"))?,
        )
        .map_err(failure)
    }
}

#[derive(Clone, Debug)]
pub struct FrameRef(Record);

impl FrameRef {
    pub async fn load(&self) -> Result<OplogEntry, WorkerExecutorError> {
        match self.0.load().await? {
            frame @ OplogEntry::HostStreamFrame { .. } => Ok(frame),
            _ => Err(failure("expected HostStreamFrame")),
        }
    }
}

/// The live recorder can allocate frames but cannot look up historical entries.
#[derive(Clone, Debug)]
pub struct FrameStore {
    scratch: Option<ReplayScratch>,
    resident: Arc<Semaphore>,
    disk: Arc<Semaphore>,
    directory: Arc<Semaphore>,
    evidence: Arc<Semaphore>,
    tail: Arc<Mutex<Weak<Mutex<SpillFile>>>>,
    cache: PageCache,
}

impl FrameStore {
    pub fn new(scratch: Option<ReplayScratch>) -> Self {
        Self {
            scratch,
            resident: Arc::new(Semaphore::new(RESIDENT)),
            disk: Arc::new(Semaphore::new(SCRATCH / 4096)),
            directory: Arc::new(Semaphore::new(RECORDS)),
            evidence: Arc::new(Semaphore::new(MAX_RECORD)),
            tail: Default::default(),
            cache: Default::default(),
        }
    }

    #[cfg(test)]
    pub fn memory_only() -> Self {
        Self::new(None)
    }

    pub async fn store_frame(&self, entry: &OplogEntry) -> Result<FrameRef, WorkerExecutorError> {
        if !matches!(entry, OplogEntry::HostStreamFrame { .. }) {
            return Err(failure("expected HostStreamFrame"));
        }
        let (bytes, _work) = encode(entry)?;
        let range = 0..bytes.len();
        Ok(FrameRef(Record {
            block: self.seal(bytes, 1).await?,
            range,
        }))
    }

    async fn seal(
        &self,
        bytes: Vec<u8>,
        records: usize,
    ) -> Result<Arc<Block>, WorkerExecutorError> {
        let directory = Charge::new(&self.directory, &DIRECTORY, records, "record slots")?;
        let bytes = bytes.into_boxed_slice();
        let storage = match Charge::new(&self.resident, &MEMORY, bytes.len(), "resident bytes") {
            Ok(charge) => Storage::Memory {
                bytes,
                _charge: charge,
            },
            Err(error) => {
                let scratch = self.scratch.clone().ok_or(error)?;
                let work = reserve(&WORK, bytes.len(), "write bytes")?;
                let io = IO.acquire().await.map_err(failure)?;
                let lease = scratch.enter().map_err(failure)?;
                let store = self.clone();
                tokio::task::spawn_blocking(move || {
                    let _lease = lease;
                    let _io = io;
                    let _work = work;
                    store.write(&scratch, &bytes)
                })
                .await
                .map_err(failure)??
            }
        };
        Ok(Arc::new(Block {
            storage,
            _directory: directory,
        }))
    }

    fn write(&self, scratch: &ReplayScratch, bytes: &[u8]) -> Result<Storage, WorkerExecutorError> {
        let mut tail = self.tail.lock().unwrap();
        let file = match tail.upgrade() {
            Some(file) if file.lock().unwrap().len + bytes.len() <= FILE_LIMIT => file,
            _ => {
                let handle = FILES
                    .try_acquire()
                    .map_err(|_| failure("scratch file limit"))?;
                Arc::new(Mutex::new(SpillFile {
                    file: scratch.create_blocking().map_err(failure)?,
                    _handle: handle,
                    charge: Charge::new(&self.disk, &DISK, 0, "scratch pages")?,
                    len: 0,
                }))
            }
        };
        let mut writer = file.lock().unwrap();
        let offset = writer.len as u64;
        let end = writer.len + bytes.len();
        let extra = end.div_ceil(4096) - writer.len.div_ceil(4096);
        let charge = Charge::new(&self.disk, &DISK, extra, "scratch pages (4096 bytes)")?;
        // Even a short write can allocate space. Retire the tail on failure and keep its
        // charge until the last published reference to this file goes away.
        *tail = Weak::new();
        writer.charge.merge(charge);
        writer.file.seek(SeekFrom::Start(offset)).map_err(failure)?;
        writer.file.write_all(bytes).map_err(failure)?;
        writer.len = end;
        drop(writer);
        *tail = Arc::downgrade(&file);
        Ok(Storage::Disk(Arc::new(Spill {
            scratch: scratch.clone(),
            file,
            offset,
            len: bytes.len(),
            checksum: blake3::hash(bytes),
            cache: self.cache.clone(),
        })))
    }
}

fn encode(entry: &OplogEntry) -> Result<(Vec<u8>, OwnedSemaphorePermit), WorkerExecutorError> {
    // Count the version byte as well. Desert measures serialized inline payloads without
    // copying them. External payload caches are omitted by the oplog codec.
    let size = desert_rust::serialized_size(entry)
        .map_err(failure)?
        .saturating_add(1);
    if size > MAX_RECORD {
        return Err(failure(format!(
            "record requires {size} bytes, maximum {MAX_RECORD}"
        )));
    }
    let work = reserve(&WORK, size, "encode bytes")?;
    let mut bytes = Vec::with_capacity(size);
    bytes.push(SERIALIZATION_VERSION_V3);
    let bytes = desert_rust::serialize(entry, bytes).map_err(failure)?;
    Ok((bytes, work))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalKind {
    End,
    Cancelled,
    Partial,
}

#[derive(Debug, Default)]
struct Directory {
    http_frames: super::super::HttpFrameIndex,
    evidence: BTreeMap<OplogIndex, (Option<Charge>, Option<Charge>)>,
    positional: BTreeMap<OplogIndex, Record>,
    records: BTreeMap<OplogIndex, Record>,
    // Keep duplicates in physical order. A cancellation without a partial result is inert.
    terminals: BTreeMap<(OplogIndex, OplogIndex), TerminalKind>,
    pins: BTreeMap<OplogIndex, usize>,
    entity_requests: BTreeSet<OplogIndex>,
    retired: Option<OplogIndex>,
}

/// A retained Start, its resolver and delayed cleanup can all need the same terminal
/// after publication. Keep the lookup as well as the bytes until the last owner leaves.
#[derive(Debug)]
pub struct CallPin {
    directory: Weak<RwLock<Directory>>,
    start: OplogIndex,
}

impl Drop for CallPin {
    fn drop(&mut self) {
        let Some(directory) = self.directory.upgrade() else {
            return;
        };
        let mut directory = directory.write().unwrap();
        let count = directory.pins.get_mut(&self.start).unwrap();
        *count -= 1;
        if *count == 0 {
            directory.pins.remove(&self.start);
            if let Some(through) = directory.retired
                && self.start <= through
            {
                directory.http_frames.abandon(self.start);
                while let Some((&(_, end), _)) = directory
                    .terminals
                    .range((self.start, self.start)..=(self.start, through))
                    .next()
                {
                    directory.terminals.remove(&(self.start, end));
                    directory.remove_call_records(self.start, end);
                }
                if directory.entity_requests.contains(&self.start) {
                    directory.retire_entity_requests();
                }
            }
        }
    }
}

impl Directory {
    fn remove_call_records(&mut self, start: OplogIndex, end: OplogIndex) {
        self.records.remove(&end);
        if !self.entity_requests.contains(&start) && self.records.remove(&start).is_some() {
            self.evidence.remove(&start);
        }
    }

    fn retire_entity_requests(&mut self) {
        // A descendant's payload can name an earlier root, even in a skipped region.
        // The reference is opaque until the descendant loads its request.
        if self
            .pins
            .keys()
            .any(|start| self.entity_requests.contains(start))
        {
            return;
        }
        self.entity_requests.retain(|index| {
            if self.retired.is_some_and(|through| *index <= through) {
                self.records.remove(index);
                false
            } else {
                true
            }
        });
    }
}

#[derive(Debug)]
pub struct AttachmentSlot {
    _charge: Charge,
}

#[derive(Debug)]
pub struct ReplayHistory {
    store: FrameStore,
    directory: Arc<RwLock<Directory>>,
}

impl ReplayHistory {
    pub fn new(mut store: FrameStore) -> Self {
        // Never append a staged suffix to a published file. Failed staging must release
        // its entire disk reservation even while the previous generation stays pinned.
        store.tail = Default::default();
        Self {
            store,
            directory: Default::default(),
        }
    }

    pub fn frame_store(&self) -> FrameStore {
        self.store.clone()
    }

    pub fn attachment_slot(&self) -> Result<Arc<AttachmentSlot>, WorkerExecutorError> {
        Ok(Arc::new(AttachmentSlot {
            _charge: Charge::new(&self.store.directory, &DIRECTORY, 1, "attachment ownership")?,
        }))
    }

    fn staged_directory(directory: &mut Arc<RwLock<Directory>>) -> &mut Directory {
        Arc::get_mut(directory)
            .expect("staged history has no published pins")
            .get_mut()
            .unwrap()
    }

    pub fn pin_call(&self, start: OplogIndex) -> Option<Arc<CallPin>> {
        let mut directory = self.directory.write().unwrap();
        if !directory.records.contains_key(&start) {
            return None;
        }
        *directory.pins.entry(start).or_default() += 1;
        Some(Arc::new(CallPin {
            directory: Arc::downgrade(&self.directory),
            start,
        }))
    }

    pub fn retire_calls(&self, through: OplogIndex) {
        let mut directory = self.directory.write().unwrap();
        let directory = &mut *directory;
        directory.retired = Some(through);
        directory.http_frames.retire(through, &directory.pins);
        let mut terminals = std::mem::take(&mut directory.terminals);
        terminals.retain(|&(start, end), _| {
            if end > through || directory.pins.contains_key(&start) {
                return true;
            }
            directory.remove_call_records(start, end);
            false
        });
        directory.terminals = terminals;
        directory.retire_entity_requests();
    }

    fn frame(&self, index: OplogIndex) -> Result<FrameRef, WorkerExecutorError> {
        self.record(index).map(FrameRef)
    }

    pub fn index_http_frame(
        &mut self,
        send: OplogIndex,
        index: OplogIndex,
    ) -> Result<(), WorkerExecutorError> {
        let frame = self.frame(index)?;
        Self::staged_directory(&mut self.directory)
            .http_frames
            .insert(send, index, frame);
        Ok(())
    }

    pub fn http_frames(&self, send: OplogIndex) -> Arc<Mutex<BTreeMap<OplogIndex, FrameRef>>> {
        self.directory.write().unwrap().http_frames.acquire(send)
    }

    // Skipped identities and wallet events can outlive the source batch without a
    // backing record. A custom name lives in both the identity and position indexes.
    pub fn charge_evidence(
        &mut self,
        index: OplogIndex,
        entry: &OplogEntry,
    ) -> Result<(), WorkerExecutorError> {
        let bytes = match entry {
            OplogEntry::Start {
                function_name: super::HostFunctionName::Custom(name),
                ..
            } => name.len().saturating_mul(2),
            OplogEntry::Start { .. } => 0,
            _ => desert_rust::serialized_size(entry).map_err(failure)?,
        };
        // A visible custom name retires with its Start. Deleted identities and
        // wallet events survive the retirement of the block that contained them.
        let shares_start = matches!(
            entry,
            OplogEntry::Start {
                function_name: super::HostFunctionName::Custom(_),
                ..
            }
        ) && Self::staged_directory(&mut self.directory)
            .records
            .contains_key(&index);
        self.reserve_metadata(index, bytes, shares_start)
    }

    pub fn charge_metadata(
        &mut self,
        index: OplogIndex,
        bytes: usize,
    ) -> Result<(), WorkerExecutorError> {
        self.reserve_metadata(index, bytes, false)
    }

    fn reserve_metadata(
        &mut self,
        index: OplogIndex,
        bytes: usize,
        shares_start: bool,
    ) -> Result<(), WorkerExecutorError> {
        let directory = Self::staged_directory(&mut self.directory);
        let slot = if shares_start {
            None
        } else {
            Some(Charge::new(
                &self.store.directory,
                &DIRECTORY,
                1,
                "record slots",
            )?)
        };
        if bytes > MAX_RECORD {
            return Err(failure("oversized replay evidence"));
        }
        let charge = (bytes != 0)
            .then(|| Charge::new(&self.store.evidence, &ACTIVE, bytes, "evidence bytes"))
            .transpose()?;
        if slot.is_some() || charge.is_some() {
            directory.evidence.insert(index, (slot, charge));
        }
        Ok(())
    }

    pub async fn ingest(
        &mut self,
        entries: &BTreeMap<OplogIndex, OplogEntry>,
        floor: OplogIndex,
        skipped: &DeletedRegions,
    ) -> Result<(), WorkerExecutorError> {
        let directory = Self::staged_directory(&mut self.directory);
        let _builder = reserve(&WORK, BLOCK, "partial block bytes")?;
        let mut bytes = Vec::new();
        let mut ranges = Vec::new();
        for (&index, entry) in entries {
            let hidden = index < floor || skipped.is_in_deleted_region(index);
            if hidden {
                match entry {
                    OplogEntry::StreamSession { .. }
                    | OplogEntry::AgentInvocationReturned { .. } => {}
                    OplogEntry::Start {
                        function_name: super::HostFunctionName::GolemEntityInvoke,
                        request: Some(_),
                        ..
                    } if index >= floor => {}
                    OplogEntry::ToolAttachmentRead { .. } | OplogEntry::HostStreamFrame { .. }
                        if index >= floor => {}
                    _ => continue,
                }
            }
            let (encoded, _work) = encode(entry)?;
            if !bytes.is_empty() && bytes.len() + encoded.len() > BLOCK {
                let block = self
                    .store
                    .seal(std::mem::take(&mut bytes), ranges.len())
                    .await?;
                for (idx, range, positional) in ranges.drain(..) {
                    let records = if positional {
                        &mut directory.positional
                    } else {
                        &mut directory.records
                    };
                    records.insert(
                        idx,
                        Record {
                            block: block.clone(),
                            range,
                        },
                    );
                }
            }
            let start = bytes.len();
            if start == 0 {
                bytes = encoded;
            } else {
                if bytes.capacity() < start + encoded.len() {
                    let capacity = (start + encoded.len()).next_power_of_two();
                    bytes.reserve_exact(capacity - start);
                }
                bytes.extend_from_slice(&encoded);
            }
            let positional = !matches!(
                entry,
                OplogEntry::Start { .. }
                    | OplogEntry::End { .. }
                    | OplogEntry::Cancelled { .. }
                    | OplogEntry::StreamSession { .. }
                    | OplogEntry::AgentInvocationReturned { .. }
                    | OplogEntry::ToolAttachmentRead { .. }
            );
            ranges.push((index, start..bytes.len(), positional));
            if matches!(
                entry,
                OplogEntry::Start {
                    function_name: super::HostFunctionName::GolemEntityInvoke,
                    request: Some(_),
                    ..
                }
            ) {
                directory.entity_requests.insert(index);
            }
            if !hidden
                && let Some(owner) = super::terminal_start_index(entry)
                && owner < index
            {
                directory.terminals.insert(
                    (owner, index),
                    match entry {
                        OplogEntry::Cancelled { partial: None, .. } => TerminalKind::Cancelled,
                        OplogEntry::Cancelled { .. } => TerminalKind::Partial,
                        _ => TerminalKind::End,
                    },
                );
            }
        }
        if !bytes.is_empty() {
            let block = self.store.seal(bytes, ranges.len()).await?;
            for (idx, range, positional) in ranges {
                let records = if positional {
                    &mut directory.positional
                } else {
                    &mut directory.records
                };
                records.insert(
                    idx,
                    Record {
                        block: block.clone(),
                        range,
                    },
                );
            }
        }
        Ok(())
    }

    pub fn extend(&self, suffix: Self) {
        let mut current = self.directory.write().unwrap();
        let suffix = Arc::into_inner(suffix.directory)
            .unwrap()
            .into_inner()
            .unwrap();
        current.positional.extend(suffix.positional);
        current.records.extend(suffix.records);
        current.terminals.extend(suffix.terminals);
        current.http_frames.extend(suffix.http_frames);
        current.entity_requests.extend(suffix.entity_requests);
        current.evidence.extend(suffix.evidence);
    }

    pub fn truncate(&self, target: OplogIndex, state: &super::CursorState) {
        let mut current = self.directory.write().unwrap();
        // Only retained and waiting calls expose their charge. A terminal already
        // sent to a receiver must remain charged even when the target moves back.
        let mut previous = None;
        for &(start, end) in current.terminals.keys() {
            if previous == Some(start) || state.skipped_regions.is_in_deleted_region(end) {
                continue;
            }
            previous = Some(start);
            if end > target
                && let Some(bytes) = state.starts.call_bytes(start)
            {
                let mut bytes = bytes.lock().unwrap();
                let extra = bytes
                    .num_permits()
                    .saturating_sub(current.records[&start].range.len());
                drop(bytes.split(extra));
            }
        }
        current.positional.retain(|idx, _| *idx <= target);
        current.records.retain(|idx, _| *idx <= target);
        current.terminals.retain(|(_, idx), _| *idx <= target);
        current.http_frames.truncate(target);
        current.entity_requests.retain(|idx| *idx <= target);
        current.retired = current.retired.map(|through| through.min(target));
        current.evidence.retain(|idx, _| *idx <= target);
    }

    // Frames captured during ingestion carry independent pins. Other positional entries
    // have no remaining consumer after the transaction publishes their position.
    pub fn retire_through(&self, index: OplogIndex) {
        let mut directory = self.directory.write().unwrap();
        while directory
            .positional
            .first_key_value()
            .is_some_and(|(&idx, _)| idx <= index)
        {
            directory.positional.pop_first();
        }
    }

    fn find(&self, index: OplogIndex) -> Option<Record> {
        let directory = self.directory.read().unwrap();
        directory
            .records
            .get(&index)
            .or_else(|| directory.positional.get(&index))
            .cloned()
    }

    fn record(&self, index: OplogIndex) -> Result<Record, WorkerExecutorError> {
        self.find(index)
            .ok_or_else(|| failure(format!("missing buffered record at {index}")))
    }

    pub async fn start(&self, index: OplogIndex) -> Result<OplogEntry, WorkerExecutorError> {
        match self.record(index)?.load().await? {
            entry @ OplogEntry::Start { .. } => Ok(entry),
            _ => Err(failure(format!("expected Start at {index}"))),
        }
    }

    pub async fn attachment(&self, index: OplogIndex) -> Result<OplogEntry, WorkerExecutorError> {
        match self.record(index)?.load().await? {
            entry @ OplogEntry::ToolAttachmentRead { .. } => Ok(entry),
            _ => Err(failure(format!("expected ToolAttachmentRead at {index}"))),
        }
    }

    pub async fn returned(
        &self,
        index: OplogIndex,
    ) -> Result<Option<OplogEntry>, WorkerExecutorError> {
        let Some(record) = self.find(index) else {
            return Ok(None);
        };
        let entry = record.load().await?;
        Ok(matches!(entry, OplogEntry::AgentInvocationReturned { .. }).then_some(entry))
    }

    pub async fn session(
        &self,
        index: OplogIndex,
    ) -> Result<Option<OplogEntry>, WorkerExecutorError> {
        let Some(record) = self.find(index) else {
            return Ok(None);
        };
        let entry = record.load().await?;
        Ok(matches!(entry, OplogEntry::StreamSession { .. }).then_some(entry))
    }

    pub async fn candidate(
        &self,
        index: OplogIndex,
    ) -> Result<(Box<OplogEntry>, OwnedSemaphorePermit), WorkerExecutorError> {
        let record = self.record(index)?;
        let bytes = reserve(&ACTIVE, record.range.len(), "candidate Start bytes")?;
        match record.load().await? {
            entry @ OplogEntry::Start { .. } => Ok((Box::new(entry), bytes)),
            _ => Err(failure(format!("expected Start at {index}"))),
        }
    }

    /// Retained Starts and registered receivers can outlive both the positional read
    /// and its decode reservation. Account for their inline data until consumption.
    pub fn reserve_call(
        &self,
        start: OplogIndex,
        skipped: &DeletedRegions,
        candidate: Option<OwnedSemaphorePermit>,
    ) -> Result<ReplayCallBytes, WorkerExecutorError> {
        let mut size = self.record(start)?.range.len();
        if let Some((terminal, _)) = self.first_terminal(start, skipped) {
            size += self.record(terminal)?.range.len();
        }
        let charge = if let Some(mut bytes) = candidate {
            let extra = size
                .checked_sub(bytes.num_permits())
                .ok_or_else(|| failure("candidate Start changed during load"))?;
            if extra != 0 {
                bytes.merge(reserve(&ACTIVE, extra, "replay terminal bytes")?);
            }
            bytes
        } else {
            reserve(&ACTIVE, size, "outstanding replay call bytes")?
        };
        Ok(Arc::new(Mutex::new(charge)))
    }

    /// Reserve only newly exposed terminals. Do not change published reservations until
    /// every growth check has succeeded. The suffix directory is private to this builder.
    pub fn reserve_growth(
        &self,
        prefix: &ReplayHistory,
        state: &super::CursorState,
    ) -> Result<Vec<(ReplayCallBytes, OwnedSemaphorePermit)>, WorkerExecutorError> {
        let suffix = self.directory.read().unwrap();
        let mut charges = Vec::new();
        let mut previous = None;
        for &(start, end) in suffix.terminals.keys() {
            if previous == Some(start) || state.skipped_regions.is_in_deleted_region(end) {
                continue;
            }
            previous = Some(start);
            let Some(bytes) = state.starts.call_bytes(start) else {
                continue;
            };
            if prefix
                .first_terminal(start, &state.skipped_regions)
                .is_some()
            {
                continue;
            }
            let start_record = prefix
                .find(start)
                .or_else(|| suffix.records.get(&start).cloned())
                .ok_or_else(|| failure(format!("missing buffered Start at {start}")))?;
            let required = start_record.range.len() + suffix.records[&end].range.len();
            let extra = required.saturating_sub(bytes.lock().unwrap().num_permits());
            if extra != 0 {
                charges.push((bytes, reserve(&ACTIVE, extra, "new replay terminal bytes")?));
            }
        }
        Ok(charges)
    }

    pub fn first_terminal(
        &self,
        start: OplogIndex,
        skipped: &DeletedRegions,
    ) -> Option<(OplogIndex, TerminalKind)> {
        self.directory
            .read()
            .unwrap()
            .terminals
            .range((start, start)..)
            .take_while(|((owner, _), _)| *owner == start)
            .find(|((_, idx), _)| !skipped.is_in_deleted_region(*idx))
            .map(|((_, idx), kind)| (*idx, *kind))
    }

    pub fn terminal(
        &self,
        start: OplogIndex,
        skipped: &DeletedRegions,
    ) -> Result<Option<TerminalRef>, WorkerExecutorError> {
        let Some((index, kind)) = self.first_terminal(start, skipped) else {
            return Ok(None);
        };
        Ok(Some(TerminalRef {
            index,
            kind,
            record: self.record(index)?,
        }))
    }
}

pub struct TerminalRef {
    pub index: OplogIndex,
    pub kind: TerminalKind,
    record: Record,
}

impl TerminalRef {
    pub async fn load(&self) -> Result<OplogEntry, WorkerExecutorError> {
        self.record.load().await
    }

    pub fn current(
        &self,
        history: &ReplayHistory,
        start: OplogIndex,
        skipped: &DeletedRegions,
    ) -> bool {
        history.first_terminal(start, skipped) == Some((self.index, self.kind))
            && history
                .find(self.index)
                .is_some_and(|record| Arc::ptr_eq(&record.block, &self.record.block))
    }
}

pub struct Head(Record);

impl Head {
    pub fn spilled(&self) -> bool {
        matches!(self.0.block.storage, Storage::Disk(_))
    }

    pub async fn load(&self) -> Result<(OplogEntry, OwnedSemaphorePermit), WorkerExecutorError> {
        let bytes = reserve(&HEADS, self.0.range.len(), "positional replay bytes")?;
        Ok((self.0.load().await?, bytes))
    }

    pub fn current(&self, cursor: &ReplayCursor, index: OplogIndex) -> bool {
        cursor.last_replayed_index().next() == index
            && cursor
                .history
                .find(index)
                .is_some_and(|record| Arc::ptr_eq(&self.0.block, &record.block))
    }
}

impl ReplayCursor {
    pub fn head(&self) -> Result<Head, WorkerExecutorError> {
        self.history
            .record(self.last_replayed_index().next())
            .map(Head)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::durable_host::replay_state::tests::{
        cancelled_for, end_for, pending_spill_fixture, replay_linear_memory, replay_state_over,
        start_named,
    };
    use golem_common::model::Timestamp;
    use golem_common::model::oplog::host_functions::HostFunctionName;
    use golem_common::model::oplog::{DurableFunctionType, HostStreamKind, OplogPayload};
    use test_r::test;

    fn frame(size: usize) -> OplogEntry {
        OplogEntry::HostStreamFrame {
            timestamp: Timestamp::from(123456789u64),
            parent_start_index: OplogIndex::INITIAL,
            kind: HostStreamKind::P3HttpRequestBody,
            payload: OplogPayload::SerializedInline {
                bytes: vec![37; size],
                cached: None,
            },
        }
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn publishing_live_reuses_the_completed_call_block() {
        let replay = replay_state_over(vec![
            OplogEntry::grow_memory(1),
            start_named(HostFunctionName::MonotonicClockNow),
            end_for(2, 42),
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
        ])
        .await;
        let history = &replay.cursor.history;
        let store = history.frame_store();
        let _pressure = reserve(&store.directory, RECORDS - 4, "slots").unwrap();
        assert_eq!(store.directory.available_permits(), 0);
        let handle = replay
            .claim_concurrent_start(
                &HostFunctionName::MonotonicClockNow,
                &DurableFunctionType::ReadLocal,
            )
            .await
            .unwrap();
        replay.await_resolution(handle).await.unwrap();
        replay.await_natural_tail_end(None).await.unwrap();
        replay
            .publish_primary_live(&replay_linear_memory())
            .await
            .unwrap();

        assert_eq!(store.directory.available_permits(), 4);
        assert_eq!(store.resident.available_permits(), RESIDENT);
        assert!(history.directory.read().unwrap().terminals.is_empty());
        assert!(
            replay
                .cursor
                .tool_attachment_reconstruction
                .lock()
                .unwrap()
                .starts
                .is_empty()
        );
        let replacement = store.store_frame(&frame(64)).await.unwrap();
        assert_eq!(replacement.load().await.unwrap(), frame(64));
        assert!(replay.is_live_published());
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn the_last_http_resend_releases_its_frames_while_the_worker_stays_live() {
        use golem_common::model::oplog::payload::types::SerializableP3HttpRequestBodyFrame;
        use golem_common::model::oplog::{HostRequest, HostRequestP3HttpClientRequestBodyFrame};

        let send = OplogIndex::from_u64(2);
        let request = HostRequest::from(HostRequestP3HttpClientRequestBodyFrame {
            frame: SerializableP3HttpRequestBodyFrame::Data {
                offset: 0,
                bytes: vec![3, 7, 11],
            },
        });
        let replay = replay_state_over(vec![
            OplogEntry::grow_memory(1),
            start_named(HostFunctionName::P3HttpClientSend),
            OplogEntry::host_stream_frame(
                send,
                HostStreamKind::P3HttpRequestBody,
                OplogPayload::Inline(Box::new(request.clone())),
            ),
            end_for(2, 42),
        ])
        .await;
        let store = replay.cursor.history.frame_store();
        let handle = replay
            .claim_concurrent_start(
                &HostFunctionName::P3HttpClientSend,
                &DurableFunctionType::ReadLocal,
            )
            .await
            .unwrap();
        let drain = replay.http_request_frames(handle.start_idx());
        let resend = drain.clone();
        replay.await_resolution(handle).await.unwrap();
        replay.await_natural_tail_end(None).await.unwrap();
        replay
            .publish_primary_live(&replay_linear_memory())
            .await
            .unwrap();
        drop(drain);
        assert_eq!(resend.request(send.next()).await.unwrap(), request);
        assert_eq!(store.directory.available_permits(), RECORDS - 4);
        drop(resend);
        assert_eq!(store.directory.available_permits(), RECORDS);
        assert_eq!(store.resident.available_permits(), RESIDENT);
        assert!(replay.is_live_published());
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn a_routed_cancellation_stays_readable_until_its_live_claim_is_released() {
        let replay = replay_state_over(vec![
            OplogEntry::grow_memory(1),
            start_named(HostFunctionName::MonotonicClockNow),
            cancelled_for(2),
        ])
        .await;
        let history = &replay.cursor.history;
        let store = history.frame_store();
        let handle = replay
            .claim_concurrent_start(
                &HostFunctionName::MonotonicClockNow,
                &DurableFunctionType::ReadLocal,
            )
            .await
            .unwrap();
        let start = handle.start_idx();
        replay.drain_awaited_terminals().await.unwrap();
        replay
            .publish_primary_live(&replay_linear_memory())
            .await
            .unwrap();

        assert!(replay.is_live_published());
        assert!(
            matches!(replay.visible_terminal_entry(start).await.unwrap(),
            Some(OplogEntry::Cancelled { start_index, .. }) if start_index == start)
        );
        let terminal = history
            .terminal(start, &DeletedRegions::default())
            .unwrap()
            .unwrap();
        drop(handle);
        assert!(history.find(start).is_none());
        assert!(history.directory.read().unwrap().terminals.is_empty());
        assert!(
            matches!(terminal.load().await.unwrap(), OplogEntry::Cancelled { start_index, .. } if start_index == start)
        );
        assert_eq!(store.directory.available_permits(), RECORDS - 3);
        drop(terminal);
        assert_eq!(store.directory.available_permits(), RECORDS);
    }

    #[test]
    async fn a_descendant_pin_preserves_the_root_request_during_repair() {
        let store = FrameStore::memory_only();
        let mut history = ReplayHistory::new(store.clone());
        let root = OplogIndex::INITIAL;
        let descendant = root.next();
        let end = descendant.next();
        let root_request = start_named(HostFunctionName::GolemEntityInvoke);
        let entries = BTreeMap::from([
            (root, root_request),
            (descendant, start_named(HostFunctionName::GolemEntityInvoke)),
            (end, end_for(descendant.as_u64(), 42)),
        ]);
        let skipped = DeletedRegions::from_regions([super::super::OplogRegion::from_index_range(
            root..=root,
        )]);
        history.ingest(&entries, root, &skipped).await.unwrap();
        history.charge_evidence(root, &entries[&root]).unwrap();
        let pin = history.pin_call(descendant).unwrap();
        history.retire_calls(end);
        assert!(matches!(
            history.start(root).await.unwrap(),
            OplogEntry::Start {
                function_name: HostFunctionName::GolemEntityInvoke,
                request: Some(_),
                ..
            }
        ));
        drop(pin);
        assert_eq!(store.directory.available_permits(), RECORDS - 1);
        drop(history);
        assert_eq!(store.directory.available_permits(), RECORDS);
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn parked_head_and_scan_candidates_own_distinct_reservations() {
        let (replay, _) = pending_spill_fixture(None).await;
        let start = OplogIndex::from_u64(2);
        let history = &replay.cursor.history;
        let size = history.record(start).unwrap().range.len();
        let (_, first) = history.candidate(start).await.unwrap();
        let (_, second) = history.candidate(start).await.unwrap();
        assert_eq!(first.num_permits(), size);
        assert_eq!(second.num_permits(), size);
        let state = replay.cursor.state.lock().await;
        let ((index, _), bytes) = state.replay_buffer.head.as_deref().unwrap();
        assert_eq!(*index, start);
        assert_eq!(bytes.num_permits(), size);
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn terminal_growth_charges_the_same_reservation_before_or_after_retained_claim() {
        for claim_first in [false, true] {
            let (replay, _) = pending_spill_fixture(None).await;
            let start = OplogIndex::from_u64(2);
            let end = OplogIndex::from_u64(4);
            let history = &replay.cursor.history;
            let size = history.record(start).unwrap().range.len();
            replay
                .try_get_oplog_entry(|entry| matches!(entry, OplogEntry::RemoveRetryPolicy { .. }))
                .await
                .unwrap()
                .unwrap();
            let charge = replay
                .cursor
                .state
                .lock()
                .await
                .starts
                .call_bytes(start)
                .unwrap();
            assert_eq!(charge.lock().unwrap().num_permits(), size);
            if !claim_first {
                replay.set_replay_target(end).await.unwrap();
            }
            let handle = replay
                .claim_concurrent_start(
                    &HostFunctionName::MonotonicClockNow,
                    &DurableFunctionType::ReadLocal,
                )
                .await
                .unwrap();
            if claim_first {
                replay.set_replay_target(end).await.unwrap();
            }
            let current = replay
                .cursor
                .state
                .lock()
                .await
                .starts
                .call_bytes(start)
                .unwrap();
            assert!(Arc::ptr_eq(&charge, &current));
            assert_eq!(
                charge.lock().unwrap().num_permits(),
                size + history.record(end).unwrap().range.len()
            );
            replay
                .set_replay_target(OplogIndex::from_u64(3))
                .await
                .unwrap();
            assert_eq!(charge.lock().unwrap().num_permits(), size);
            replay.set_replay_target(end).await.unwrap();
            assert_eq!(
                charge.lock().unwrap().num_permits(),
                size + history.record(end).unwrap().range.len()
            );
            drop(current);
            drop(handle);
            assert_eq!(Arc::strong_count(&charge), 1);
        }
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn suspended_child_hint_blocks_ancestor_adoption_but_not_a_sibling() {
        for observational in [false, true] {
            let (replay, ancestor) = pending_spill_fixture(Some(observational)).await;
            let store = replay.cursor.history.frame_store();
            let _resident = reserve(
                &store.resident,
                store.resident.available_permits(),
                "memory",
            )
            .unwrap();
            replay
                .set_replay_target(OplogIndex::from_u64(8))
                .await
                .unwrap();
            let stalled = store.cache.lock().await;
            let mut positional = Box::pin(replay.try_get_oplog_entry(|entry| {
                matches!(entry, OplogEntry::RemoveRetryPolicy { .. })
            }));
            assert!(futures::poll!(&mut positional).is_pending());
            assert_eq!(replay.last_replayed_index(), OplogIndex::from_u64(6));
            assert!(replay.cursor.advance_gate.try_lock().is_ok());
            let mut adoption = Box::pin(replay.with_claim_tx_admission(
                &ancestor,
                None,
                |handle, _| handle,
                async |_| unreachable!(),
            ));
            assert!(futures::poll!(&mut adoption).is_pending());
            drop(adoption);
            assert_eq!(
                replay
                    .cursor
                    .state
                    .try_lock()
                    .unwrap()
                    .starts
                    .retained_len(),
                3
            );
            let sibling = replay
                .claim_concurrent_start(
                    &HostFunctionName::MonotonicClockResolution,
                    &DurableFunctionType::ReadLocal,
                )
                .await
                .unwrap();
            assert_eq!(sibling.start_idx(), OplogIndex::from_u64(4));
            drop(stalled);
            assert_eq!(
                positional.await.unwrap().unwrap().0,
                OplogIndex::from_u64(8)
            );
            replay.claim_start_or_replay_end(ancestor).await.unwrap();
            assert!(!replay.has_unclaimed_retained_starts());
        }
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn failed_or_cancelled_prefetch_fences_concurrent_drain() {
        for cancel in [true, false] {
            let (replay, claim) = pending_spill_fixture(None).await;
            let store = replay.cursor.history.frame_store();
            let _resident = reserve(
                &store.resident,
                store.resident.available_permits(),
                "memory",
            )
            .unwrap();
            replay
                .set_replay_target(OplogIndex::from_u64(5))
                .await
                .unwrap();
            let stalled = store.cache.lock().await;
            let mut registration = Box::pin(replay.with_claim_tx_admission(
                &claim,
                None,
                |_, _| (),
                async |tx| {
                    tx.claim_start(&claim, &mut None).await?;
                    Ok(())
                },
            ));
            assert!(futures::poll!(&mut registration).is_pending());
            assert_eq!(replay.last_replayed_index(), OplogIndex::from_u64(2));
            let mut drain = Box::pin(replay.get_oplog_entry(None));
            assert!(futures::poll!(&mut drain).is_pending());
            if cancel {
                drop(registration);
                drop(stalled);
            } else {
                let record = replay
                    .cursor
                    .history
                    .record(OplogIndex::from_u64(4))
                    .unwrap();
                let Storage::Disk(spill) = &record.block.storage else {
                    panic!("expected spill")
                };
                let file = spill.file.clone();
                tokio::task::spawn_blocking(move || file.lock().unwrap().file.set_len(0).unwrap())
                    .await
                    .unwrap();
                drop(stalled);
                assert!(matches!(
                    registration.await,
                    Err(WorkerExecutorError::RecoveryRequired { .. })
                ));
            }
            assert!(matches!(
                drain.await,
                Err(WorkerExecutorError::RecoveryRequired { .. })
            ));
            assert_eq!(replay.last_replayed_index(), OplogIndex::from_u64(2));
        }
    }

    #[test]
    async fn skipped_evidence_shares_the_directory_budget_and_releases_it_on_failed_staging() {
        use super::super::{
            OplogRegion, ReplayState, ToolAttachmentReconstruction, append, open_primary_oplog,
        };
        use golem_common::model::oplog::attachment::{
            ToolAttachmentControl, ToolAttachmentId, ToolAttachmentSlot,
        };

        let (owner, oplog) = open_primary_oplog("skipped-start-budget").await;
        let start = start_named(HostFunctionName::Custom("skipped".into()));
        let mut entries = vec![start; 4];
        entries.push(OplogEntry::ToolAttachmentControl {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            attachment: ToolAttachmentId {
                creation_start: OplogIndex::INITIAL,
                slot: ToolAttachmentSlot::Stdout,
            },
            transition: ToolAttachmentControl::ReaderDiscarded,
        });
        append(&oplog, entries).await;
        let end = OplogIndex::from_u64(5);
        let skipped = DeletedRegions::from_regions([OplogRegion::from_index_range(
            OplogIndex::INITIAL..=end,
        )]);
        let store = FrameStore::memory_only();
        let _pressure = reserve(&store.directory, RECORDS - 4, "slots").unwrap();
        let result = ReplayState::scan_completion_markers(
            store.clone(),
            None,
            &oplog,
            &owner.agent_id,
            OplogIndex::INITIAL,
            OplogIndex::INITIAL,
            end,
            &skipped,
            &mut ToolAttachmentReconstruction::default(),
            None,
        )
        .await;
        assert!(
            matches!(result, Err(WorkerExecutorError::RecoveryRequired { details, .. }) if details.contains("record slots"))
        );
        assert_eq!(store.directory.available_permits(), 4);
        assert_eq!(store.evidence.available_permits(), MAX_RECORD);
    }

    #[test]
    async fn spill_pins_storage_until_the_last_reader_drops() {
        let store = FrameStore::new(Some(ReplayScratch::temporary().await));
        let resident = store.store_frame(&frame(200)).await.unwrap();
        assert!(store.resident.available_permits() < RESIDENT);
        let large = frame(RESIDENT);
        let disk = store.store_frame(&large).await.unwrap();
        let reader = disk.clone();
        drop(disk);
        drop(resident);
        assert_eq!(store.resident.available_permits(), RESIDENT);
        assert!(store.disk.available_permits() < SCRATCH / 4096);
        assert_eq!(reader.load().await.unwrap(), large);
        drop(reader);
        assert_eq!(store.disk.available_permits(), SCRATCH / 4096);
        assert_eq!(store.directory.available_permits(), RECORDS);
    }

    #[test]
    async fn scratch_refusal_releases_reservations_and_allows_a_fresh_attempt() {
        let store = FrameStore::new(Some(ReplayScratch::temporary().await));
        let _resident = reserve(&store.resident, RESIDENT, "memory").unwrap();
        let pressure = reserve(&store.disk, SCRATCH / 4096, "scratch").unwrap();
        let entry = frame(17);
        assert!(
            matches!(store.store_frame(&entry).await, Err(WorkerExecutorError::RecoveryRequired { details, .. }) if details.contains("available 0"))
        );
        assert_eq!(store.directory.available_permits(), RECORDS);
        drop(pressure);
        let retry = store.store_frame(&entry).await.unwrap();
        assert_eq!(retry.load().await.unwrap(), entry);
    }

    #[test]
    async fn staged_spill_releases_only_unpublished_pages_and_frame_pins_survive_retirement() {
        let store = FrameStore::new(Some(ReplayScratch::temporary().await));
        let _resident = reserve(&store.resident, RESIDENT, "memory").unwrap();
        let mut history = ReplayHistory::new(store.clone());
        let index = OplogIndex::INITIAL;
        let entry = frame(128);
        history
            .ingest(
                &BTreeMap::from([(index, entry.clone())]),
                index,
                &DeletedRegions::default(),
            )
            .await
            .unwrap();
        let pin = history.frame(index).unwrap();
        let mut staged = ReplayHistory::new(history.frame_store());
        staged
            .ingest(
                &BTreeMap::from([(index.next(), frame(200))]),
                index,
                &DeletedRegions::default(),
            )
            .await
            .unwrap();
        assert_eq!(store.disk.available_permits(), SCRATCH / 4096 - 2);
        drop(staged);
        history.retire_through(index);
        assert!(history.frame(index).is_err());
        assert_eq!(store.disk.available_permits(), SCRATCH / 4096 - 1);
        assert_eq!(pin.load().await.unwrap(), entry);
        drop(pin);
        assert_eq!(store.disk.available_permits(), SCRATCH / 4096);
    }

    #[test]
    async fn memory_exhaustion_without_scratch_is_not_missing_history() {
        let store = FrameStore::memory_only();
        let _resident = reserve(&store.resident, RESIDENT, "memory").unwrap();
        assert!(
            matches!(store.store_frame(&frame(7)).await, Err(WorkerExecutorError::RecoveryRequired { details, .. }) if details.contains("resident bytes"))
        );
        assert_eq!(store.directory.available_permits(), RECORDS);
    }

    #[test]
    async fn damaged_scratch_is_a_recovery_failure_before_decode() {
        let store = FrameStore::new(Some(ReplayScratch::temporary().await));
        let _resident = reserve(&store.resident, RESIDENT, "memory").unwrap();
        let record = store.store_frame(&frame(83)).await.unwrap();
        let file = store.tail.lock().unwrap().upgrade().unwrap();
        tokio::task::spawn_blocking(move || {
            let mut file = file.lock().unwrap();
            file.file.rewind().unwrap();
            file.file.write_all(&[255]).unwrap();
        })
        .await
        .unwrap();
        assert!(
            matches!(record.load().await, Err(WorkerExecutorError::RecoveryRequired { details, .. }) if details.contains("checksum"))
        );
        drop(record);
        assert_eq!(store.disk.available_permits(), SCRATCH / 4096);
    }
}

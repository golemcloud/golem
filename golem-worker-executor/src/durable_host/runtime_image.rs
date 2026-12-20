// GOL-1213 spike: runtime memory images of an agent, restored in place of an automatic
// application snapshot. Throwaway prototype; enabled by `GOLEM_SPIKE_RUNTIME_IMAGE=1`.
//
// The compilation service (and the executor's local compile fallback) instruments the component
// with the vendored Wizer's `instrument_component_for_runtime_image`, which exports readers and
// writers of every memory and mutable global under `wasmtime:wizer/access`. An image is taken
// right after an automatic snapshot is committed, while the agent is idle, and only when the
// host `ResourceTable` is empty. It is stored on local disk, bound to the agent, the oplog index
// of that `Snapshot` entry, the component revision and the Wasm hash. Recovery from that
// `Snapshot` entry restores the image instead of calling the guest `load-snapshot`, then replays
// the oplog after the index as usual.

use golem_common::model::OwnedAgentId;
use golem_common::model::component::ComponentRevision;
use golem_common::model::oplog::OplogIndex;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Instant;
use tracing::{info, warn};
use wasmtime::AsContextMut;
use wasmtime::component::{Func, Instance};

const ACCESS: &str = "wasmtime:wizer/access";
const MAGIC: &[u8; 8] = b"GRIMG001";

pub fn enabled() -> bool {
    std::env::var("GOLEM_SPIKE_RUNTIME_IMAGE").is_ok_and(|v| !v.is_empty() && v != "0")
}

/// `GOLEM_SPIKE_RUNTIME_IMAGE=delta` stores only the 4 KiB page runs that differ from the
/// memory of a fresh instance of the component.
fn delta_mode() -> bool {
    std::env::var("GOLEM_SPIKE_RUNTIME_IMAGE").as_deref() == Ok("delta")
}

const PAGE: usize = 4096;

/// The memories of a fresh instance per Wasm hash, taken only from instances whose core
/// initializer recorded no durable call, so the memory does not depend on the agent.
fn bases() -> &'static std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<Vec<Vec<u8>>>>>
{
    static BASES: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<Vec<Vec<u8>>>>>,
    > = std::sync::OnceLock::new();
    BASES.get_or_init(Default::default)
}

/// Remembers the memories of a fresh instance as the base of delta images of its component.
pub async fn remember_base(
    store: &mut (impl AsContextMut<Data: Send> + Send),
    instance: &Instance,
    wasm_hash: &str,
    bootstrap_empty: bool,
) {
    if !delta_mode() || !bootstrap_empty || bases().lock().unwrap().contains_key(wasm_hash) {
        return;
    }
    let Some(accessors) = accessors(store, instance) else {
        return;
    };
    let mut memories = Vec::new();
    for (read, _, _) in &accessors.memories {
        let Ok(f) = read.typed::<(), (Vec<u8>,)>(&*store) else {
            return;
        };
        let Ok((bytes,)) = f.call_async(&mut *store, ()).await else {
            return;
        };
        memories.push(bytes);
    }
    info!(
        bytes = memories.iter().map(Vec::len).sum::<usize>(),
        "GOL-1213: remembered fresh-instance memory as the delta base"
    );
    event(serde_json::json!({"event": "base", "wasm_hash": wasm_hash, "bytes": memories.iter().map(Vec::len).sum::<usize>()}));
    bases()
        .lock()
        .unwrap()
        .insert(wasm_hash.to_string(), std::sync::Arc::new(memories));
}

/// The runs of pages of `memory` that differ from `base` (zero-extended); the last page always
/// goes when the memory grew, so a restore grows the memory to its full size.
fn runs(memory: &[u8], base: &[u8]) -> Vec<(u64, u64)> {
    let differs = |p: usize| {
        let start = p * PAGE;
        let end = (start + PAGE).min(memory.len());
        if start >= base.len() {
            memory[start..end].iter().any(|b| *b != 0)
        } else {
            let base_end = end.min(base.len());
            memory[start..base_end] != base[start..base_end]
                || memory[base_end..end].iter().any(|b| *b != 0)
        }
    };
    let pages = memory.len().div_ceil(PAGE);
    let grew = memory.len() > base.len();
    let take = |p: usize| differs(p) || (grew && p == pages - 1);
    let mut runs = Vec::new();
    let mut p = 0;
    while p < pages {
        if take(p) {
            let start = p;
            while p < pages && take(p) {
                p += 1;
            }
            let (s, e) = (start * PAGE, (p * PAGE).min(memory.len()));
            runs.push((s as u64, (e - s) as u64));
        } else {
            p += 1;
        }
    }
    runs
}

fn dir() -> PathBuf {
    std::env::var("GOLEM_SPIKE_RUNTIME_IMAGE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join("golem-runtime-images"))
}

/// Appends one JSON line to `events.jsonl` in the image directory, the evidence of what the
/// executor did with images.
pub fn event(value: serde_json::Value) {
    let _ = std::fs::create_dir_all(dir());
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir().join("events.jsonl"))
    {
        let _ = writeln!(file, "{value}");
    }
}

fn path(agent: &OwnedAgentId) -> PathBuf {
    dir().join(format!(
        "{}.img",
        blake3::hash(agent.to_string().as_bytes()).to_hex()
    ))
}

/// Instruments a component for runtime images; gives the original bytes when disabled or when
/// the component cannot be instrumented.
pub fn instrument(bytes: Vec<u8>) -> Vec<u8> {
    if !enabled() {
        return bytes;
    }
    let started = Instant::now();
    match wasmtime_wizer::Wizer::new().instrument_component_for_runtime_image(&bytes) {
        Ok((_, instrumented)) => {
            info!(
                elapsed_ms = started.elapsed().as_millis(),
                "GOL-1213: instrumented component for runtime images"
            );
            instrumented
        }
        Err(error) => {
            warn!(%error, "GOL-1213: component cannot be instrumented for runtime images");
            bytes
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
enum GlobalType {
    I32,
    I64,
    F32,
    F64,
}

/// The accessors of one instance: (reader, writer) per memory and per mutable global.
struct Accessors {
    // (reader, writer, seek) per memory.
    memories: Vec<(Func, Func, Func)>,
    globals: Vec<(Func, Func)>,
}

fn export(
    store: &mut impl AsContextMut,
    instance: &Instance,
    parent: &wasmtime::component::ComponentExportIndex,
    name: &str,
) -> Option<Func> {
    let (_, index) = instance.get_export(&mut *store, Some(parent), name)?;
    instance.get_func(&mut *store, index)
}

/// Pairs readers and writers the way the instrumentation numbers them: readers `global{k}` and
/// `memory{k}` share one counter, setters `global-set{j}` count globals (immutable ones too) and
/// `memory-restore{j}` counts memories.
fn accessors(store: &mut impl AsContextMut, instance: &Instance) -> Option<Accessors> {
    let (_, parent) = instance.get_export(&mut *store, None, ACCESS)?;
    let mut memories = Vec::new();
    let mut globals = Vec::new();
    let (mut nglobals, mut nmemories) = (0u32, 0u32);
    for k in 0.. {
        if let Some(read) = export(store, instance, &parent, &format!("global{k}")) {
            if let Some(write) = export(store, instance, &parent, &format!("global-set{nglobals}"))
            {
                globals.push((read, write));
            }
            nglobals += 1;
        } else if let Some(read) = export(store, instance, &parent, &format!("memory{k}")) {
            let write = export(
                store,
                instance,
                &parent,
                &format!("memory-restore{nmemories}"),
            )?;
            let seek = export(store, instance, &parent, &format!("memory-seek{nmemories}"))?;
            memories.push((read, write, seek));
            nmemories += 1;
        } else {
            break;
        }
    }
    Some(Accessors { memories, globals })
}

#[derive(Serialize, Deserialize)]
struct Header {
    agent: String,
    fingerprint: String,
    oplog_index: u64,
    component_revision: u64,
    wasm_hash: String,
    // Bytes stored per memory: the whole memory, or the concatenated runs of a delta image.
    memory_lengths: Vec<u64>,
    // Full memory sizes.
    memory_sizes: Vec<u64>,
    // (offset, length) page runs per memory for a delta image.
    runs: Option<Vec<Vec<(u64, u64)>>>,
    globals: Vec<(GlobalType, u64)>,
}

pub struct Image {
    header: Header,
    memories: Vec<Vec<u8>>,
}

/// Why no image was taken or used.
#[derive(Debug)]
pub enum Declined {
    Disabled,
    NotInstrumented,
    HostResources(usize),
    Missing,
    Mismatch(String),
    Unreadable(String),
}

impl std::fmt::Display for Declined {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Declined::Disabled => write!(f, "runtime images are disabled"),
            Declined::NotInstrumented => write!(f, "component is not instrumented"),
            Declined::HostResources(n) => write!(f, "{n} host resources are live"),
            Declined::Missing => write!(f, "no image stored"),
            Declined::Mismatch(m) => write!(f, "image does not match: {m}"),
            Declined::Unreadable(m) => write!(f, "image unreadable: {m}"),
        }
    }
}

pub struct Binding {
    pub agent: OwnedAgentId,
    pub fingerprint: String,
    pub oplog_index: OplogIndex,
    pub component_revision: ComponentRevision,
    pub wasm_hash: String,
    // Whether the core initializer of this instance recorded no durable call.
    pub bootstrap_empty: bool,
}

async fn read_global(
    store: &mut (impl AsContextMut<Data: Send> + Send),
    read: &Func,
) -> anyhow::Result<(GlobalType, u64)> {
    if let Ok(f) = read.typed::<(), (i32,)>(&*store) {
        return Ok((GlobalType::I32, f.call_async(&mut *store, ()).await?.0 as u32 as u64));
    }
    if let Ok(f) = read.typed::<(), (i64,)>(&*store) {
        return Ok((GlobalType::I64, f.call_async(&mut *store, ()).await?.0 as u64));
    }
    if let Ok(f) = read.typed::<(), (f32,)>(&*store) {
        return Ok((
            GlobalType::F32,
            f.call_async(&mut *store, ()).await?.0.to_bits() as u64,
        ));
    }
    let f = read.typed::<(), (f64,)>(&*store)?;
    Ok((GlobalType::F64, f.call_async(&mut *store, ()).await?.0.to_bits()))
}

async fn write_global(
    store: &mut (impl AsContextMut<Data: Send> + Send),
    write: &Func,
    (ty, bits): (GlobalType, u64),
) -> anyhow::Result<()> {
    match ty {
        GlobalType::I32 => {
            write
                .typed::<(i32,), ()>(&*store)?
                .call_async(&mut *store, (bits as u32 as i32,))
                .await?
        }
        GlobalType::I64 => {
            write
                .typed::<(i64,), ()>(&*store)?
                .call_async(&mut *store, (bits as i64,))
                .await?
        }
        GlobalType::F32 => {
            write
                .typed::<(f32,), ()>(&*store)?
                .call_async(&mut *store, (f32::from_bits(bits as u32),))
                .await?
        }
        GlobalType::F64 => {
            write
                .typed::<(f64,), ()>(&*store)?
                .call_async(&mut *store, (f64::from_bits(bits),))
                .await?
        }
    }
    Ok(())
}

/// Takes an image of an idle instance and stores it, replacing the agent's previous image.
/// Declines, and removes the previous image, when any host resource is live.
pub async fn capture_and_store(
    store: &mut (impl AsContextMut<Data: Send> + Send),
    instance: &Instance,
    host_resources: usize,
    binding: Binding,
) -> Result<(), Declined> {
    if !enabled() {
        return Err(Declined::Disabled);
    }
    let file = path(&binding.agent);
    if host_resources > 0 {
        let _ = std::fs::remove_file(&file);
        return Err(Declined::HostResources(host_resources));
    }
    let accessors = accessors(store, instance).ok_or(Declined::NotInstrumented)?;
    let started = Instant::now();
    let mut memories = Vec::new();
    for (read, _, _) in &accessors.memories {
        let f = read
            .typed::<(), (Vec<u8>,)>(&*store)
            .map_err(|e| Declined::Unreadable(e.to_string()))?;
        let (bytes,) = f
            .call_async(&mut *store, ())
            .await
            .map_err(|e| Declined::Unreadable(e.to_string()))?;
        memories.push(bytes);
    }
    let mut globals = Vec::new();
    for (read, _) in &accessors.globals {
        globals.push(
            read_global(store, read)
                .await
                .map_err(|e| Declined::Unreadable(e.to_string()))?,
        );
    }
    let capture_ms = started.elapsed().as_secs_f64() * 1000.0;
    let memory_sizes = memories.iter().map(|m| m.len() as u64).collect::<Vec<_>>();
    let base = if delta_mode() {
        bases().lock().unwrap().get(&binding.wasm_hash).cloned()
    } else {
        None
    };
    let (memories, runs) = match base {
        Some(base) if base.len() == memories.len() => {
            let mut stored = Vec::new();
            let mut all_runs = Vec::new();
            for (memory, base) in memories.iter().zip(base.iter()) {
                let runs = runs(memory, base);
                let mut bytes = Vec::new();
                for (offset, len) in &runs {
                    bytes.extend_from_slice(&memory[*offset as usize..(*offset + *len) as usize]);
                }
                stored.push(bytes);
                all_runs.push(runs);
            }
            (stored, Some(all_runs))
        }
        _ => (memories, None),
    };
    let image = Image {
        header: Header {
            agent: binding.agent.to_string(),
            fingerprint: binding.fingerprint,
            oplog_index: binding.oplog_index.as_u64(),
            component_revision: binding.component_revision.get(),
            wasm_hash: binding.wasm_hash,
            memory_lengths: memories.iter().map(|m| m.len() as u64).collect(),
            memory_sizes,
            runs,
            globals,
        },
        memories,
    };
    let started = Instant::now();
    write_file(&file, &image).map_err(|e| Declined::Unreadable(e.to_string()))?;
    info!(
        oplog_index = image.header.oplog_index,
        bytes = image.header.memory_lengths.iter().sum::<u64>(),
        memory_bytes = image.header.memory_sizes.iter().sum::<u64>(),
        delta = image.header.runs.is_some(),
        capture_ms,
        store_ms = started.elapsed().as_secs_f64() * 1000.0,
        "GOL-1213: stored runtime image"
    );
    event(serde_json::json!({
        "event": "stored",
        "agent": image.header.agent,
        "oplog_index": image.header.oplog_index,
        "stored_bytes": image.header.memory_lengths.iter().sum::<u64>(),
        "memory_bytes": image.header.memory_sizes.iter().sum::<u64>(),
        "delta_runs": image.header.runs.as_ref().map(|r| r.iter().map(Vec::len).sum::<usize>()),
        "capture_ms": capture_ms,
    }));
    Ok(())
}

fn write_file(file: &PathBuf, image: &Image) -> std::io::Result<()> {
    std::fs::create_dir_all(dir())?;
    let tmp = file.with_extension("tmp");
    let header = serde_json::to_vec(&image.header)?;
    let mut out = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
    out.write_all(MAGIC)?;
    out.write_all(&(header.len() as u32).to_le_bytes())?;
    out.write_all(&header)?;
    for memory in &image.memories {
        out.write_all(memory)?;
    }
    out.into_inner()?.sync_all()?;
    std::fs::rename(tmp, file)
}

fn read_file(file: &PathBuf) -> Result<Image, Declined> {
    let mut input = match std::fs::File::open(file) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Declined::Missing),
        Err(e) => return Err(Declined::Unreadable(e.to_string())),
    };
    let unreadable = |e: std::io::Error| Declined::Unreadable(e.to_string());
    let mut magic = [0u8; 8];
    input.read_exact(&mut magic).map_err(unreadable)?;
    if &magic != MAGIC {
        return Err(Declined::Unreadable("bad magic".into()));
    }
    let mut len = [0u8; 4];
    input.read_exact(&mut len).map_err(unreadable)?;
    let mut header = vec![0u8; u32::from_le_bytes(len) as usize];
    input.read_exact(&mut header).map_err(unreadable)?;
    let header: Header =
        serde_json::from_slice(&header).map_err(|e| Declined::Unreadable(e.to_string()))?;
    let mut memories = Vec::new();
    for len in &header.memory_lengths {
        let mut memory = vec![0u8; *len as usize];
        input.read_exact(&mut memory).map_err(unreadable)?;
        memories.push(memory);
    }
    Ok(Image { header, memories })
}

/// The outcome of a restore attempt.
pub enum Restore {
    /// The instance holds the image's state.
    Restored,
    /// Nothing was written; the caller recovers the usual way.
    Declined(Declined),
    /// Writing failed part way; the instance is unusable and must be recreated.
    Broken(String),
}

/// Restores the agent's image into a fresh instance when it is bound to `binding`.
pub async fn restore(
    store: &mut (impl AsContextMut<Data: Send> + Send),
    instance: &Instance,
    host_resources: usize,
    binding: Binding,
) -> Restore {
    if !enabled() {
        return Restore::Declined(Declined::Disabled);
    }
    let file = path(&binding.agent);
    let started = Instant::now();
    let image = match read_file(&file) {
        Ok(image) => image,
        Err(declined) => return Restore::Declined(declined),
    };
    let read_ms = started.elapsed().as_secs_f64() * 1000.0;
    let h = &image.header;
    let mismatch = if h.agent != binding.agent.to_string() {
        Some(format!("agent {} != {}", h.agent, binding.agent))
    } else if h.fingerprint != binding.fingerprint {
        Some("agent incarnation differs".to_string())
    } else if h.oplog_index != binding.oplog_index.as_u64() {
        Some(format!("oplog index {} != {}", h.oplog_index, binding.oplog_index))
    } else if h.component_revision != binding.component_revision.get() {
        Some(format!(
            "revision {} != {}",
            h.component_revision, binding.component_revision
        ))
    } else if h.wasm_hash != binding.wasm_hash {
        Some("wasm hash differs".to_string())
    } else if host_resources > 0 {
        // The fresh instance's initializer acquired host resources the image does not know.
        Some(format!("{host_resources} host resources in the fresh instance"))
    } else if h.runs.is_some() && !binding.bootstrap_empty {
        // A delta image applies only to the agent-independent memory of a fresh instance.
        Some("delta image needs an initializer without durable calls".to_string())
    } else {
        None
    };
    if let Some(mismatch) = mismatch {
        return Restore::Declined(Declined::Mismatch(mismatch));
    }
    let Some(accessors) = accessors(store, instance) else {
        return Restore::Declined(Declined::NotInstrumented);
    };
    if accessors.memories.len() != image.memories.len()
        || accessors.globals.len() != h.globals.len()
    {
        return Restore::Declined(Declined::Mismatch("accessor shape differs".into()));
    }
    let started = Instant::now();
    for (m, ((_, write, seek), bytes)) in accessors.memories.iter().zip(&image.memories).enumerate()
    {
        let result = async {
            let write = write.typed::<(&[u8],), ()>(&*store)?;
            match &h.runs {
                None => write.call_async(&mut *store, (bytes.as_slice(),)).await,
                Some(runs) => {
                    let seek = seek.typed::<(u32,), ()>(&*store)?;
                    let mut at = 0usize;
                    for (offset, len) in &runs[m] {
                        let len = *len as usize;
                        seek.call_async(&mut *store, (*offset as u32,)).await?;
                        write
                            .call_async(&mut *store, (&bytes[at..at + len],))
                            .await?;
                        at += len;
                    }
                    Ok(())
                }
            }
        }
        .await;
        if let Err(e) = result {
            let _ = std::fs::remove_file(&file);
            return Restore::Broken(format!("restoring memory: {e:?}"));
        }
    }
    for ((_, write), global) in accessors.globals.iter().zip(&h.globals) {
        if let Err(e) = write_global(store, write, *global).await {
            let _ = std::fs::remove_file(&file);
            return Restore::Broken(format!("restoring global: {e:?}"));
        }
    }
    info!(
        oplog_index = h.oplog_index,
        bytes = h.memory_lengths.iter().sum::<u64>(),
        delta = h.runs.is_some(),
        read_ms,
        restore_ms = started.elapsed().as_secs_f64() * 1000.0,
        "GOL-1213: restored runtime image"
    );
    event(serde_json::json!({
        "event": "restored",
        "agent": h.agent,
        "oplog_index": h.oplog_index,
        "stored_bytes": h.memory_lengths.iter().sum::<u64>(),
        "delta": h.runs.is_some(),
        "read_ms": read_ms,
        "restore_ms": started.elapsed().as_secs_f64() * 1000.0,
    }));
    Restore::Restored
}

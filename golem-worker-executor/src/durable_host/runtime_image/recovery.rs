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

//! The parts of a start that concern runtime images: the bases kept right after the core
//! initializer, and the restore of a selected image record in place of the guest's
//! `load-snapshot`.
//!
//! A restore reads the chain of the selected record back to its full image through the bases
//! that the oplog entries record, at most [`MAX_CHAIN_LEN`] entries. Each entry gives the digest
//! that its payload must have and the index that the image stands at. A miss is found before the
//! first write into the instance; a failure after it leaves the instance broken. The caller
//! treats both as a failed load, which rejects the record, and the next start runs on a new
//! instance. A restore that succeeds also sets the agent-wide host state that the image carries.
//!
//! The host-side buffers of images take executor memory beside the agent's own memory: the kept
//! bases, the downloaded and decoded chain, and the image that a capture writes. Each part is
//! reserved with the executor's memory admission before it is allocated. When admission gives
//! no memory, the start keeps no bases and takes no images, a capture declines, and a restore
//! skips the record for this start, which recovers from an earlier record or by replay.

use super::agent::{AgentImages, restore_bytes};
use super::codec::{
    FORMAT_VERSION, HostState, ImageBase, ImageBinding, ImageMiss, MAX_CHAIN_LEN, MAX_MEMORY_BYTES,
    RuntimeImage, StoreImage,
};
use super::suspended::{self, ReadCallsError};
use super::{open_entries, recipes};
use crate::durable_host::p3::http::in_flight::ReopenedStreams;
use crate::durable_host::{DurableWorkerCtx, durable_session};
use crate::services::active_agents::{ActiveAgents, MemoryGrant};
use crate::services::oplog::{OplogOps, OplogPayloadDownloadError, UnreadableOplog};
use crate::services::{HasActiveAgents, HasOplog, HasWorker};
use crate::workerctx::WorkerCtx;
use golem_common::base_model::oplog::{
    RuntimeImageBase, RuntimeImageBinding, RuntimeImageLink, RuntimeImageOpenEntries,
};
use golem_common::model::oplog::{OplogEntry, OplogIndex, SnapshotState};
use golem_schema::Empty;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wasmtime::AsContextMut;
use wasmtime::component::Instance;

/// Whether the periodic snapshots of the agent of `ctx` are runtime images.
pub(crate) fn takes_runtime_images<Ctx: WorkerCtx>(ctx: &DurableWorkerCtx<Ctx>) -> bool {
    ctx.component_metadata().is_some_and(|component| {
        crate::worker::acquisition::takes_runtime_images(
            &ctx.state.config.oplog.default_snapshotting,
            ctx.state.config.oplog.default_snapshot_kind,
            ctx.owner_context(),
            &component.metadata,
        )
    })
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    /// Whether the agent takes runtime images while its invocations run.
    pub(crate) fn takes_images_in_flight(&self) -> bool {
        self.runtime_images.is_some() && self.state.config.oplog.runtime_images_in_flight
    }
}

/// What the images of the agent of `ctx` are bound to, inside the image.
pub(crate) fn binding<Ctx: WorkerCtx>(ctx: &DurableWorkerCtx<Ctx>) -> Option<ImageBinding> {
    let component = ctx.component_metadata()?;
    Some(ImageBinding {
        format_version: FORMAT_VERSION,
        agent_id: *ctx.agent_id(),
        fingerprint: ctx
            .public_state
            .worker()
            .get_initial_worker_metadata()
            .fingerprint,
        component_revision: component.revision,
        wasm_hash: component.wasm_hash,
    })
}

/// What the images of the agent of `ctx` are bound to, as the `Snapshot` entry records it.
pub(crate) fn recorded_binding<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
) -> Option<RuntimeImageBinding> {
    let component = ctx.component_metadata()?;
    Some(RuntimeImageBinding {
        component_revision: component.revision,
        wasm_hash: component.wasm_hash,
        format_version: FORMAT_VERSION,
    })
}

/// The memory admission of the executor that runs the agent of `ctx`.
pub(crate) fn admission<Ctx: WorkerCtx>(ctx: &DurableWorkerCtx<Ctx>) -> Arc<ActiveAgents<Ctx>> {
    ctx.public_state.worker().active_agents()
}

/// Keeps the memories of `instance`, whose core initializer has just run, as the base of the
/// full images of an agent that takes runtime images. Other agents keep no bases, so their starts
/// copy no memory. Without executor memory for the bases, the agent takes no images in this start.
pub(crate) async fn keep_initial_bases<Ctx: WorkerCtx>(
    store: &mut (impl AsContextMut<Data = Ctx> + Send),
    instance: &Instance,
) {
    let takes_images = takes_runtime_images(store.as_context().data().durable_ctx());
    let mut kept = None;
    if takes_images {
        let started = Instant::now();
        let plan = AgentImages::plan_initial(&mut store.as_context_mut(), instance);
        let bytes = plan.bytes();
        let admission = admission(store.as_context().data().durable_ctx());
        match admission.try_acquire(bytes).await {
            Some(grant) => {
                kept = Some(AgentImages::after_initializer(
                    &mut store.as_context_mut(),
                    instance,
                    plan,
                    grant,
                ));
                tracing::debug!(
                    elapsed_us = started.elapsed().as_micros() as u64,
                    bytes,
                    "Kept the bases of runtime images"
                );
            }
            None => tracing::info!(
                bytes,
                "The executor has no memory for the bases of runtime images; no images in this start"
            ),
        }
    }
    store
        .as_context_mut()
        .data_mut()
        .durable_ctx_mut()
        .runtime_images = kept;
}

/// How long each part of a restore took.
#[derive(Debug)]
pub(crate) struct RestoreTimes {
    /// Reading and decoding the chain's entries and payloads.
    pub read: Duration,
    /// The parts of `read`.
    pub read_parts: ReadTimes,
    /// The images in the chain.
    pub images: usize,
    /// Recreating the held host resources.
    pub recipes: Duration,
    pub decode: Duration,
    pub write: Duration,
    pub state: Duration,
}

/// How long each part of reading a chain took.
#[derive(Debug, Default)]
pub(crate) struct ReadTimes {
    /// Reading the `Snapshot` entries.
    pub entries: Duration,
    /// Downloading the payloads and decoding them into bytes.
    pub payloads: Duration,
    /// Checking the digests and decoding the images.
    pub parse: Duration,
}

/// Why a selected image record did not restore.
#[derive(Debug)]
pub(crate) enum RestoreFailure {
    /// Found before the first write into the instance.
    Miss(ImageMiss),
    /// The instance is broken.
    Broken(String),
    /// The oplog or the payload store failed to give the image; the record itself may be
    /// sound.
    Unavailable(String),
}

impl std::fmt::Display for RestoreFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RestoreFailure::Miss(miss) => write!(f, "{miss}"),
            RestoreFailure::Broken(error) => {
                write!(f, "the restore broke the instance: {error}")
            }
            RestoreFailure::Unavailable(error) => write!(f, "the image is unavailable: {error}"),
        }
    }
}

/// Restores the image record at `index` into `instance`, whose core initializer has just run.
/// An agent that takes no runtime images, such as one whose agent type has disabled snapshotting
/// or the application kind since it took the image, keeps no bases: the restore then takes the
/// bases from the instance, in which no guest code ran since the initializer, and drops them
/// after it. The temporary bases take executor memory like kept bases; without it, the image is
/// unavailable for this start.
pub(crate) async fn restore<Ctx: WorkerCtx>(
    store: &mut (impl AsContextMut<Data = Ctx> + Send),
    instance: &Instance,
    index: OplogIndex,
) -> Result<RestoreTimes, RestoreFailure> {
    let kept = store
        .as_context_mut()
        .data_mut()
        .durable_ctx_mut()
        .runtime_images
        .take();
    let Some(mut images) = kept else {
        let plan = AgentImages::plan_initial(&mut store.as_context_mut(), instance);
        let bytes = plan.bytes();
        let admission = admission(store.as_context().data().durable_ctx());
        let grant = admission.try_acquire(bytes).await.ok_or_else(|| {
            RestoreFailure::Unavailable(format!(
                "the executor has no memory for the {bytes} bytes of the bases of the restore"
            ))
        })?;
        let mut images =
            AgentImages::after_initializer(&mut store.as_context_mut(), instance, plan, grant);
        return restore_with(store, instance, index, &mut images).await;
    };
    let result = restore_with(store, instance, index, &mut images).await;
    store
        .as_context_mut()
        .data_mut()
        .durable_ctx_mut()
        .runtime_images = Some(images);
    result
}

async fn restore_with<Ctx: WorkerCtx>(
    store: &mut (impl AsContextMut<Data = Ctx> + Send),
    instance: &Instance,
    index: OplogIndex,
    images: &mut AgentImages,
) -> Result<RestoreTimes, RestoreFailure> {
    let (binding, recorded) = {
        let context = store.as_context();
        let ctx = context.data().durable_ctx();
        match (binding(ctx), recorded_binding(ctx)) {
            (Some(binding), Some(recorded)) => (binding, recorded),
            _ => {
                return Err(RestoreFailure::Miss(ImageMiss::Shape(
                    "the agent has no component".to_string(),
                )));
            }
        }
    };
    let started = Instant::now();
    let admission = admission(store.as_context().data().durable_ctx());
    // The chain is in use until the guest tasks are restored, so its grant is kept to the end. The
    // grant is declared first, so it is released only after the chain is dropped.
    let (_chain_grant, chain, open, read_parts) = {
        let (chain, open, read_parts, grant) =
            read_chain(store, index, &binding, &recorded, &admission).await?;
        (grant, chain, open, read_parts)
    };
    let pages = restore_bytes(&chain);
    let grant = admission.try_acquire(pages).await.ok_or_else(|| {
        RestoreFailure::Unavailable(format!(
            "the executor has no memory for the {pages} bytes of the image's pages"
        ))
    })?;
    let read = started.elapsed();
    let (_, last) = chain.last().expect("a chain holds at least one image");
    let recorded_calls = read_open_calls(store, index, &open, last).await?;
    let streams = reopen_streams(
        store.as_context_mut().data_mut().durable_ctx_mut(),
        last.store(),
    )
    .await
    .map_err(|error| {
        let reason = format!("a durable stream of the image does not open: {error}");
        match error {
            WorkerExecutorError::RecoveryRequired { .. }
            | WorkerExecutorError::OplogFenced { .. } => RestoreFailure::Unavailable(reason),
            _ => RestoreFailure::Miss(ImageMiss::Shape(reason)),
        }
    })?;

    let started = Instant::now();
    let recipes = recipes::recipes::<Ctx>();
    let held = super::state::held_host_handles(&mut store.as_context_mut(), instance)
        .map_err(|error| RestoreFailure::Miss(ImageMiss::Shape(error)))?;
    for info in &held {
        let Some(recipe) = recipes
            .iter()
            .find(|recipe| recipe.resource_type() == info.ty)
        else {
            return Err(RestoreFailure::Miss(ImageMiss::Shape(format!(
                "the core initializer holds a host resource at handle {} of instance {} that no \
                 recipe can delete",
                info.index, info.instance
            ))));
        };
        recipe
            .check_displaced(
                store.as_context_mut().data_mut().durable_ctx_mut(),
                info.rep,
            )
            .map_err(|error| {
                RestoreFailure::Miss(ImageMiss::Shape(format!(
                    "the core initializer's host resource at handle {} of instance {} cannot be \
                     deleted after the restore: {error}",
                    info.index, info.instance
                )))
            })?;
    }
    // A recreation decodes its record beside the payload. The resource it makes is then held in
    // the resource table like any resource of the agent.
    let record_bytes: u64 = last
        .store()
        .host_resources
        .iter()
        .map(|record| record.payload.len() as u64)
        .sum();
    let records_grant = admission.try_acquire(record_bytes).await.ok_or_else(|| {
        RestoreFailure::Unavailable(format!(
            "the executor has no memory for the {record_bytes} bytes of the host resource records"
        ))
    })?;
    let image_handles = super::state::image_host_handles(
        &mut store.as_context_mut(),
        instance,
        &last.store().handles,
    )
    .map_err(|error| RestoreFailure::Miss(ImageMiss::Shape(error)))?;
    let host_reps = recipes::recreate(
        store.as_context_mut().data_mut().durable_ctx_mut(),
        &recipes,
        &last.store().host_resources,
        &image_handles,
    )
    .await
    .map_err(RestoreFailure::Miss)?;
    drop(records_grant);
    let recipes_time = started.elapsed();

    let budget = memory_budget(store, instance);
    let restored = images
        .restore(
            &mut store.as_context_mut(),
            instance,
            &chain,
            &host_reps,
            budget,
            grant,
        )
        .await
        .map_err(RestoreFailure::Miss)?
        .map_err(|broken| RestoreFailure::Broken(broken.0))?;

    let mut context = store.as_context_mut();
    suspended::restore(
        &mut context,
        instance,
        last.store(),
        recorded_calls,
        streams,
        &host_reps,
    )
    .map_err(RestoreFailure::Broken)?;
    let ctx = context.data_mut().durable_ctx_mut();
    recipes::discard_displaced(ctx, &recipes, restored.dropped).map_err(RestoreFailure::Broken)?;
    restore_host_state(ctx, &last.host_state);
    ctx.state
        .dropped_call_events
        .started_from(index, open.calls);
    Ok(RestoreTimes {
        read,
        read_parts,
        images: chain.len(),
        recipes: recipes_time,
        decode: restored.decode,
        write: restored.write,
        state: restored.state,
    })
}

/// Opens the durable streams that the guest reads or writes in `image`.
async fn reopen_streams<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    image: &StoreImage,
) -> Result<ReopenedStreams, WorkerExecutorError> {
    Ok(ReopenedStreams {
        inputs: durable_session::reopen(ctx, &image.inputs).await?,
        results: durable_session::reopen_results(ctx, &image.invocations, &image.outputs).await?,
    })
}

/// Reads the calls that were in flight at `image`, the image of the record at `index` with the open
/// entries `open`. A record whose open entries replay cannot start from is a miss.
async fn read_open_calls<Ctx: WorkerCtx>(
    store: &mut (impl AsContextMut<Data = Ctx> + Send),
    index: OplogIndex,
    open: &RuntimeImageOpenEntries,
    image: &RuntimeImage,
) -> Result<Vec<suspended::RecordedCall>, RestoreFailure> {
    if *open != image.open_entries {
        return Err(RestoreFailure::Miss(ImageMiss::Shape(
            "the record names other open entries than the image".to_string(),
        )));
    }
    let (oplog, replay) = {
        let context = store.as_context();
        let ctx = context.data();
        (
            ctx.get_public_state().oplog(),
            ctx.durable_ctx().state.replay_state.clone(),
        )
    };
    let entries = open_entries::read(oplog.as_ref(), index, open)
        .await
        .map_err(|error| read_failure(&error, format!("the open entries cannot be read: {error}")))?
        .map_err(|reason| RestoreFailure::Miss(ImageMiss::Shape(reason)))?;
    // The start read the entries before it made the cursor. That read can fail although this one
    // did not, and replay then skips them.
    if let Some(skipped) = replay.first_skipped(entries.keys().copied()).await {
        return Err(RestoreFailure::Unavailable(format!(
            "this start skips the open entry {skipped}"
        )));
    }
    if !open.invocations.is_empty()
        && let Some(late) =
            open_entries::late_call(oplog.as_ref(), image.open_entries_through, index)
                .await
                .map_err(|error| {
                    read_failure(
                        &error,
                        format!("the entries before the image cannot be read: {error}"),
                    )
                })?
    {
        return Err(RestoreFailure::Miss(ImageMiss::Shape(format!(
            "the call entry at {late} came between the capture and the record of the image"
        ))));
    }
    let store_image = image.store();
    suspended::recorded_calls(&oplog, store_image, &entries)
        .await
        .map_err(|error| match error {
            ReadCallsError::Miss(miss) => RestoreFailure::Miss(miss),
            ReadCallsError::Unavailable(reason) => RestoreFailure::Unavailable(reason),
        })
}

fn read_failure(error: &UnreadableOplog, reason: String) -> RestoreFailure {
    if error.is_transient() {
        RestoreFailure::Unavailable(reason)
    } else {
        RestoreFailure::Miss(ImageMiss::Shape(reason))
    }
}

/// The agent-wide host state of `ctx` that an image carries.
pub(crate) fn host_state<Ctx: WorkerCtx>(ctx: &DurableWorkerCtx<Ctx>) -> HostState {
    HostState {
        retry_policy_mutations: ctx.state.runtime_retry_policy_mutations.clone(),
        forward_trace_context_headers: ctx.state.forward_trace_context_headers,
        next_retry_policy_scope_id: ctx.state.next_retry_policy_scope_id,
    }
}

/// A bound of the bytes that [`host_state`] copies from `ctx`.
pub(crate) fn host_state_bytes<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
) -> Result<u64, super::codec::Decline> {
    super::codec::retry_policy_mutation_bytes(&ctx.state.runtime_retry_policy_mutations)
        .map(|bytes| bytes as u64)
        .map_err(|error| super::codec::Decline(error.to_string()))
}

/// Sets the agent-wide host state of `ctx` to the state of an image, which replaces what the
/// core initializer set before the image.
fn restore_host_state<Ctx: WorkerCtx>(ctx: &mut DurableWorkerCtx<Ctx>, state: &HostState) {
    ctx.state
        .runtime_retry_policy_mutations
        .clone_from(&state.retry_policy_mutations);
    ctx.state.forward_trace_context_headers = state.forward_trace_context_headers;
    ctx.state.next_retry_policy_scope_id = state.next_retry_policy_scope_id;
}

/// The copies of a payload that exist at once while it is downloaded: the downloaded bytes and
/// the payload bytes. The decoded image is reserved by the bound its writer recorded.
const READ_COPIES: u64 = 2;

/// Reads the image record at `index` and the records it is based on, back to a full image, and
/// decodes each image against the digest and the index of its own entry. Gives the open entries of
/// the record at `index` too. It reserves executor memory for the payloads that its entries record
/// before it downloads them, and returns a grant of what the decoded chain holds, which the caller
/// keeps as long as the chain.
async fn read_chain<Ctx: WorkerCtx>(
    store: &mut (impl AsContextMut<Data = Ctx> + Send),
    index: OplogIndex,
    binding: &ImageBinding,
    recorded: &RuntimeImageBinding,
    admission: &ActiveAgents<Ctx>,
) -> Result<
    (
        Vec<(OplogIndex, RuntimeImage)>,
        RuntimeImageOpenEntries,
        ReadTimes,
        MemoryGrant,
    ),
    RestoreFailure,
> {
    let oplog = store.as_context().data().get_public_state().oplog();
    let mut times = ReadTimes::default();

    // Each entry names the base of its image, so the entries are read one after the other.
    let started = Instant::now();
    let mut entries = Vec::new();
    let mut payloads = Vec::new();
    let mut open = RuntimeImageOpenEntries::default();
    let mut next = Some(index);
    while let Some(at) = next {
        if entries.len() == MAX_CHAIN_LEN {
            return Err(RestoreFailure::Miss(ImageMiss::Shape(format!(
                "the image chain of the record at {index} holds more than {MAX_CHAIN_LEN} images"
            ))));
        }
        let entry = oplog.read(at).await.map_err(|error| {
            read_failure(&error, format!("the entry at {at} cannot be read: {error}"))
        })?;
        let OplogEntry::Snapshot {
            state:
                SnapshotState::RuntimeImage {
                    payload,
                    size,
                    base,
                    binding: entry_binding,
                    digest,
                    open_entries,
                },
            ..
        } = entry
        else {
            return Err(RestoreFailure::Miss(ImageMiss::Shape(format!(
                "the entry at {at} is not a runtime image"
            ))));
        };
        if *entry_binding != *recorded {
            return Err(RestoreFailure::Miss(ImageMiss::Shape(format!(
                "the entry at {at} records the binding {entry_binding:?}, not {recorded:?}"
            ))));
        }
        if at == index {
            open = *open_entries;
        }
        let link_base = base.link_base();
        if link_base.is_some_and(|base| base >= at) {
            return Err(RestoreFailure::Miss(ImageMiss::Shape(format!(
                "the image at {at} is based on a later entry"
            ))));
        }
        entries.push((at, base, digest));
        payloads.push((at, payload, size));
        next = link_base;
    }
    entries.reverse();
    payloads.reverse();
    times.entries = started.elapsed();

    let payload_bytes = payloads
        .iter()
        .fold(0u64, |total, (_, _, size)| total.saturating_add(*size));
    let reserved = payload_bytes.saturating_mul(READ_COPIES);
    let mut grant = admission.try_acquire(reserved).await.ok_or_else(|| {
        RestoreFailure::Unavailable(format!(
            "the executor has no memory for the {reserved} bytes of reading the image chain"
        ))
    })?;

    // The payloads do not depend on each other, so they are downloaded at the same time.
    let started = Instant::now();
    let payloads = futures::future::try_join_all(payloads.into_iter().map(|(at, payload, _)| {
        let oplog = &oplog;
        async move {
            oplog
                .download_payload_classified(payload)
                .await
                .map_err(|error| {
                    let reason = format!("the payload of the image at {at}: {error}");
                    match error {
                        OplogPayloadDownloadError::Backend(_) => {
                            RestoreFailure::Unavailable(reason)
                        }
                        OplogPayloadDownloadError::Corrupt(_) => {
                            RestoreFailure::Miss(ImageMiss::Decode(reason))
                        }
                    }
                })
        }
    }))
    .await?;
    times.payloads = started.elapsed();

    let started = Instant::now();
    let mut chain = Vec::with_capacity(entries.len());
    // Each payload records the bytes its decoded image holds, so they are reserved before any
    // image is decoded.
    let mut decoded = 0u64;
    for ((_, _, digest), bytes) in entries.iter().zip(&payloads) {
        decoded = decoded.saturating_add(
            RuntimeImage::decoded_bound(bytes, digest).map_err(RestoreFailure::Miss)?,
        );
    }
    let more = admission.try_acquire(decoded).await.ok_or_else(|| {
        RestoreFailure::Unavailable(format!(
            "the executor has no memory for the {decoded} bytes of the decoded image chain"
        ))
    })?;
    grant.merge(more);
    for ((at, base, _), bytes) in entries.into_iter().zip(payloads) {
        let image = RuntimeImage::decode(&bytes, binding).map_err(RestoreFailure::Miss)?;
        if image.base != image_base(&base) {
            return Err(RestoreFailure::Miss(ImageMiss::Shape(format!(
                "the image at {at} has another base than its entry records"
            ))));
        }
        chain.push((at, image));
    }
    times.parse = started.elapsed();
    let mut held = 0u64;
    for (_, image) in &chain {
        held += image
            .held_bytes()
            .map_err(|error| RestoreFailure::Miss(ImageMiss::Decode(error.to_string())))?
            as u64;
    }
    if let Some((_, last)) = chain.last() {
        held += last
            .store()
            .restored_bytes()
            .map_err(|error| RestoreFailure::Miss(ImageMiss::Decode(error.to_string())))?
            as u64;
    }
    let missing = held.saturating_sub(grant.bytes());
    if missing > 0 {
        let more = admission.try_acquire(missing).await.ok_or_else(|| {
            RestoreFailure::Unavailable(format!(
                "the executor has no memory for the {held} bytes of the decoded image chain"
            ))
        })?;
        grant.merge(more);
    }
    grant.shrink_to(held);
    Ok((chain, open, times, grant))
}

/// The base of an image as its oplog entry records it.
pub(crate) fn image_base(base: &RuntimeImageBase) -> ImageBase {
    match base.link_base() {
        Some(base) => ImageBase::Link { base },
        None => ImageBase::Full,
    }
}

/// The base that an oplog entry records for an image.
pub(crate) fn recorded_base(base: ImageBase) -> RuntimeImageBase {
    match base {
        ImageBase::Full => RuntimeImageBase::Full(Empty {}),
        ImageBase::Link { base } => RuntimeImageBase::Link(RuntimeImageLink { base }),
    }
}

/// The most bytes the memories of `instance` can hold, which bounds the memories an image may
/// restore into it.
fn memory_budget<Ctx: WorkerCtx>(
    store: &mut (impl AsContextMut<Data = Ctx> + Send),
    instance: &Instance,
) -> u64 {
    let mut store = store.as_context_mut();
    let mut budget: u64 = 0;
    for core in instance.snapshot_core_instances(&mut store) {
        for (_, memory) in core.snapshot_memories(&mut store) {
            let ty = memory.ty(&store);
            let most = ty
                .maximum()
                .map(|pages| pages.saturating_mul(ty.page_size()))
                .unwrap_or(MAX_MEMORY_BYTES)
                .min(MAX_MEMORY_BYTES);
            budget = budget.saturating_add(most);
        }
    }
    budget
}

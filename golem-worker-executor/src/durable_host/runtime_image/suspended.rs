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

//! The invocations that were in flight at a runtime image.
//!
//! The image holds the guest tasks that wait in their async callback, the host calls that they
//! wait for, and the host state of each invocation. The `Snapshot` record names the oplog entries
//! of those invocations and calls (see [`super::open_entries`]), and a start from the image
//! replays only them and the entries after the record.
//!
//! Replay begins each invocation from its `AgentInvocationStarted` as always. The state of the
//! image then replaces the state of a fresh invocation ([`continue_invocation`]), and the export
//! call continues the captured task instead of entering the guest. When the last invocation
//! began, every host call of the image runs again through its normal host function
//! ([`reissue`]). It claims its own recorded `Start`, so it gets its recorded result, or runs
//! under the rules that recovery has for an incomplete call.

use super::agent::PendingImage;
use super::codec::{
    Decline, GuestStream, GuestTaskImage, GuestTasks, HostCallImage, ImageMiss, InvocationImage,
    LentHandle, RetryScopeImage, StreamEnd, StreamRead, WaitableSet,
};
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::InvocationKey;
use crate::durable_host::durability::{GuestTaskContext, ImportNumbering, RetryPolicyScope};
use crate::durable_host::execution_state::InvocationExecutionState;
use crate::durable_host::golem::recipe::{record_chain, restore_chain};
use crate::durable_host::golem::v1x::GetPromiseResultEntry;
use crate::durable_host::p3::{DurableP3, durable_p3_view};
use crate::durable_host::rpc::WasmRpcEntry;
use crate::preview2::golem::agent::host::{HostInvocationWithStore, HostWasmRpcWithStore};
use crate::preview2::golem_api_1_x::host::HostGetPromiseResultWithStore;
use crate::services::oplog::{Oplog, OplogOps, OplogPayloadDownloadError};
use crate::worker::owner_lane::OwnerInvocationId;
use crate::workerctx::WorkerCtx;
use golem_common::base_model::oplog::RuntimeImageOpenEntries;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::{DurableInvocationId, HostRequest, OplogEntry, OplogIndex};
use golem_schema::schema::wit::encode_value;
use golem_schema::schema::wit::wire::SchemaValueTree;
use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use wasmtime::component::{HasSelf, Instance, Resource};
use wasmtime::snapshot::{CallImage, LendImage, ReissuedCall, SuspendedImage};
use wasmtime::{AsContextMut, StoreContextMut};
use wasmtime_wasi::p3::bindings::clocks::monotonic_clock::HostWithStore;

/// The recorded host call that a call of an image makes again.
pub(crate) struct RecordedCall {
    id: DurableInvocationId,
    function: HostFunctionName,
    again: CallAgain,
}

/// What a recorded call takes from its request to run again. It borrows its resources from the
/// guest, as the handles in its [`CallImage`].
enum CallAgain {
    WaitFor(u64),
    WaitUntil(u64),
    GetPromiseResult,
    AwaitInvocation,
    InvokeAndAwait {
        method_name: String,
        input: SchemaValueTree,
    },
}

impl CallAgain {
    fn of(function: &HostFunctionName, request: HostRequest) -> Result<Self, String> {
        match (function, request) {
            (
                HostFunctionName::P3MonotonicClockWaitFor,
                HostRequest::MonotonicClockDuration(request),
            ) => Ok(Self::WaitFor(request.duration_in_nanos)),
            (
                HostFunctionName::P3MonotonicClockWaitUntil,
                HostRequest::MonotonicClockTimestamp(request),
            ) => Ok(Self::WaitUntil(request.nanos)),
            (HostFunctionName::GolemApiGetPromiseResult, HostRequest::NoInput(_)) => {
                Ok(Self::GetPromiseResult)
            }
            (
                HostFunctionName::GolemRpcInvocationAwait,
                HostRequest::GolemRpcInvocationHandle(_),
            ) => Ok(Self::AwaitInvocation),
            (
                HostFunctionName::GolemRpcWasmRpcInvokeAndAwaitResult,
                HostRequest::GolemRpcInvoke(request),
            ) => Ok(Self::InvokeAndAwait {
                // The call moved the handles in its input to the target, so an input with one
                // cannot be made again.
                input: encode_value(&request.input)
                    .map_err(|error| format!("the input of the call: {error}"))?,
                method_name: request.method_name,
            }),
            (function, _) => Err(format!(
                "the recorded request of {function} cannot run again from an image"
            )),
        }
    }
}

/// Why the recorded calls of an image cannot be read.
pub(crate) enum ReadCallsError {
    Miss(ImageMiss),
    Unavailable(String),
}

/// Checks that the image and the open entries of its record name the same invocations and calls,
/// and reads what each call has to do again. `entries` are the open entries.
pub(crate) async fn recorded_calls(
    oplog: &Arc<dyn Oplog>,
    guest: &GuestTasks,
    invocations: &[InvocationImage],
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> Result<Vec<RecordedCall>, ReadCallsError> {
    check_entries(guest, invocations, entries)
        .map_err(|reason| ReadCallsError::Miss(ImageMiss::Shape(reason)))?;
    let mut calls = Vec::with_capacity(guest.calls.len());
    for call in &guest.calls {
        let Some(OplogEntry::Start {
            function_name,
            invocation_id: Some(id),
            request: Some(request),
            ..
        }) = entries.get(&call.start)
        else {
            return Err(ReadCallsError::Miss(ImageMiss::Shape(format!(
                "the call at {} has no recorded identity and request",
                call.start
            ))));
        };
        if !is_reissued(function_name) {
            return Err(ReadCallsError::Miss(ImageMiss::Shape(format!(
                "the call of {function_name} at {} cannot run again from an image",
                call.start
            ))));
        }
        let request = oplog
            .download_payload_classified(request.clone())
            .await
            .map_err(|error| {
                let reason = format!("the request of the call at {}: {error}", call.start);
                match error {
                    OplogPayloadDownloadError::Backend(_) => ReadCallsError::Unavailable(reason),
                    OplogPayloadDownloadError::Corrupt(_) => {
                        ReadCallsError::Miss(ImageMiss::Decode(reason))
                    }
                }
            })?;
        let again = CallAgain::of(function_name, request)
            .map_err(|reason| ReadCallsError::Miss(ImageMiss::Shape(reason)))?;
        calls.push(RecordedCall {
            id: *id,
            function: function_name.clone(),
            again,
        });
    }
    Ok(calls)
}

fn check_entries(
    guest: &GuestTasks,
    invocations: &[InvocationImage],
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> Result<(), String> {
    let started = entries
        .iter()
        .filter(|(_, entry)| matches!(entry, OplogEntry::AgentInvocationStarted { .. }))
        .map(|(index, _)| *index);
    if !started.eq(invocations.iter().map(|invocation| invocation.start)) {
        return Err("the record names other invocations than the image".to_string());
    }
    if guest.tasks.len() != invocations.len() {
        return Err(format!(
            "the image holds {} guest tasks for {} invocations",
            guest.tasks.len(),
            invocations.len()
        ));
    }
    let mut roots = guest
        .calls
        .iter()
        .map(|call| call.start)
        .collect::<Vec<_>>();
    roots.sort_unstable();
    let recorded = entries.iter().filter_map(|(index, entry)| match entry {
        OplogEntry::Start {
            parent_start_index: None,
            ..
        } => Some(*index),
        _ => None,
    });
    if !recorded.eq(roots) {
        return Err("the record names other calls than the image".to_string());
    }
    Ok(())
}

/// Whether [`reissue`] can run a call of `function` again.
pub(crate) fn is_reissued(function: &HostFunctionName) -> bool {
    matches!(
        function,
        HostFunctionName::P3MonotonicClockWaitFor
            | HostFunctionName::P3MonotonicClockWaitUntil
            | HostFunctionName::GolemApiGetPromiseResult
            | HostFunctionName::GolemRpcInvocationAwait
            | HostFunctionName::GolemRpcWasmRpcInvokeAndAwaitResult
    )
}

/// Puts the guest tasks of an image into `instance`, whose memories and handle tables are
/// restored, so that the next export calls continue them. Keeps the state of each invocation
/// for [`continue_invocation`]. `host_reps` gives the representation of each recreated host
/// resource, by (sub)instance and guest handle.
pub(crate) fn restore<Ctx: WorkerCtx>(
    store: &mut StoreContextMut<'_, Ctx>,
    instance: &Instance,
    guest: &GuestTasks,
    invocations: &[InvocationImage],
    recorded: Vec<RecordedCall>,
    host_reps: &HashMap<(u32, u32), u32>,
) -> Result<(), String> {
    let image = SuspendedImage::try_from(guest)?;
    let contexts = guest
        .tasks
        .iter()
        .map(|task| {
            (!task.retry_scopes.is_empty()).then(|| {
                Arc::new(GuestTaskContext {
                    scopes: Vec::new(),
                    retry_scopes: retry_scopes(&task.retry_scopes),
                }) as Arc<dyn Any + Send + Sync>
            })
        })
        .collect();
    let mut calls = Vec::with_capacity(recorded.len());
    for (call, recorded) in image.calls.iter().zip(recorded) {
        let task = usize::try_from(call.task)
            .ok()
            .and_then(|task| image.tasks.get(task))
            .ok_or_else(|| format!("a call of the image names the missing task {}", call.task))?;
        let borrowed = call
            .lends
            .iter()
            .map(|lend| {
                host_reps
                    .get(&(task.instance, lend.handle))
                    .copied()
                    .ok_or_else(|| {
                        format!(
                            "a call of the image borrows handle {} of instance {}, which holds no \
                             recreated host resource",
                            lend.handle, task.instance
                        )
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        calls.push(reissue(store, call, recorded, &borrowed)?);
    }
    instance
        .restore_suspended(&mut *store, &image, contexts, calls)
        .map_err(|error| format!("{error:#}"))?;
    store.data_mut().durable_ctx_mut().image_invocations = invocations
        .iter()
        .map(|invocation| (invocation.start, invocation.clone()))
        .collect();
    Ok(())
}

fn retry_scopes(scopes: &[RetryScopeImage]) -> Vec<RetryPolicyScope> {
    scopes
        .iter()
        .map(|scope| RetryPolicyScope {
            scope_id: scope.scope_id,
            policy: scope.policy.clone(),
        })
        .collect()
}

/// Gives the invocation that the loop just began the state that the restored image holds for it.
/// Does nothing for an invocation that began after the image.
pub(crate) fn continue_invocation<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
) -> Result<(), String> {
    let entry = ctx.state.invocations.loop_entry_mut();
    let Some(saved) = entry
        .start_index
        .and_then(|start| ctx.image_invocations.remove(&start))
    else {
        return Ok(());
    };
    entry
        .import_ordinals
        .restore(saved.start, &saved.import_ordinals);
    entry.retry_point = saved.retry_point;
    entry.scope_card_mint_ordinal = saved.scope_card_mint_ordinal;
    entry.tool_invocation_attempt_ordinals = saved
        .tool_attempt_ordinals
        .iter()
        .map(|(parent, next)| (OwnerInvocationId::Agent(*parent), *next))
        .collect();
    entry.trap_retry_scopes = retry_scopes(&saved.trap_retry_scopes);
    if saved.cancel_delivered
        && let Some(delivery) = entry.cancel_delivery()
    {
        delivery.restore_delivered();
    }
    let context = &mut entry.invocation_context;
    let mut held = Vec::with_capacity(saved.spans.len());
    for chain in saved.spans {
        held.push(restore_chain(context, chain)?.span_id().clone());
    }
    context.retain_spans(|span| held.contains(span));
    context.get(&saved.current_span_id)?;
    entry.current_span_id = saved.current_span_id;
    Ok(())
}

/// Makes the recorded call `recorded` again as `call` of the image. `borrowed` are the
/// representations of the resources that it borrows.
fn reissue<Ctx: WorkerCtx>(
    store: &mut StoreContextMut<'_, Ctx>,
    call: &CallImage,
    recorded: RecordedCall,
    borrowed: &[u32],
) -> Result<ReissuedCall, String> {
    let RecordedCall {
        id,
        function,
        again,
    } = recorded;
    // The call keeps the identity that it reserved when the guest made it. Its task had not
    // returned at the image, so the call was made before the cut-off of its invocation.
    let before = move |mut store: StoreContextMut<'_, Ctx>| {
        let ctx = store.data_mut().durable_ctx_mut();
        ctx.attribution.mark_next_import_before_cut_off(true);
        ctx.guest_imports
            .number_next_import(ImportNumbering::Recorded(id));
        Ok(())
    };
    let store = store.as_context_mut();
    match (again, borrowed) {
        (CallAgain::WaitFor(nanos), []) => {
            Ok(call.reissue_concurrent(store, before, move |accessor| {
                Box::pin(async move {
                    let accessor = accessor.with_getter::<DurableP3<Ctx>>(durable_p3_view::<Ctx>);
                    DurableP3::<Ctx>::wait_for(&accessor, nanos).await?;
                    Ok(())
                })
            }))
        }
        (CallAgain::WaitUntil(nanos), []) => {
            Ok(call.reissue_concurrent(store, before, move |accessor| {
                Box::pin(async move {
                    let accessor = accessor.with_getter::<DurableP3<Ctx>>(durable_p3_view::<Ctx>);
                    DurableP3::<Ctx>::wait_until(&accessor, nanos).await?;
                    Ok(())
                })
            }))
        }
        (CallAgain::GetPromiseResult, &[promise]) => {
            Ok(call.reissue_concurrent(store, before, move |accessor| {
                Box::pin(async move {
                    let accessor =
                        accessor.with_getter::<Durable<Ctx>>(|ctx| ctx.durable_ctx_mut());
                    let promise = Resource::<GetPromiseResultEntry>::new_borrow(promise);
                    let result = <Durable<Ctx> as HostGetPromiseResultWithStore<Ctx>>::get(
                        &accessor, promise,
                    )
                    .await
                    .map_err(wasmtime::Error::from_anyhow)?;
                    Ok((result,))
                })
            }))
        }
        (CallAgain::AwaitInvocation, &[invocation]) => {
            Ok(call.reissue_concurrent(store, before, move |accessor| {
                Box::pin(async move {
                    let accessor =
                        accessor.with_getter::<Durable<Ctx>>(|ctx| ctx.durable_ctx_mut());
                    let invocation = Resource::new_borrow(invocation);
                    let result = <Durable<Ctx> as HostInvocationWithStore<Ctx>>::await_(
                        &accessor, invocation,
                    )
                    .await
                    .map_err(wasmtime::Error::from_anyhow)?;
                    Ok((result,))
                })
            }))
        }
        // The scope card that the call lends to its target, if any, comes after its `self`.
        (CallAgain::InvokeAndAwait { method_name, input }, &[rpc, ref scope_card @ ..])
            if scope_card.len() <= 1 =>
        {
            let scope_card = scope_card.first().copied();
            Ok(call.reissue_concurrent(store, before, move |accessor| {
                Box::pin(async move {
                    let accessor =
                        accessor.with_getter::<Durable<Ctx>>(|ctx| ctx.durable_ctx_mut());
                    let result = <Durable<Ctx> as HostWasmRpcWithStore<Ctx>>::invoke_and_await(
                        &accessor,
                        Resource::<WasmRpcEntry>::new_borrow(rpc),
                        method_name,
                        input,
                        scope_card.map(Resource::new_borrow),
                    )
                    .await
                    .map_err(wasmtime::Error::from_anyhow)?;
                    Ok((result,))
                })
            }))
        }
        (_, borrowed) => Err(format!(
            "the call of {function} borrows {} resources",
            borrowed.len()
        )),
    }
}

type Durable<Ctx> = HasSelf<DurableWorkerCtx<Ctx>>;

impl HostCallImage {
    fn guest(&self) -> CallImage {
        CallImage {
            task: self.task,
            handle: self.handle,
            set: self.set,
            ty: self.ty,
            options: self.options,
            retptr: self.retptr,
            lends: self
                .lends
                .iter()
                .map(|lend| LendImage {
                    handle: lend.handle,
                    table: lend.table,
                })
                .collect(),
        }
    }
}

impl TryFrom<&GuestTasks> for SuspendedImage {
    type Error = String;

    fn try_from(guest: &GuestTasks) -> Result<Self, String> {
        use wasmtime::snapshot::{
            StreamEndImage, StreamImage, StreamReadImage, TaskImage, WaitableSetImage,
        };
        let end = |end: &super::codec::StreamEnd| StreamEndImage {
            handle: end.handle,
            set: end.set,
        };
        Ok(SuspendedImage {
            tasks: guest
                .tasks
                .iter()
                .map(|task| {
                    Ok(TaskImage {
                        instance: task.instance,
                        export: task.export,
                        context: task.context_slots.as_slice().try_into().map_err(|_| {
                            format!(
                                "a guest task has {} context slots",
                                task.context_slots.len()
                            )
                        })?,
                        thread: task.thread,
                        set: task.set,
                    })
                })
                .collect::<Result<_, String>>()?,
            sets: guest
                .sets
                .iter()
                .map(|set| WaitableSetImage {
                    instance: set.instance,
                    handle: set.handle,
                })
                .collect(),
            calls: guest.calls.iter().map(HostCallImage::guest).collect(),
            streams: guest
                .streams
                .iter()
                .map(|stream| StreamImage {
                    instance: stream.instance,
                    ty: stream.ty,
                    write: end(&stream.write),
                    read: end(&stream.read),
                    pending_read: stream.pending_read.as_ref().map(|read| StreamReadImage {
                        task: read.task,
                        options: read.options,
                        address: read.address,
                        count: read.count,
                    }),
                })
                .collect(),
        })
    }
}

/// The invocations in flight at a capture.
#[derive(Debug, Default)]
pub(crate) struct InFlight {
    /// Their state, in the order they started.
    invocations: Vec<InvocationImage>,
    starts: HashMap<InvocationKey, OplogIndex>,
}

impl InFlight {
    /// Reads the invocations in flight in the Store of `ctx`, whose event loop does not run.
    /// Declines when one of them has state that an image does not hold.
    pub(crate) fn of<Ctx: WorkerCtx>(ctx: &DurableWorkerCtx<Ctx>) -> Result<InFlight, Decline> {
        let mut in_flight = InFlight::default();
        for (key, entry) in ctx.state.invocations.entries() {
            if !entry.in_flight() {
                continue;
            }
            let image = invocation_image(entry)?;
            in_flight.starts.insert(*key, image.start);
            in_flight.invocations.push(image);
        }
        in_flight
            .invocations
            .sort_unstable_by_key(|invocation| invocation.start);
        Ok(in_flight)
    }

    /// The futures that the executor has in the Store for these invocations: the task that
    /// drives each export call.
    pub(crate) fn host_futures(&self) -> usize {
        self.invocations.len()
    }

    /// The `AgentInvocationStarted` of the invocation `key`, which orders its guest task.
    pub(crate) fn start(&self, key: Option<InvocationKey>) -> Option<OplogIndex> {
        self.starts.get(&key?).copied()
    }

    pub(crate) fn first_start(&self) -> Option<OplogIndex> {
        self.invocations.first().map(|invocation| invocation.start)
    }
}

fn invocation_image(entry: &InvocationExecutionState) -> Result<InvocationImage, Decline> {
    let start = entry
        .start_index
        .filter(|index| *index != OplogIndex::NONE)
        .ok_or_else(|| Decline("an invocation in flight has no recorded start".to_string()))?;
    let decline = |reason: &str| Err(Decline(format!("the invocation at {start} {reason}")));
    if entry.result_recorded_at_return || entry.authority.final_outcome_reached() {
        return decline("returned its result and still runs background work");
    }
    if !entry.streams().is_empty() {
        return decline("has open streams");
    }
    let tool_attempt_ordinals = entry
        .tool_invocation_attempt_ordinals
        .iter()
        .map(|(parent, next)| match parent {
            OwnerInvocationId::Agent(parent) => Ok((*parent, *next)),
            OwnerInvocationId::Entity(_) => {
                Err(Decline(format!("the invocation at {start} runs a tool")))
            }
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let context = &entry.invocation_context;
    let mut spans = context.spans.values().collect::<Vec<_>>();
    spans.sort_unstable_by_key(|span| span.span_id().0);
    Ok(InvocationImage {
        start,
        import_ordinals: entry.import_ordinals.next_ordinals(),
        retry_point: entry.retry_point,
        scope_card_mint_ordinal: entry.scope_card_mint_ordinal,
        tool_attempt_ordinals: tool_attempt_ordinals.into_iter().collect(),
        trap_retry_scopes: retry_scope_images(&entry.trap_retry_scopes),
        spans: spans
            .into_iter()
            .map(|span| record_chain(context, span))
            .collect(),
        current_span_id: entry.current_span_id.clone(),
        cancel_delivered: entry
            .cancel_delivery()
            .is_some_and(|delivery| delivery.is_delivered()),
    })
}

fn retry_scope_images(scopes: &[RetryPolicyScope]) -> Vec<RetryScopeImage> {
    scopes
        .iter()
        .map(|scope| RetryScopeImage {
            scope_id: scope.scope_id,
            policy: scope.policy.clone(),
        })
        .collect()
}

/// Adds the waitable sets and streams of the guest and the invocations in flight to the image of
/// `pending`, and sets the open entries of its record. `entries` are the entries that replay sees
/// from the start of the first invocation in flight to the end of the oplog; an idle agent has none.
pub(crate) fn add_to_image<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    pending: &mut PendingImage,
    in_flight: InFlight,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> Result<(), Decline> {
    let guest = &pending.guest_tasks;
    let locals = &pending.guest_locals;
    if guest.tasks.len() != in_flight.invocations.len() {
        return Err(Decline(format!(
            "{} guest tasks wait for {} invocations in flight",
            guest.tasks.len(),
            in_flight.invocations.len()
        )));
    }
    for invocation in &in_flight.invocations {
        let Some(OplogEntry::AgentInvocationStarted { wallet_pin, .. }) =
            entries.get(&invocation.start)
        else {
            return Err(Decline(format!(
                "the entry at {} does not start an invocation",
                invocation.start
            )));
        };
        let bound = ctx
            .state
            .invocations
            .entries()
            .find(|(_, entry)| entry.start_index == Some(invocation.start))
            .and_then(|(_, entry)| entry.authority.bound_scope_card())
            .map(|card| card.scope_card_id);
        // Replay installs the scope card of the start again.
        if bound != wallet_pin.scope_card_id {
            return Err(Decline(format!(
                "the invocation at {} lost its scope card",
                invocation.start
            )));
        }
    }
    let ids = locals
        .activities
        .iter()
        .map(|activity| activity.and_then(|activity| ctx.guest_imports.reserved_id(activity)))
        .collect::<Option<Vec<_>>>()
        .filter(|ids| ids.len() == guest.calls.len())
        .ok_or_else(|| Decline("a host call in flight has no durable identity".to_string()))?;
    let trees = CallTrees::find(entries, &ids).map_err(|postponed| {
        if let Some(function) = &postponed.by {
            crate::metrics::workers::record_runtime_image_postponed(function);
        }
        Decline(postponed.reason)
    })?;
    let mut tasks = Vec::with_capacity(guest.tasks.len());
    for (task, context) in guest.tasks.iter().zip(&locals.contexts) {
        let retry_scopes = match context {
            None => Vec::new(),
            Some(context) => {
                let context = context
                    .downcast_ref::<GuestTaskContext>()
                    .ok_or_else(|| Decline("a guest task has an unknown context".to_string()))?;
                if !context.scopes.is_empty() {
                    return Err(Decline(
                        "a guest task runs in a custom durable invocation".to_string(),
                    ));
                }
                retry_scope_images(&context.retry_scopes)
            }
        };
        tasks.push(GuestTaskImage {
            instance: task.instance,
            export: task.export,
            context_slots: task.context.to_vec(),
            thread: task.thread,
            set: task.set,
            retry_scopes,
        });
    }
    let end = |end: &wasmtime::snapshot::StreamEndImage| StreamEnd {
        handle: end.handle,
        set: end.set,
    };
    let guest_tasks = GuestTasks {
        tasks,
        sets: guest
            .sets
            .iter()
            .map(|set| WaitableSet {
                instance: set.instance,
                handle: set.handle,
            })
            .collect(),
        calls: guest
            .calls
            .iter()
            .zip(trees.roots)
            .map(|(call, start)| HostCallImage {
                start,
                task: call.task,
                handle: call.handle,
                set: call.set,
                ty: call.ty,
                options: call.options,
                retptr: call.retptr,
                lends: call
                    .lends
                    .iter()
                    .map(|lend| LentHandle {
                        handle: lend.handle,
                        table: lend.table,
                    })
                    .collect(),
            })
            .collect(),
        streams: guest
            .streams
            .iter()
            .map(|stream| GuestStream {
                instance: stream.instance,
                ty: stream.ty,
                write: end(&stream.write),
                read: end(&stream.read),
                pending_read: stream.pending_read.as_ref().map(|read| StreamRead {
                    task: read.task,
                    options: read.options,
                    address: read.address,
                    count: read.count,
                }),
            })
            .collect(),
    };
    pending.image.open_entries = RuntimeImageOpenEntries {
        invocations: in_flight
            .invocations
            .iter()
            .map(|invocation| invocation.start)
            .collect(),
        calls: trees.entries,
    };
    pending.image.open_entries_through = entries
        .last_key_value()
        .map_or(OplogIndex::NONE, |(index, _)| *index);
    let store = pending.image.store_mut();
    store.guest_tasks = guest_tasks;
    store.invocations = in_flight.invocations;
    Ok(())
}

/// The entries of the host calls that the guest has not received yet.
#[derive(Debug, PartialEq, Eq)]
struct CallTrees {
    /// The `Start` of each call.
    roots: Vec<OplogIndex>,
    /// The entries of the calls and of the calls that they made, ascending.
    entries: Vec<OplogIndex>,
}

/// Why the calls in flight cannot be in an image.
#[derive(Debug)]
struct Postponed {
    /// The function of the call that cannot run again from an image.
    by: Option<HostFunctionName>,
    reason: String,
}

impl From<String> for Postponed {
    fn from(reason: String) -> Self {
        Self { by: None, reason }
    }
}

impl CallTrees {
    /// Finds the calls `ids` in `entries`. Fails when one of them cannot run again from an image,
    /// or when another durable call is open.
    fn find(
        entries: &BTreeMap<OplogIndex, OplogEntry>,
        ids: &[DurableInvocationId],
    ) -> Result<CallTrees, Postponed> {
        let mut roots = vec![None; ids.len()];
        let mut members = BTreeSet::new();
        // The calls outside the trees that have no terminal yet.
        let mut others = BTreeMap::new();
        let mut found = Vec::new();
        for (index, entry) in entries {
            match entry {
                OplogEntry::Start {
                    parent_start_index,
                    observational_owner,
                    invocation_id,
                    function_name,
                    ..
                } => {
                    let member = match parent_start_index {
                        Some(parent) => members.contains(parent),
                        None => {
                            let position = invocation_id
                                .and_then(|id| ids.iter().position(|call| *call == id));
                            if let Some(position) = position {
                                if !is_reissued(function_name) {
                                    return Err(Postponed {
                                        by: Some(function_name.clone()),
                                        reason: format!("a call of {function_name} is in flight"),
                                    });
                                }
                                if let Some(first) = roots[position].replace(*index) {
                                    return Err(format!(
                                        "the entries at {first} and {index} start the same call"
                                    )
                                    .into());
                                }
                            }
                            position.is_some()
                        }
                    };
                    if member {
                        members.insert(*index);
                        found.push(*index);
                    } else if observational_owner.is_some_and(|owner| members.contains(&owner)) {
                        return Err(format!(
                            "the call in flight at {index} belongs to a call of the guest"
                        )
                        .into());
                    } else {
                        others.insert(*index, function_name);
                    }
                }
                OplogEntry::End { start_index, .. } | OplogEntry::Cancelled { start_index, .. } => {
                    if members.contains(start_index) {
                        found.push(*index);
                    } else {
                        others.remove(start_index);
                    }
                }
                _ => {}
            }
        }
        if let Some((index, function)) = others.first_key_value() {
            return Err(Postponed {
                by: Some((*function).clone()),
                reason: format!("the call of {function} at {index} is in flight"),
            });
        }
        let roots = roots
            .into_iter()
            .zip(ids)
            .map(|(root, id)| root.ok_or_else(|| format!("the call {id} has no Start")))
            .collect::<Result<_, String>>()?;
        Ok(CallTrees {
            roots,
            entries: found,
        })
    }
}

#[cfg(test)]
mod tests;

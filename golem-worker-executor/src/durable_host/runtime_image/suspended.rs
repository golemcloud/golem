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
//!
//! An export can return its result while its task goes on with background work. The record then
//! also names the entry of the result. Replay takes the result from that entry and continues the
//! task. An export that returned streams has no such entry until the guest has written them: its
//! result is in the session of the invocation, and replay continues the streams of that session.

use super::agent::PendingImage;
use super::codec::{
    Decline, GuestStream, GuestTaskImage, GuestTasks, HostCallImage, HostEndRecord, HostEndState,
    HostPart, ImageMiss, InvocationImage, InvocationReturn, LentHandle, RetryScopeImage,
    StoreImage, StreamEnd, StreamOutputImage, StreamRead, StreamWrite, TransmissionImage,
    TransmitType, WaitableSet, policy_bytes, vec_bytes,
};
use super::open_entries;
use crate::durable_host::InvocationKey;
use crate::durable_host::concurrent::LeftIncomplete;
use crate::durable_host::durability::{GuestTaskContext, ImportNumbering, RetryPolicyScope};
use crate::durable_host::durable_session::OpenOutput;
use crate::durable_host::execution_state::InvocationExecutionState;
use crate::durable_host::golem::recipe::{
    SpanChainRecord, chain_bound, record_chain, restore_chain,
};
use crate::durable_host::golem::v1x::GetPromiseResultEntry;
use crate::durable_host::p3::http::in_flight as http;
use crate::durable_host::p3::{DurableP3, durable_p3_view};
use crate::durable_host::rdbms::run_again::{self, RecordedOperation, reads_result_stream};
use crate::durable_host::replay_state::is_custom_invocation_start;
use crate::durable_host::rpc::WasmRpcEntry;
use crate::durable_host::websocket::client::WebSocketConnectionEntry;
use crate::durable_host::{DurableWorkerCtx, TcpSocketStreamDirection};
use crate::preview2::golem::agent::host::{HostInvocationWithStore, HostWasmRpcWithStore};
use crate::preview2::golem::websocket::client::HostWebsocketConnectionWithStore;
use crate::preview2::golem_api_1_x::host::HostGetPromiseResultWithStore;
use crate::services::oplog::{Oplog, OplogOps, OplogPayloadDownloadError};
use crate::worker::owner_lane::OwnerInvocationId;
use crate::workerctx::WorkerCtx;
use golem_common::base_model::oplog::RuntimeImageOpenEntries;
use golem_common::model::InvocationId;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::payload::types::SerializableP3HttpClientSend;
use golem_common::model::oplog::{DurableInvocationId, HostRequest, OplogEntry, OplogIndex};
use golem_schema::schema::wit::encode_value;
use golem_schema::schema::wit::wire::SchemaValueTree;
use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use wasmtime::component::{HasSelf, Instance, Resource};
use wasmtime::snapshot::{
    CallImage, HostEndImage, LendImage, ReissuedCall, StreamImage, SuspendedImage, SuspendedLocals,
    TaskImage, WaitableSetImage,
};
use wasmtime::{AsContextMut, StoreContextMut};
use wasmtime_wasi::p3::bindings::clocks::monotonic_clock::HostWithStore;

/// The recorded host call that a call of an image makes again.
pub(crate) struct RecordedCall {
    start: OplogIndex,
    before_cut_off: bool,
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
    SendRequest(Box<SerializableP3HttpClientSend>),
    ReceiveMessage,
    ReceiveMessageWithTimeout(u64),
    Database(RecordedOperation),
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
            (HostFunctionName::P3HttpClientSend, HostRequest::P3HttpClientSend(request)) => {
                Ok(Self::SendRequest(Box::new(request.request)))
            }
            (HostFunctionName::WebsocketClientReceive, HostRequest::WebsocketReceive(_)) => {
                Ok(Self::ReceiveMessage)
            }
            (
                HostFunctionName::WebsocketClientReceiveWithTimeout,
                HostRequest::WebsocketReceiveWithTimeout(request),
            ) => Ok(Self::ReceiveMessageWithTimeout(request.timeout_ms)),
            (function, request) => RecordedOperation::of(function, request)
                .map(Self::Database)
                .ok_or_else(|| {
                    format!("the recorded request of {function} cannot run again from an image")
                }),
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
    image: &StoreImage,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> Result<Vec<RecordedCall>, ReadCallsError> {
    check_entries(image, entries)
        .map_err(|reason| ReadCallsError::Miss(ImageMiss::Shape(reason)))?;
    let guest = &image.guest_tasks;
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
            start: call.start,
            before_cut_off: call.before_cut_off,
            id: *id,
            function: function_name.clone(),
            again,
        });
    }
    Ok(calls)
}

fn check_entries(
    image: &StoreImage,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> Result<(), String> {
    let StoreImage {
        guest_tasks: guest,
        invocations,
        bodies,
        transmissions,
        inputs,
        outputs,
        tcp_streams,
        ..
    } = image;
    // Each start in the entries, with the result of its invocation.
    let recorded = entries.iter().filter_map(|(index, entry)| match entry {
        OplogEntry::AgentInvocationStarted { invocation_id, .. } => {
            Some((*index, find_result(entries, *invocation_id)))
        }
        _ => None,
    });
    if !recorded.eq(invocations
        .iter()
        .map(|invocation| (invocation.start, invocation.returned.terminal())))
    {
        return Err("the record names other invocations than the image".to_string());
    }
    if guest.tasks.len() != invocations.len() {
        return Err(format!(
            "the image holds {} guest tasks for {} invocations",
            guest.tasks.len(),
            invocations.len()
        ));
    }
    if !guest.tasks.iter().map(|task| task.returned).eq(invocations
        .iter()
        .map(|invocation| invocation.returned != InvocationReturn::Running))
    {
        return Err("a guest task and its invocation do not agree on their return".to_string());
    }
    for image in invocations {
        if let InvocationReturn::Streaming { invocation, .. } = image.returned
            && !is_start_of(entries, image.start, invocation)
        {
            return Err(format!(
                "the invocation at {} is not the one whose result has streams",
                image.start
            ));
        }
    }
    for output in outputs {
        if !invocations.iter().any(|open| {
            open.start == output.invocation
                && matches!(open.returned, InvocationReturn::Streaming { .. })
        }) {
            return Err(format!(
                "the stream {} is in the result of no returned invocation of the image",
                output.transport_stream_id
            ));
        }
    }
    let mut roots = guest
        .calls
        .iter()
        .map(|call| call.start)
        .chain(bodies.iter().map(|body| body.start))
        .chain(transmissions.iter().filter_map(|open| open.start))
        .chain(tcp_streams.iter().map(|stream| stream.start))
        .collect::<Vec<_>>();
    roots.sort_unstable();
    let recorded = entries.iter().filter_map(|(index, entry)| match entry {
        OplogEntry::Start {
            parent_start_index,
            function_name,
            ..
        } if parent_start_index.is_none() || reads_result_stream(function_name) => Some(*index),
        _ => None,
    });
    if !recorded.eq(roots) {
        return Err("the record names other calls than the image".to_string());
    }
    for body in bodies {
        let id = match entries.get(&body.start) {
            Some(OplogEntry::Start { invocation_id, .. }) => *invocation_id,
            _ => None,
        };
        if id != Some(body.id) || !invocations.iter().any(|open| open.start == body.invocation) {
            return Err(format!(
                "the HTTP response body at {} is not the recorded one",
                body.start
            ));
        }
    }
    for stream in tcp_streams {
        let function = match stream.direction {
            TcpSocketStreamDirection::Send => HostFunctionName::P3SocketsTypesTcpSocketSend,
            TcpSocketStreamDirection::Receive => HostFunctionName::P3SocketsTypesTcpSocketReceive,
        };
        let is_recorded = matches!(
            entries.get(&stream.start),
            Some(OplogEntry::Start { invocation_id, function_name, .. })
                if *invocation_id == Some(stream.id) && *function_name == function
        );
        if !is_recorded
            || !invocations
                .iter()
                .any(|open| open.start == stream.invocation)
        {
            return Err(format!(
                "the TCP stream at {} is not the recorded one",
                stream.start
            ));
        }
    }
    for transmission in transmissions {
        check_transmission(transmission, image, entries)?;
    }
    for input in inputs {
        if !is_start_of(entries, input.invocation, input.consumer) {
            return Err(format!(
                "the durable stream {} is read by no invocation of the image",
                input.transport_stream_id
            ));
        }
    }
    Ok(())
}

/// Whether the entry at `start` starts `invocation`.
fn is_start_of(
    entries: &BTreeMap<OplogIndex, OplogEntry>,
    start: OplogIndex,
    invocation: InvocationId,
) -> bool {
    matches!(
        entries.get(&start),
        Some(OplogEntry::AgentInvocationStarted { invocation_id, .. })
            if *invocation_id == invocation
    )
}

/// The entry in `entries` of the result that the export of `invocation` returned.
fn find_result(
    entries: &BTreeMap<OplogIndex, OplogEntry>,
    invocation: InvocationId,
) -> Option<OplogIndex> {
    entries
        .iter()
        .find(|(_, entry)| open_entries::result_of(entry) == Some(invocation))
        .map(|(index, _)| *index)
}

/// Checks that the transmission belongs to a send that runs again, or to an invocation in flight
/// whose recorded call it continues.
fn check_transmission(
    transmission: &TransmissionImage,
    image: &StoreImage,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> Result<(), String> {
    let TransmissionImage {
        send, id, start, ..
    } = transmission;
    let runs_again = image
        .guest_tasks
        .calls
        .iter()
        .any(|call| call.start == *send);
    let is_in_flight = id.is_some_and(|id| {
        image
            .invocations
            .iter()
            .any(|invocation| invocation.start == id.anchor)
    });
    if !runs_again && !is_in_flight {
        return Err(format!(
            "the transmission of the send at {send} belongs to nothing in flight"
        ));
    }
    let Some(start) = start else {
        return Ok(());
    };
    match entries.get(start) {
        Some(OplogEntry::Start {
            function_name: HostFunctionName::P3HttpClientRequestBodyTransmission,
            invocation_id,
            ..
        }) if invocation_id == id => Ok(()),
        _ => Err(format!(
            "the transmission call at {start} is not the recorded one"
        )),
    }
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
            | HostFunctionName::P3HttpClientSend
            | HostFunctionName::WebsocketClientReceive
            | HostFunctionName::WebsocketClientReceiveWithTimeout
    ) || run_again::runs_again(function)
}

/// Whether a call of `function` has no host work left once the guest dropped it, although its
/// `Start` stays without a terminal.
fn ends_with_its_drop(function: &HostFunctionName) -> bool {
    matches!(
        function,
        HostFunctionName::WebsocketClientReceive
            | HostFunctionName::WebsocketClientReceiveWithTimeout
    )
}

/// Puts the guest tasks of an image into `instance`, whose memories and handle tables are
/// restored, so that the next export calls continue them. Keeps the state of each invocation
/// for [`continue_invocation`]. `streams` are the durable streams of the image, opened again.
/// `host_reps` gives the representation of each recreated host resource, by (sub)instance and
/// guest handle.
pub(crate) fn restore<Ctx: WorkerCtx>(
    store: &mut StoreContextMut<'_, Ctx>,
    instance: &Instance,
    saved: &StoreImage,
    recorded: Vec<RecordedCall>,
    streams: http::ReopenedStreams,
    host_reps: &HashMap<(u32, u32), u32>,
) -> Result<(), String> {
    let guest = &saved.guest_tasks;
    let image = SuspendedImage::try_from(guest)?;
    let contexts = guest.tasks.iter().map(task_context).collect::<Vec<_>>();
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
    let host_ends = http::restore(store, &image.host_ends, saved, &contexts, streams)?;
    let contexts = contexts
        .into_iter()
        .map(|context| context.map(|context| context as Arc<dyn Any + Send + Sync>))
        .collect();
    instance
        .restore_suspended(&mut *store, &image, contexts, calls, host_ends)
        .map_err(|error| format!("{error:#}"))?;
    store.data_mut().durable_ctx_mut().image_invocations = saved
        .invocations
        .iter()
        .map(|invocation| (invocation.start, invocation.clone()))
        .collect();
    Ok(())
}

/// The context of a guest task of an image.
fn task_context(task: &GuestTaskImage) -> Option<Arc<GuestTaskContext>> {
    (!task.retry_scopes.is_empty()).then(|| {
        Arc::new(GuestTaskContext {
            scopes: Vec::new(),
            retry_scopes: retry_scopes(&task.retry_scopes),
        })
    })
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

/// Gives the invocation that the loop just began the state that the restored image holds for it, and
/// tells how its export returned before the image. Does nothing for an invocation that began after
/// the image.
pub(crate) fn continue_invocation<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
) -> Result<InvocationReturn, String> {
    let entry = ctx.state.invocations.loop_entry_mut();
    let Some(saved) = entry
        .start_index
        .and_then(|start| ctx.image_invocations.remove(&start))
    else {
        return Ok(InvocationReturn::Running);
    };
    entry
        .import_ordinals
        .restore(saved.start, &saved.import_ordinals);
    entry.retry_point = saved.retry_point;
    entry.streaming_result_fuel = match saved.returned {
        InvocationReturn::Streaming { consumed_fuel, .. } => Some(consumed_fuel),
        InvocationReturn::Running | InvocationReturn::Recorded(_) => None,
    };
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
    if let Some(delivery) = entry.cancel_delivery()
        && let Some(slot) = ctx.image_cancel_deliveries.remove(&saved.start)
    {
        slot.send_replace(Some(delivery.clone()));
    }
    let context = &mut entry.invocation_context;
    let mut held = Vec::with_capacity(saved.spans.len());
    for chain in saved.spans {
        held.push(restore_chain(context, chain)?.span_id().clone());
    }
    context.retain_spans(|span| held.contains(span));
    context.get(&saved.current_span_id)?;
    entry.current_span_id = saved.current_span_id;
    Ok(saved.returned)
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
        start,
        before_cut_off,
        id,
        function,
        again,
    } = recorded;
    // The call keeps the identity that it reserved and the authority that it had when the guest
    // made it.
    let before = move |mut store: StoreContextMut<'_, Ctx>| {
        let ctx = store.data_mut().durable_ctx_mut();
        ctx.attribution
            .mark_next_import_before_cut_off(before_cut_off);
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
        (CallAgain::SendRequest(request), []) => {
            Ok(call.reissue_concurrent(store, before, move |accessor| {
                Box::pin(async move {
                    let accessor = accessor.with_getter::<DurableP3<Ctx>>(durable_p3_view::<Ctx>);
                    Ok((http::send_again(&accessor, start, *request).await?,))
                })
            }))
        }
        (CallAgain::ReceiveMessage, &[connection]) => {
            Ok(call.reissue_concurrent(store, before, move |accessor| {
                Box::pin(async move {
                    let accessor =
                        accessor.with_getter::<Durable<Ctx>>(|ctx| ctx.durable_ctx_mut());
                    let connection = Resource::<WebSocketConnectionEntry>::new_borrow(connection);
                    let result = <Durable<Ctx> as HostWebsocketConnectionWithStore<Ctx>>::receive(
                        &accessor, connection,
                    )
                    .await
                    .map_err(wasmtime::Error::from_anyhow)?;
                    Ok((result,))
                })
            }))
        }
        (CallAgain::ReceiveMessageWithTimeout(timeout_ms), &[connection]) => {
            Ok(call.reissue_concurrent(store, before, move |accessor| {
                Box::pin(async move {
                    let accessor =
                        accessor.with_getter::<Durable<Ctx>>(|ctx| ctx.durable_ctx_mut());
                    let connection = Resource::<WebSocketConnectionEntry>::new_borrow(connection);
                    let result =
                        <Durable<Ctx> as HostWebsocketConnectionWithStore<Ctx>>::receive_with_timeout(
                            &accessor, connection, timeout_ms,
                        )
                        .await
                        .map_err(wasmtime::Error::from_anyhow)?;
                    Ok((result,))
                })
            }))
        }
        (CallAgain::Database(operation), &[resource]) => {
            operation.reissue(store, call, before, resource)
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
            HostEndImage, StreamEndImage, StreamImage, StreamReadImage, StreamWriteImage,
            TaskImage, WaitableSetImage,
        };
        let end = |end: &super::codec::StreamEnd| StreamEndImage {
            handle: end.handle,
            set: end.set,
        };
        let ty = |ty: TransmitType| match ty {
            TransmitType::Stream(ty) => wasmtime::snapshot::TransmitType::Stream(ty),
            TransmitType::Future(ty) => wasmtime::snapshot::TransmitType::Future(ty),
        };
        let read = |read: &StreamRead| StreamReadImage {
            task: read.task,
            options: read.options,
            address: read.address,
            count: read.count,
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
                        returned: task.returned,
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
                    ty: ty(stream.ty),
                    write: end(&stream.write),
                    read: end(&stream.read),
                    pending_read: stream.pending_read.as_ref().map(read),
                })
                .collect(),
            host_ends: guest
                .host_ends
                .iter()
                .map(|host| HostEndImage {
                    instance: host.instance,
                    ty: ty(host.ty),
                    end: end(&host.end),
                    state: match &host.state {
                        HostEndState::Readable { pending } => {
                            wasmtime::snapshot::HostEndState::Readable {
                                pending: pending.as_ref().map(read),
                            }
                        }
                        HostEndState::Writable { pending } => {
                            wasmtime::snapshot::HostEndState::Writable {
                                pending: pending.as_ref().map(|write| StreamWriteImage {
                                    options: write.options,
                                    address: write.address,
                                    count: write.count,
                                }),
                            }
                        }
                        HostEndState::ReadableDone => {
                            wasmtime::snapshot::HostEndState::ReadableDone
                        }
                        HostEndState::WritableDone => {
                            wasmtime::snapshot::HostEndState::WritableDone
                        }
                    },
                })
                .collect(),
        })
    }
}

/// A bound of the bytes that a capture allocates for one entry of Wasmtime's table of tasks,
/// waitable sets, host calls and ends of streams and futures: its record, what the embedder gets with
/// it, and the lists and maps with which Wasmtime finds them. The lists grow by pushes. A call lends
/// fewer than 16 handles: only `derive-scope` takes a list of borrows, and [`copy_bound`] declines
/// while one runs.
pub(super) const SUSPENDED_ENTRY_BYTES: usize = 2
    * (size_of::<TaskImage>()
        + size_of::<WaitableSetImage>()
        + size_of::<CallImage>()
        + 16 * size_of::<LendImage>()
        + size_of::<StreamImage>()
        + size_of::<HostEndImage>()
        + 32 * size_of::<u64>());

/// The bytes that the captured guest tasks hold beside the image.
pub(super) fn suspended_bytes(guest: &SuspendedImage, locals: &SuspendedLocals) -> usize {
    let lends: usize = guest.calls.iter().map(|call| vec_bytes(&call.lends)).sum();
    vec_bytes(&guest.tasks)
        + vec_bytes(&guest.sets)
        + vec_bytes(&guest.calls)
        + lends
        + vec_bytes(&guest.streams)
        + vec_bytes(&guest.host_ends)
        + vec_bytes(&locals.contexts)
        + vec_bytes(&locals.activities)
        + vec_bytes(&locals.host_ends)
        + vec_bytes(&locals.host_pairs)
}

/// A bound of the bytes that [`add_to_image`] takes for the image of the captured guest tasks, and
/// to find and check the open entries, which are among `entries` entries.
pub(crate) fn task_image_bound(
    guest: &SuspendedImage,
    locals: &SuspendedLocals,
    entries: usize,
) -> Result<usize, Decline> {
    // An entry is in one of the two lists of open entries. [`CallTrees::find`] has it in one set or
    // map, and [`open_entries::check`] in one map, or in two sets for an invocation.
    let mut bytes = set_bound::<OplogIndex>(entries)
        + set_bound::<(OplogIndex, &HostFunctionName)>(entries)
        + set_bound::<(OplogIndex, InvocationId)>(entries)
        + guest.calls.len() * (size_of::<Option<(DurableInvocationId, bool)>>() * 4)
        + guest.sets.len() * size_of::<WaitableSet>()
        + guest.calls.len() * size_of::<HostCallImage>()
        + guest.streams.len() * size_of::<GuestStream>()
        + guest.host_ends.len() * size_of::<HostEndRecord>();
    for task in &guest.tasks {
        bytes += size_of::<GuestTaskImage>() + size_of_val(&task.context);
    }
    for call in &guest.calls {
        bytes += call.lends.len() * size_of::<LentHandle>();
    }
    for context in locals.contexts.iter().flatten() {
        if let Some(context) = context.downcast_ref::<GuestTaskContext>() {
            bytes += retry_scopes_bound(&context.retry_scopes)?;
        }
    }
    Ok(bytes)
}

fn retry_scopes_bound(scopes: &[RetryPolicyScope]) -> Result<usize, Decline> {
    let mut bytes = 0;
    for scope in scopes {
        bytes += size_of::<RetryScopeImage>()
            + policy_bytes(&scope.policy).map_err(|error| Decline(error.to_string()))?;
    }
    Ok(bytes)
}

/// A bound of the bytes that [`invocation_image`] takes for `entry`.
fn invocation_bound(entry: &InvocationExecutionState) -> Result<usize, Decline> {
    let context = &entry.invocation_context;
    let spans: usize = context
        .spans
        .values()
        .map(|span| size_of::<SpanChainRecord>() + chain_bound(context, span))
        .sum();
    // The tool attempt ordinals are in a map before they are in the list, and both lists grow by
    // pushes.
    let ordinals =
        entry.import_ordinals.anchor_count() + 4 * entry.tool_invocation_attempt_ordinals.len();
    Ok(2 * ordinals * size_of::<(OplogIndex, u64)>()
        + retry_scopes_bound(&entry.trap_retry_scopes)?
        + spans)
}

/// A bound of the memory of a `BTreeSet` or a list of `len` elements. A node of a set has room for
/// 11 elements, and each node except the root has at least five.
fn set_bound<K>(len: usize) -> usize {
    4 * len * size_of::<K>().max(size_of::<u64>()) + 256
}

/// A bound of the bytes that an image copies of the state of the invocations in flight and of the
/// host's ends of `ctx`, found without a copy of that state. The unread stream data is not in it.
pub(crate) fn copy_bound<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
) -> Result<usize, Decline> {
    if Arc::strong_count(&ctx.state.scope_derivations) > 1 {
        crate::metrics::workers::record_runtime_image_postponed(
            &HostFunctionName::GolemPermissionsDeriveScopeDecision,
        );
        return Err(Decline("a call of derive-scope is in flight".to_string()));
    }
    let mut bytes = set_bound::<OplogIndex>(ctx.state.dropped_call_events.copied_calls())
        + set_bound::<OplogIndex>(ctx.state.database_operations.len())
        + set_bound::<DurableInvocationId>(ctx.state.altered_statements.len())
        + ctx.state.host_ends.copy_bound(ctx)?;
    for (_, entry) in ctx.state.invocations.entries() {
        if entry.in_flight() {
            // The list of the invocations and the map of their starts grow by pushes.
            bytes += 4 * (size_of::<InvocationImage>() + size_of::<(InvocationKey, OplogIndex)>())
                + invocation_bound(entry)?;
        }
    }
    Ok(bytes)
}

/// The invocations in flight at a capture.
#[derive(Default)]
pub(crate) struct InFlight {
    /// Their state, in the order they started.
    invocations: Vec<InvocationImage>,
    starts: HashMap<InvocationKey, OplogIndex>,
    /// How many of them have not returned.
    running: usize,
    /// The streams in the results of those that returned, by the `AgentInvocationStarted`.
    outputs: Vec<(OplogIndex, InvocationId, Arc<OpenOutput>)>,
    /// The HTTP tasks in the Store.
    http_tasks: usize,
    /// The `Start` of each call that the guest dropped and that the agent has yet to cancel.
    dropped_calls: BTreeSet<OplogIndex>,
    /// The calls that the guest dropped and that nothing will end.
    left_incomplete: LeftIncomplete,
    /// The `Start` of each running database operation that an image can hold.
    database_operations: BTreeSet<OplogIndex>,
    /// The stream data that the guest has not read, which the image copies.
    unread_bytes: usize,
}

impl InFlight {
    /// Reads the invocations in flight in the Store of `ctx`, whose event loop does not run.
    /// Declines when one of them has state that an image does not hold.
    pub(crate) fn of<Ctx: WorkerCtx>(ctx: &mut DurableWorkerCtx<Ctx>) -> Result<InFlight, Decline> {
        if ctx.state.dropped_call_events.has_dropped_input() {
            return Err(Decline(
                "the source of a dropped durable stream is not cancelled yet".to_string(),
            ));
        }
        if ctx.state.dropped_call_events.has_unsettled_custom_begin() {
            return Err(Decline(
                "the entries of a dropped custom durable invocation are not recorded".to_string(),
            ));
        }
        let mut in_flight = InFlight {
            http_tasks: ctx.state.host_ends.live_tasks(),
            dropped_calls: ctx.state.dropped_call_events.dropped_calls(),
            left_incomplete: ctx.state.dropped_call_events.left_incomplete().clone(),
            database_operations: ctx.state.database_operations.all(),
            unread_bytes: ctx.state.host_ends.unread_bytes(),
            ..Default::default()
        };
        for (key, entry) in ctx.state.invocations.entries() {
            if !entry.in_flight() {
                continue;
            }
            let returned = return_of(key, entry)?;
            let image = invocation_image(entry, returned)?;
            if let InvocationReturn::Streaming { invocation, .. } = returned {
                let outputs = entry.streams().result_outputs().map_err(|reason| {
                    Decline(format!("the invocation at {} {reason}", image.start))
                })?;
                in_flight.outputs.extend(
                    outputs
                        .into_iter()
                        .map(|output| (image.start, invocation, output)),
                );
            }
            in_flight.running += usize::from(
                !entry.result_recorded_at_return && returned == InvocationReturn::Running,
            );
            in_flight.starts.insert(*key, image.start);
            in_flight.invocations.push(image);
        }
        in_flight
            .invocations
            .sort_unstable_by_key(|invocation| invocation.start);
        Ok(in_flight)
    }

    /// The futures that the executor has in the Store for these invocations: the task that
    /// drives each export call until its return, and the HTTP tasks and database operations that an
    /// image can hold.
    pub(crate) fn host_futures(&self) -> usize {
        self.running + self.http_tasks + self.database_operations.len()
    }

    pub(crate) fn unread_bytes(&self) -> usize {
        self.unread_bytes
    }

    /// The `AgentInvocationStarted` of the invocation `key`, which orders its guest task.
    pub(crate) fn start(&self, key: Option<InvocationKey>) -> Option<OplogIndex> {
        self.starts.get(&key?).copied()
    }

    pub(crate) fn first_start(&self) -> Option<OplogIndex> {
        self.invocations.first().map(|invocation| invocation.start)
    }

    /// Records the streams in the results of the invocations that returned. The guest does not
    /// run meanwhile, so nothing is written to them.
    pub(crate) async fn stream_outputs(&self) -> Result<Vec<StreamOutputImage>, Decline> {
        let mut images = Vec::with_capacity(self.outputs.len());
        for (start, invocation, output) in &self.outputs {
            images.push(output.record(*invocation, *start).await?);
        }
        Ok(images)
    }
}

/// How the export of the invocation `key` returned. The entry of a recorded result is not known
/// here.
fn return_of(
    key: &InvocationKey,
    entry: &InvocationExecutionState,
) -> Result<InvocationReturn, Decline> {
    match (entry.streaming_result_fuel, key.invocation_id()) {
        (Some(consumed_fuel), Some(invocation)) => Ok(InvocationReturn::Streaming {
            invocation,
            consumed_fuel,
        }),
        (Some(_), None) => Err(Decline(
            "work without an invocation ID returned a stream".to_string(),
        )),
        (None, _) => Ok(InvocationReturn::Running),
    }
}

fn invocation_image(
    entry: &InvocationExecutionState,
    returned: InvocationReturn,
) -> Result<InvocationImage, Decline> {
    let streaming = matches!(returned, InvocationReturn::Streaming { .. });
    let start = entry
        .start_index
        .filter(|index| *index != OplogIndex::NONE)
        .ok_or_else(|| Decline("an invocation in flight has no recorded start".to_string()))?;
    let decline = |reason: &str| Err(Decline(format!("the invocation at {start} {reason}")));
    if entry.authority.final_outcome_reached() && !entry.result_recorded_at_return && !streaming {
        return decline("returned and its result is not recorded yet");
    }
    if !streaming && !entry.streams().is_empty() {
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
        // A recorded result is set from the entries of the oplog.
        returned,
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
/// `outputs` are the streams that [`InFlight::stream_outputs`] recorded.
pub(crate) fn add_to_image<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    pending: &mut PendingImage,
    mut in_flight: InFlight,
    outputs: Vec<StreamOutputImage>,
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
    for (invocation, task) in in_flight.invocations.iter_mut().zip(&guest.tasks) {
        let Some(OplogEntry::AgentInvocationStarted {
            wallet_pin,
            invocation_id,
            ..
        }) = entries.get(&invocation.start)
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
            .and_then(|(_, entry)| entry.authority.admitted_scope_card())
            .map(|card| card.scope_card_id);
        // Replay installs the scope card of the start again.
        if bound != wallet_pin.scope_card_id {
            return Err(Decline(format!(
                "the invocation at {} lost its scope card",
                invocation.start
            )));
        }
        if let Some(terminal) = find_result(entries, *invocation_id) {
            invocation.returned = InvocationReturn::Recorded(terminal);
        }
        if task.returned != (invocation.returned != InvocationReturn::Running) {
            return Err(Decline(format!(
                "the invocation at {} returned and its result is not in the replayed entries",
                invocation.start
            )));
        }
    }
    let (ids, before_cut_off): (Vec<_>, Vec<_>) = locals
        .activities
        .iter()
        .map(|activity| {
            let activity = (*activity)?;
            Some((
                ctx.guest_imports.reserved_id(activity)?,
                ctx.attribution.import_made_before_cut_off(activity),
            ))
        })
        .collect::<Option<Vec<_>>>()
        .filter(|calls| calls.len() == guest.calls.len())
        .map(|calls| calls.into_iter().unzip())
        .ok_or_else(|| Decline("a host call in flight has no durable identity".to_string()))?;
    let ends = &ctx.state.host_ends;
    let http = http::record(
        ctx,
        &guest.host_ends,
        locals,
        entries,
        &in_flight
            .outputs
            .iter()
            .map(|(_, _, output)| output.clone())
            .collect::<Vec<_>>(),
        |key| in_flight.start(key),
        |start| in_flight.invocations.iter().any(|open| open.start == start),
    )?;
    let trees = CallTrees::find(
        entries,
        &ids,
        &http.feeding,
        |start| {
            ctx.state.active_custom_invocations.contains_key(&start)
                || in_flight.dropped_calls.contains(&start)
        },
        |start| in_flight.left_incomplete.contains(start),
    )
    .map_err(|postponed| {
        if let Some(function) = &postponed.by {
            crate::metrics::workers::record_runtime_image_postponed(function);
        }
        Decline(postponed.reason)
    })?;
    if let Some(start) = in_flight
        .database_operations
        .iter()
        .find(|start| !trees.roots.contains(start))
    {
        return Err(Decline(format!(
            "the database operation at {start} runs, and the guest does not wait for it"
        )));
    }
    let altered = ctx.state.altered_statements.all();
    if let Some((start, _)) = trees
        .roots
        .iter()
        .zip(&ids)
        .find(|(_, id)| altered.contains(id))
    {
        if let Some(OplogEntry::Start { function_name, .. }) = entries.get(start) {
            crate::metrics::workers::record_runtime_image_postponed(function_name);
        }
        return Err(Decline(format!(
            "the oplog does not keep the parameters of the database statement at {start}"
        )));
    }
    for start in &trees.roots {
        if let Some(OplogEntry::Start { function_name, .. }) = entries.get(start)
            && *function_name == HostFunctionName::P3HttpClientSend
            && !ends.can_send_again(*start)
        {
            crate::metrics::workers::record_runtime_image_postponed(function_name);
            return Err(Decline(format!(
                "the request body of the send at {start} is still being recorded"
            )));
        }
    }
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
            returned: task.returned,
            retry_scopes,
        });
    }
    let end = |end: &wasmtime::snapshot::StreamEndImage| StreamEnd {
        handle: end.handle,
        set: end.set,
    };
    let ty = |ty: wasmtime::snapshot::TransmitType| match ty {
        wasmtime::snapshot::TransmitType::Stream(ty) => TransmitType::Stream(ty),
        wasmtime::snapshot::TransmitType::Future(ty) => TransmitType::Future(ty),
    };
    let read = |read: &wasmtime::snapshot::StreamReadImage| StreamRead {
        task: read.task,
        options: read.options,
        address: read.address,
        count: read.count,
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
            .zip(before_cut_off)
            .map(|((call, start), before_cut_off)| HostCallImage {
                start,
                before_cut_off,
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
                ty: ty(stream.ty),
                write: end(&stream.write),
                read: end(&stream.read),
                pending_read: stream.pending_read.as_ref().map(read),
            })
            .collect(),
        host_ends: guest
            .host_ends
            .iter()
            .zip(http.parts)
            .map(|(host, part)| HostEndRecord {
                instance: host.instance,
                ty: ty(host.ty),
                end: end(&host.end),
                state: match &host.state {
                    wasmtime::snapshot::HostEndState::Readable { pending } => {
                        HostEndState::Readable {
                            pending: pending.as_ref().map(read),
                        }
                    }
                    wasmtime::snapshot::HostEndState::Writable { pending } => {
                        HostEndState::Writable {
                            pending: pending.as_ref().map(|write| StreamWrite {
                                options: write.options,
                                address: write.address,
                                count: write.count,
                            }),
                        }
                    }
                    wasmtime::snapshot::HostEndState::ReadableDone => HostEndState::ReadableDone,
                    wasmtime::snapshot::HostEndState::WritableDone => HostEndState::WritableDone,
                },
                host: part,
            })
            .collect(),
    };
    let mut invocations = in_flight
        .invocations
        .iter()
        .flat_map(|invocation| [Some(invocation.start), invocation.returned.terminal()])
        .flatten()
        .collect::<Vec<_>>();
    invocations.sort_unstable();
    let open_entries = RuntimeImageOpenEntries {
        invocations,
        calls: trees.entries,
    };
    // A body can outlive the invocation that opened it, and then no start could use the record.
    open_entries::check(&open_entries, entries).map_err(Decline)?;
    pending.image.open_entries = open_entries;
    pending.image.open_entries_through = entries
        .last_key_value()
        .map_or(OplogIndex::NONE, |(index, _)| *index);
    for end in &guest_tasks.host_ends {
        if let Some(HostPart::InputStream(position) | HostPart::InputOutcome(position)) = end.host
            && let HostEndState::Readable {
                pending: Some(read),
            } = &end.state
            && in_flight
                .invocations
                .get(read.task as usize)
                .map(|open| open.start)
                != Some(http.inputs[position as usize].invocation)
        {
            return Err(Decline(
                "an invocation waits for an item of the stream of another one".to_string(),
            ));
        }
    }
    // The image has them now, and the grant for writing it does not count them.
    pending.guest_tasks = SuspendedImage::default();
    pending.guest_locals = SuspendedLocals::default();
    let store = pending.image.store_mut();
    store.guest_tasks = guest_tasks;
    store.invocations = in_flight.invocations;
    store.bodies = http.bodies;
    store.transmissions = http.transmissions;
    store.inputs = http.inputs;
    store.outputs = outputs;
    store.tcp_streams = http.tcp_streams;
    Ok(())
}

/// The durable call of a host task that feeds a future or stream which the guest reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FeedingCall {
    /// The `Start` of the call.
    pub(crate) start: OplogIndex,
    /// The `Start` of its child whose item the guest has not received. The guest received the
    /// items of all other children, so replay needs none of them.
    pub(crate) undelivered: Option<OplogIndex>,
}

/// The entries of the host calls that the guest has not received yet.
#[derive(Debug, PartialEq, Eq)]
struct CallTrees {
    /// The `Start` of each call that a guest task waits for.
    roots: Vec<OplogIndex>,
    /// The entries of the calls and of the calls that they made, ascending. Of a feeding call,
    /// only the undelivered child is among them.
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
    /// Finds the calls `ids` and `feeding` in `entries`. Fails when one of `ids` cannot run again
    /// from an image, or when another durable call is open.
    ///
    /// The guest drops a custom durable invocation without a terminal when its body loses a race,
    /// and a crash leaves the calls of a body without one. Such a `Start` stays open for ever, and
    /// nothing continues it: the calls of a body end with its scope, and a body that runs again
    /// makes new ones. So a custom durable invocation that `is_held` does not name, and a call that
    /// it made, are not open here. The record does not name them, and a start from the image skips
    /// them, as it skips those of an earlier invocation. A terminal that comes after the record is
    /// skipped with its `Start`.
    ///
    /// The guest also drops a call of its own that loses a race. A receive of a websocket then stays
    /// without a terminal, live and in replay. It is not open here when `is_left` names it, which
    /// needs the drop itself: a `Start` whose call is only unknown is open. The receive runs in the
    /// guest's call, so no host work goes on after the drop. For any other function the drop does not
    /// say that, and its `Start` is open.
    ///
    /// `is_held` tells whether the guest still has the custom durable invocation at a `Start`, or
    /// the agent has yet to cancel the call there. It need not know a call whose host work still
    /// runs in the Store: that work is a future there, and the capture fails for each future that is
    /// neither a waiting call of the guest nor declared by [`InFlight::host_futures`].
    /// [`add_to_image`] compares the declared database operations with the calls found here. That says
    /// nothing of the recording and cleanup that the executor owns outside the Store, such as an
    /// accepted terminal, the effect prepared for one, or a delivery marker. Those rely on their own
    /// order in the oplog, or on a check of their own, as the queue of dropped calls has one for the
    /// begin of a custom durable invocation.
    fn find(
        entries: &BTreeMap<OplogIndex, OplogEntry>,
        ids: &[DurableInvocationId],
        feeding: &[FeedingCall],
        is_held: impl Fn(OplogIndex) -> bool,
        is_left: impl Fn(OplogIndex) -> bool,
    ) -> Result<CallTrees, Postponed> {
        for call in feeding {
            for start in [Some(call.start), call.undelivered].into_iter().flatten() {
                if !matches!(entries.get(&start), Some(OplogEntry::Start { .. })) {
                    return Err(format!(
                        "the call at {start} that feeds the guest is not in the replayed entries"
                    )
                    .into());
                }
            }
        }
        let mut roots = vec![None; ids.len()];
        let mut members = BTreeSet::new();
        // The calls outside the trees that have no terminal yet.
        let mut others = BTreeMap::new();
        // The custom durable invocations that ended or were dropped, and the calls that they made.
        let mut abandoned = BTreeSet::new();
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
                        Some(parent) if !reads_result_stream(function_name) => {
                            match feeding.iter().find(|call| call.start == *parent) {
                                Some(call) => call.undelivered == Some(*index),
                                None => members.contains(parent),
                            }
                        }
                        _ if feeding.iter().any(|call| call.start == *index) => true,
                        _ => {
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
                    } else if !is_held(*index)
                        && (is_custom_invocation_start(entry)
                            || parent_start_index
                                .or(*observational_owner)
                                .is_some_and(|owner| abandoned.contains(&owner)))
                    {
                        abandoned.insert(*index);
                    } else if !(ends_with_its_drop(function_name) && is_left(*index)) {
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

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

//! `wasm-rpc.invoke-and-await`: invokes a remote method and awaits its result as one async
//! subtask. The call's `End` records the result, so replay returns it without contacting the
//! target. The guest can run several such calls at once; each completes on its own.
//!
//! A dispatched durable call's drop commits `Cancelled` with its outbound cancellation intent.
//! The worker relays that intent independently of the Store and the invocation's settlement.

use super::{
    AwaitedRpc, CallResolution, CallerStreamsContext, CompletedReplay, DurableStreamingTaskParams,
    PreparedRpcInvocation, RpcCall, RpcCallKind, RpcCallOpening, RpcTask, WasmRpcEntry,
    admit_rpc_result_secret_holds, caller_durable_rpc_streams, claim_completed_preparation,
    deliver_rpc_result, invocation_metadata, invoke_and_await_response_to_wire, open_rpc_call,
    preparation_request, retry_after_backoff, rpc_input_root, rpc_output_root, rpc_span_finished,
    rpc_wait_target, spawn_invoke_and_await_task, spawn_streaming_invoke_and_await_task,
    suspendable,
};
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::concurrent::{
    Cancellable, CompletionDelivery, DurableCallSession, TeardownProbe,
};
use crate::durable_host::durable_session::{SessionValue, StreamSession, strip_streams};
use crate::durable_host::durable_stream::SessionError;
use crate::durable_host::with_import_access;
use crate::preview2::golem::agent::host::{InvocationResultWithMetadata, RpcError};
use crate::services::HasWorker;
use crate::services::rpc::RpcError as InternalRpcError;
use crate::worker::Worker;
use crate::workerctx::WorkerCtx;
use golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation;
use golem_common::model::agent::{AgentMode, InvocationFreshnessDisposition};
use golem_common::model::caller::Caller;
use golem_common::model::card::ScopeCard;
use golem_common::model::durable_stream::StreamInvocationId;
use golem_common::model::invocation_context::SpanId;
use golem_common::model::oplog::HostResponseGolemRpcInvokeAndAwait;
use golem_common::model::oplog::host_functions::GolemRpcWasmRpcInvokeAndAwaitResult;
use golem_common::model::oplog::payload::denied;
use golem_common::model::oplog::payload::types::RecordedRpcResult;
use golem_common::model::oplog::types::SerializableRpcError;
use golem_common::model::oplog::{
    AwaitedRpcBinding, AwaitedRpcProof, AwaitedRpcSource, HostRequest, OplogEntry,
};
use golem_common::model::{
    AgentFingerprint, InvocationRequestKey, OplogIndex, OwnedAgentId, OwnedInvocationId, ShardId,
    StoredAgentInvocationPayload,
};
use golem_common::schema::schema_value::SchemaValue;
use golem_schema::schema::wit::PermissionCardHandleRep;
use golem_schema::schema::wit::wire as core_wire;
use golem_service_base::model::auth::AuthCtx;
use std::sync::Arc;
use wasmtime::component::{Accessor, HasSelf, Resource};

type InvokeAndAwaitCall = DurableCallSession<GolemRpcWasmRpcInvokeAndAwaitResult, Cancellable>;

pub async fn invoke_and_await<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    this: Resource<WasmRpcEntry>,
    method_name: String,
    input: core_wire::SchemaValueTree,
    scope_card: Option<Resource<PermissionCardHandleRep>>,
) -> anyhow::Result<Result<InvocationResultWithMetadata, RpcError>> {
    match open_rpc_call::<_, _, GolemRpcWasmRpcInvokeAndAwaitResult>(
        accessor,
        &this,
        RpcCallKind::Awaited,
        method_name,
        input,
        scope_card,
    )
    .await?
    {
        RpcCallOpening::Rejected(error) => Ok(Err(error)),
        RpcCallOpening::Denied {
            handle,
            span_id,
            denial,
        } => {
            let outcome = complete_denied(accessor, handle, span_id, denial).await?;
            deliver(accessor, outcome, None).await
        }
        RpcCallOpening::Open { handle, call } => {
            let call_start = handle.is_persisted().then(|| handle.start_index());
            let outcome = resolve(accessor, handle, call).await?;
            deliver(accessor, outcome, call_start).await
        }
    }
}

/// The recorded result of a call and what its delivery to the guest needs.
struct CallOutcome {
    result: Result<SchemaValue, SerializableRpcError>,
    delivery: CompletionDelivery,
    /// The ID of the target's invocation, once the call reached a target.
    final_id: Option<OwnedInvocationId>,
    span_id: SpanId,
}

/// Records the live denial as the call's result.
async fn complete_denied<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    handle: InvokeAndAwaitCall,
    span_id: SpanId,
    denial: String,
) -> anyhow::Result<CallOutcome> {
    let response = denied::rpc::invoke_and_await(&(), &denial);
    let finished =
        rpc_span_finished::<()>(&span_id, &Err(InternalRpcError::Denied { details: denial }));
    let (response, delivery) = handle
        .complete_access_deferred_with_span(accessor, accessor.getter(), response, finished)
        .await?;
    Ok(CallOutcome {
        result: resolve_result(None, response.result).await?,
        delivery,
        final_id: None,
        span_id,
    })
}

/// Replays the recorded result of a completed call, or runs the call now.
async fn resolve<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    mut handle: InvokeAndAwaitCall,
    call: RpcCall,
) -> anyhow::Result<CallOutcome> {
    let (scope_card, streaming_origin) = call.lending(accessor, &mut handle).await?;
    let mut bound =
        bind_recorded_input(accessor, &mut handle, &call, streaming_origin.as_ref()).await?;
    let outcome = resolve_bound(
        accessor,
        handle,
        call,
        scope_card,
        streaming_origin,
        &mut bound,
    )
    .await;
    // Only a drop of the call during the wait withdraws its inputs, not a failure of the wait.
    disarm(&mut bound);
    outcome
}

async fn resolve_bound<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    handle: InvokeAndAwaitCall,
    call: RpcCall,
    scope_card: Option<ScopeCard>,
    streaming_origin: Option<StreamInvocationId>,
    bound: &mut Option<BoundInput>,
) -> anyhow::Result<CallOutcome> {
    match call.replay_deferred(accessor, handle).await? {
        CallResolution::Recorded((response, delivery, completed)) => {
            disarm(bound);
            replay_completed(
                accessor,
                call,
                completed,
                streaming_origin,
                bound.is_some(),
                response,
                delivery,
            )
            .await
        }
        CallResolution::Live(handle) => {
            invoke_live(accessor, handle, call, scope_card, streaming_origin, bound).await
        }
    }
}

/// The input streams that a call bound before its dispatch.
struct BoundInput {
    /// Taken by the dispatch, if the call goes live.
    value: Option<SessionValue>,
    /// Withdraws the inputs when the guest drops the call, until the dispatch does.
    withdrawal: PendingWithdrawal,
}

fn disarm(bound: &mut Option<BoundInput>) {
    if let Some(bound) = bound {
        bound.withdrawal.disarm();
    }
}

/// Binds the input streams of a replaying call again, if the recorded run bound all of them.
///
/// The guest writes an input between its other host calls, and a write ends only when the input
/// takes the item. The history after the call's `Start` can therefore hold completions that the
/// guest consumes only after such a write. Unless the delivery of the result is recorded too, the
/// wait for the call's recorded result does not end before the replay passes them, so the inputs
/// must take items during that wait.
///
/// Until every input has its mapping, no input took an item, so a call without them binds its
/// inputs after the wait. The result keeps no session: what follows the wait opens its own, with
/// the authority of that point.
async fn bind_recorded_input<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    handle: &mut InvokeAndAwaitCall,
    call: &RpcCall,
    streaming_origin: Option<&StreamInvocationId>,
) -> anyhow::Result<Option<BoundInput>> {
    let Some(origin) = streaming_origin.filter(|_| !handle.is_live()) else {
        return Ok(None);
    };
    let Some(fingerprint) = call
        .recorded_fingerprint(accessor, handle)
        .await
        .map_err(|error| handle.trap(error))?
    else {
        return Ok(None);
    };
    let auth_ctx = with_import_access(accessor, |mut access| access.get().agent_auth_ctx());
    let streams = open_streams_at(
        accessor,
        call.remote_agent_id(),
        &call.final_id(fingerprint),
        fingerprint,
        origin.clone(),
        auth_ctx,
    )
    .await
    .map_err(|error| handle.trap(error))?;
    let prepared = call.prepared();
    if !streams
        .has_recorded_agent_input(
            &prepared.input_value,
            &prepared.remote_agent_type.schema,
            &rpc_input_root(prepared),
        )
        .await
        .map_err(|error| handle.trap(error.into_trap()))?
    {
        return Ok(None);
    }
    // A call that recorded its result no longer withdrew its inputs when the guest dropped it.
    let replay_state = with_import_access(accessor, |mut access| {
        access.get().state.replay_state.clone()
    });
    let completed = matches!(
        replay_state
            .visible_terminal_entry(handle.start_index())
            .await
            .map_err(|error| handle.trap(error))?,
        Some(OplogEntry::End { .. })
    );
    let mut withdrawal =
        PendingWithdrawal::of_inputs(accessor, handle.teardown_probe(), streams.clone());
    if completed {
        withdrawal.disarm();
    }
    match materialize_input(accessor, &streams, prepared).await {
        Ok(value) => Ok(Some(BoundInput {
            value: Some(value),
            withdrawal,
        })),
        Err(error) => {
            withdrawal.disarm();
            Err(handle.trap(error))
        }
    }
}

/// The outcome of a completed call. Live, every call that was not denied bound and pumped its
/// input streams before its result was recorded, whether that result is a value or an error, so
/// the replay binds them again, unless they are `bound` already.
async fn replay_completed<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    call: RpcCall,
    completed: CompletedReplay,
    streaming_origin: Option<StreamInvocationId>,
    bound: bool,
    response: HostResponseGolemRpcInvokeAndAwait,
    delivery: CompletionDelivery,
) -> anyhow::Result<CallOutcome> {
    let denied = completed.is_denied();
    let fingerprint = completed.claim_preparation(accessor).await?;
    let final_id = fingerprint.map(|fingerprint| call.final_id(fingerprint));
    let mut streams = None;
    if call.prepared().is_streaming()
        && !denied
        && let (Some(final_id), Some(fingerprint)) = (&final_id, fingerprint)
    {
        let auth_ctx = with_import_access(accessor, |mut access| access.get().agent_auth_ctx());
        let origin = streaming_origin.ok_or_else(|| call.missing_streaming_origin())?;
        let opened = open_streams_at(
            accessor,
            call.remote_agent_id(),
            final_id,
            fingerprint,
            origin,
            auth_ctx,
        )
        .await?;
        if !bound {
            materialize_input(accessor, &opened, call.prepared()).await?;
        }
        streams = Some(opened);
    }
    Ok(CallOutcome {
        result: resolve_result(streams.as_ref(), response.result).await?,
        delivery,
        final_id,
        span_id: call.span_id().clone(),
    })
}

/// Runs the call now: prepares an ephemeral target, dispatches the invocation, awaits its result
/// and records it.
async fn invoke_live<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    mut handle: InvokeAndAwaitCall,
    call: RpcCall,
    scope_card: Option<ScopeCard>,
    streaming_origin: Option<StreamInvocationId>,
    bound: &mut Option<BoundInput>,
) -> anyhow::Result<CallOutcome> {
    let worker = with_import_access(accessor, |mut access| access.get().public_state.worker());
    let status = worker
        .get_repaired_status()
        .await
        .map_err(|error| handle.trap(error))?;
    let existing = match status.awaited_rpc.bindings.get(&handle.start_index()) {
        Some(bound) => Some((
            bound.index,
            Box::new(
                status
                    .awaited_rpc
                    .binding(handle.start_index())
                    .cloned()
                    .ok_or_else(|| {
                        handle.trap(anyhow::anyhow!(
                            "awaited RPC binding is missing from the status"
                        ))
                    })?,
            ),
        )),
        None => None,
    };
    drop(status);
    let request: HostRequest = handle
        .recorded_request_access(accessor, accessor.getter())
        .await
        .map_err(|error| handle.trap(error))?
        .into();
    let request_digest = AwaitedRpcBinding::request_digest(&request)
        .map_err(|error| handle.trap(anyhow::anyhow!(error)))?;
    if let Some((_, binding)) = &existing
        && (binding.source.owner != *worker.owned_agent_id()
            || binding.source.fingerprint != worker.get_initial_worker_metadata().fingerprint
            || binding.source.start_index != handle.start_index()
            || binding.source_request_digest != request_digest
            || binding.target != *call.remote_agent_id()
            || binding.request_key
                != InvocationRequestKey::Internal(call.idempotency_key().clone())
            || binding.method_name != call.prepared().method_name
            || binding.logical_streaming_origin != streaming_origin)
    {
        return Err(handle.trap(anyhow::anyhow!(
            "awaited RPC repair differs from its committed binding"
        )));
    }
    // A committed binding takes precedence over preparation, which may otherwise create an
    // ephemeral target. Repair must never replace that exact incarnation.
    let fingerprint = match &existing {
        Some((_, binding)) => {
            if call.prepared().is_ephemeral() {
                let prepared = claim_completed_preparation(
                    accessor,
                    handle.host_internal_owner(),
                    preparation_request(
                        handle.start_index(),
                        call.prepared(),
                        call.remote_agent_id(),
                        call.idempotency_key(),
                    ),
                )
                .await
                .map_err(|error| handle.trap(error))?;
                if !matches!(prepared.result, Ok(fingerprint) if fingerprint == binding.target_fingerprint)
                {
                    return Err(handle.trap(anyhow::anyhow!(
                        "awaited RPC binding differs from its recorded preparation"
                    )));
                }
            }
            Ok(binding.target_fingerprint)
        }
        None => call.target_fingerprint(accessor, &mut handle).await?,
    };
    let (result, final_id, streams) = match fingerprint {
        Ok(fingerprint) => {
            let final_id = call.final_id(fingerprint);
            let (result, streams) = dispatch(
                accessor,
                &mut handle,
                &call,
                fingerprint,
                &final_id,
                scope_card,
                streaming_origin,
                bound,
                existing,
                request,
                request_digest,
            )
            .await?;
            (result, Some(final_id), streams)
        }
        Err(error) => (Err(error), None, None),
    };
    let finished = rpc_span_finished(call.span_id(), &result);
    let result = result.map_err(SerializableRpcError::from);
    let recorded = match &streams {
        Some(streams) => streams
            .record_rpc_result(result)
            .await
            .map_err(|error| handle.trap(error.into_trap()))?,
        None => result.map(strip_streams).into(),
    };
    let (response, delivery) = handle
        .complete_access_deferred_with_span(
            accessor,
            accessor.getter(),
            HostResponseGolemRpcInvokeAndAwait { result: recorded },
            finished,
        )
        .await?;
    Ok(CallOutcome {
        result: resolve_result(streams.as_ref(), response.result).await?,
        delivery,
        final_id,
        span_id: call.span_id().clone(),
    })
}

/// Dispatches the invocation from a background task and awaits its result, with the input
/// streams of a streaming call bound. Returns the result and the call's stream session.
#[allow(clippy::too_many_arguments)]
async fn dispatch<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    handle: &mut InvokeAndAwaitCall,
    call: &RpcCall,
    fingerprint: AgentFingerprint,
    final_id: &OwnedInvocationId,
    scope_card: Option<ScopeCard>,
    streaming_origin: Option<StreamInvocationId>,
    bound: &mut Option<BoundInput>,
    existing: Option<(OplogIndex, Box<AwaitedRpcBinding>)>,
    request: HostRequest,
    request_digest: [u8; 32],
) -> anyhow::Result<(Result<SchemaValue, InternalRpcError>, Option<StreamSession>)> {
    let auth_ctx = handle.agent_auth_ctx().clone();
    let streaming = streaming_task_params(
        accessor,
        handle,
        call,
        fingerprint,
        final_id,
        streaming_origin.clone(),
        bound,
        &auth_ctx,
    )
    .await?;

    let prepared = call.prepared();
    let (worker, source, caller, shard_service, source_mode) =
        with_import_access(accessor, |mut access| {
            let ctx = access.get();
            let worker = ctx.public_state.worker();
            let source = AwaitedRpcSource {
                owner: ctx.owned_agent_id().clone(),
                fingerprint: worker.get_initial_worker_metadata().fingerprint,
                start_index: handle.start_index(),
            };
            (
                worker,
                source,
                ctx.outgoing_caller(),
                ctx.state.shard_service.clone(),
                ctx.agent_mode(),
            )
        });
    let caller = caller.map_err(|error| handle.trap(error))?;
    // A repair sends the caller and scope card of the committed binding, and every retry of the
    // call carries the same ones.
    let (caller, scope_card) = match &existing {
        Some((_, binding)) => match &binding.payload {
            StoredAgentInvocationPayload::AgentMethod {
                caller, scope_card, ..
            } => (caller.clone(), scope_card.clone()),
            _ => {
                return Err(
                    handle.trap(anyhow::anyhow!("awaited RPC binding has no method payload"))
                );
            }
        },
        None => (caller, scope_card),
    };
    // Ephemeral sources have no retained durable authority. Their calls still use ordinary
    // authorization and exact-target pinning; a durable source never falls back to this path.
    let proof = if source_mode == AgentMode::Durable {
        let input = match &streaming {
            Some(params) => crate::grpc::capture_method_input(
                &golem_api_grpc::proto::golem::worker::InvocationStart {
                    input: Some(params.input.clone()),
                    durable_input_mappings: params.input_mappings.clone(),
                    ..Default::default()
                },
            )
            .map_err(|error| handle.trap(error))?,
            None => prepared
                .input_value
                .clone()
                .try_into()
                .map_err(|error: String| handle.trap(anyhow::anyhow!(error)))?,
        };
        let binding = Box::new(AwaitedRpcBinding {
            source: source.clone(),
            target: call.remote_agent_id().clone(),
            target_fingerprint: fingerprint,
            request_key: InvocationRequestKey::Internal(call.idempotency_key().clone()),
            method_name: prepared.method_name.clone(),
            payload: StoredAgentInvocationPayload::AgentMethod {
                input,
                allow_streams: streaming.is_some(),
                caller: caller.clone(),
                scope_card: scope_card.clone(),
            },
            source_request_digest: request_digest,
            logical_streaming_origin: streaming_origin,
        });
        if existing
            .as_ref()
            .is_some_and(|(_, recorded)| recorded != &binding)
        {
            return Err(handle.trap(anyhow::anyhow!(
                "awaited RPC dispatch differs from its committed binding"
            )));
        }
        // From here a drop goes through the state actor, which orders it after a queued binding.
        // The recorder reads the binding from the status, because the index is not known yet.
        handle.set_cancellation_recorder(worker.rpc_cancellation_recorder(None));
        let binding_index = worker
            .bind_awaited_rpc(binding.clone(), Box::new(request))
            .await
            .map_err(|error| handle.trap(error))?;
        shard_service
            .check_admission(&source.owner.agent_id)
            .map_err(|error| handle.trap(error))?;
        let assignment = shard_service
            .current_assignment()
            .map_err(|error| handle.trap(error))?;
        let shard = ShardId::from_agent_id(&source.owner.agent_id, assignment.number_of_shards);
        let source_epoch = *assignment
            .shard_epochs
            .get(&shard)
            .ok_or_else(|| handle.trap(anyhow::anyhow!("awaited RPC source lost its shard")))?;
        Some(AwaitedRpcProof {
            binding,
            binding_index,
            source_epoch,
        })
    } else {
        None
    };
    let remote_target =
        crate::worker::target::ResolvedTarget::existing(call.remote_agent_id().clone());
    let retry_properties = call.retry_properties();
    let spawn = |handle: &InvokeAndAwaitCall| {
        with_import_access(accessor, |mut access| {
            let ctx = access.get();
            // An ephemeral target wakes nobody, so its caller polls.
            let wake_target = (!prepared.is_ephemeral())
                .then(|| rpc_wait_target(ctx, final_id.clone(), auth_ctx.clone(), caller.clone()));
            match &streaming {
                Some(params) => spawn_streaming_invoke_and_await_task(
                    ctx,
                    remote_target.clone(),
                    call.idempotency_key().clone(),
                    prepared.method_name.clone(),
                    params.clone(),
                    prepared.env.clone(),
                    prepared.config.clone(),
                    None,
                    call.span_id(),
                    scope_card.clone(),
                    auth_ctx.clone(),
                    caller.clone(),
                    wake_target,
                    call.ancestors().clone(),
                    proof.clone(),
                ),
                None => spawn_invoke_and_await_task(
                    ctx,
                    &remote_target,
                    call.idempotency_key().clone(),
                    prepared.method_name.clone(),
                    prepared.input_value.clone(),
                    prepared.env.clone(),
                    prepared.config.clone(),
                    None,
                    Some(fingerprint),
                    retry_properties.clone(),
                    call.span_id(),
                    handle.trap_context().retry_from,
                    handle.start_index(),
                    InvocationFreshnessDisposition::MayExist,
                    scope_card.clone(),
                    auth_ctx.clone(),
                    caller.clone(),
                    wake_target,
                    call.ancestors().clone(),
                    proof.clone(),
                ),
            }
        })
    };

    let streams = streaming.as_ref().map(|params| params.streams.clone());
    let mut withdrawal = PendingWithdrawal::arm(
        accessor,
        handle,
        final_id.clone(),
        auth_ctx.clone(),
        streams.clone(),
        caller.clone(),
        proof.is_none(),
    );
    disarm(bound);
    if let Some(proof) = &proof {
        handle
            .set_cancellation_recorder(worker.rpc_cancellation_recorder(Some(proof.binding_index)));
    }
    let retry = if streaming.is_none() {
        TaskRetry::Transient
    } else {
        TaskRetry::AdmissionOnly
    };
    let result = await_task(accessor, handle, spawn, retry, retry_properties.clone()).await;
    withdrawal.disarm();
    let result = admit_rpc_result_secret_holds(accessor, result?)
        .await
        .map_err(|error| handle.trap(error))?;
    Ok((result, streams))
}

/// Opens the stream session of a call whose `Start` recorded a streaming origin and binds its
/// input streams, unless they are in `bound` already, for the task that dispatches it. A
/// streaming method without a recorded origin traps.
async fn streaming_task_params<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    handle: &mut InvokeAndAwaitCall,
    call: &RpcCall,
    fingerprint: AgentFingerprint,
    final_id: &OwnedInvocationId,
    streaming_origin: Option<StreamInvocationId>,
    bound: &mut Option<BoundInput>,
    auth_ctx: &AuthCtx,
) -> anyhow::Result<Option<DurableStreamingTaskParams>> {
    let origin = match streaming_origin {
        Some(origin) => origin,
        None if call.prepared().is_streaming() => {
            return Err(handle.trap(call.missing_streaming_origin()));
        }
        None => return Ok(None),
    };
    let streams = open_streams_at(
        accessor,
        call.remote_agent_id(),
        final_id,
        fingerprint,
        origin.clone(),
        auth_ctx.clone(),
    )
    .await
    .map_err(|error| handle.trap(error))?;
    let input = match bound.as_mut().and_then(|bound| bound.value.take()) {
        Some(input) => input,
        None => {
            // A replay withdraws the inputs that it finds mapped when the guest drops the call,
            // so the recorded run has to do it from the mapping on, not only from the dispatch.
            *bound = Some(BoundInput {
                value: None,
                withdrawal: PendingWithdrawal::of_inputs(
                    accessor,
                    handle.teardown_probe(),
                    streams.clone(),
                ),
            });
            materialize_input(accessor, &streams, call.prepared())
                .await
                .map_err(|error| handle.trap(error))?
        }
    };
    let attempt_id = streams
        .caller_attempt_id()
        .await
        .map_err(|error| handle.trap(error.into_trap()))?;
    Ok(Some(DurableStreamingTaskParams {
        streams,
        input_mappings: input.proto_mappings(),
        input: input.value,
        expected_callee_fingerprint: fingerprint,
        attempt_id: attempt_id.0,
        origin_invocation: origin_invocation_identity(origin),
        output_graph: Arc::new(call.prepared().remote_agent_type.schema.clone()),
        output_root: rpc_output_root(call.prepared()),
    }))
}

/// Which failures of an awaited call's task are sent again after a durable backoff.
enum TaskRetry {
    /// Every transient failure.
    Transient,
    /// Only a refusal that proves that the target accepted nothing: its full pending bound, or a
    /// reservation that its revert removed before the dispatch arrived.
    /// A streaming call has no other retry: its streams may be bound once the target accepted.
    AdmissionOnly,
}

/// Awaits the call's RPC task. The wait lets the agent suspend while the call is long, and an
/// interrupt of the agent traps the call. A hard failure of the task, after its in-task retries,
/// also traps: the `Start` stays incomplete for repair. A failure that `retry` covers, whose
/// backoff can be waited durably, sends the call again with its key.
async fn await_task<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    handle: &mut InvokeAndAwaitCall,
    spawn: impl Fn(&InvokeAndAwaitCall) -> RpcTask,
    retry: TaskRetry,
    retry_properties: golem_common::model::RetryProperties,
) -> anyhow::Result<Result<SchemaValue, InternalRpcError>> {
    loop {
        let mut task = spawn(handle);
        let awaited = AwaitedRpc::Task(task.revoker.clone());
        let result = match suspendable(accessor, awaited, &mut task).await {
            Ok(result) => result.map_err(|error| handle.trap(error))?,
            Err(interrupt) => {
                drop(task);
                return Err(handle.trap(interrupt));
            }
        };
        let covered = match retry {
            TaskRetry::Transient => true,
            TaskRetry::AdmissionOnly => {
                matches!(
                    result,
                    Err(InternalRpcError::PendingBoundFull { .. }
                        | InternalRpcError::ReservationLost { .. })
                )
            }
        };
        if !covered
            || !retry_after_backoff(accessor, handle, retry_properties.clone(), &result).await?
        {
            return Ok(result);
        }
    }
}

/// The value of a recorded result. A streaming call records a reference to the result journal
/// of its stream session, which holds the value with its stream bindings.
async fn resolve_result(
    streams: Option<&StreamSession>,
    result: RecordedRpcResult,
) -> anyhow::Result<Result<SchemaValue, SerializableRpcError>> {
    match streams {
        Some(streams) => streams
            .resolve_rpc_result(result)
            .await
            .map_err(SessionError::into_trap),
        None => result.into_inline().map_err(anyhow::Error::msg),
    }
}

/// Finishes the call's span and returns the recorded result to the guest.
async fn deliver<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    outcome: CallOutcome,
    call_start: Option<OplogIndex>,
) -> anyhow::Result<Result<InvocationResultWithMetadata, RpcError>> {
    let CallOutcome {
        result,
        delivery,
        final_id,
        span_id,
    } = outcome;
    deliver_rpc_result(accessor, delivery, Some(&span_id), |ctx| {
        Ok(
            match invoke_and_await_response_to_wire(result, ctx, call_start)? {
                Ok(result) => {
                    let final_id = final_id.ok_or_else(|| {
                        anyhow::anyhow!("a successful RPC result has no final invocation identity")
                    })?;
                    Ok(InvocationResultWithMetadata {
                        metadata: invocation_metadata(&final_id)?,
                        result,
                    })
                }
                Err(error) => Err(error),
            },
        )
    })
    .await
}

/// Opens the caller's stream session of a completed streaming call, whose `Start` recorded the
/// logical streaming origin.
async fn open_streams_at<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    remote_agent_id: &OwnedAgentId,
    final_id: &OwnedInvocationId,
    fingerprint: AgentFingerprint,
    origin: StreamInvocationId,
    auth_ctx: AuthCtx,
) -> anyhow::Result<StreamSession> {
    let context = with_import_access(accessor, |mut access| {
        CallerStreamsContext::capture(access.get())
    })?;
    let (streams, _) = caller_durable_rpc_streams(
        context,
        remote_agent_id,
        fingerprint,
        final_id.id(),
        origin,
        auth_ctx,
    )
    .await?;
    Ok(streams)
}

fn origin_invocation_identity(
    origin: StreamInvocationId,
) -> golem_api_grpc::proto::golem::worker::StreamInvocationIdentity {
    golem_api_grpc::proto::golem::worker::StreamInvocationIdentity {
        callee_environment_id: Some(origin.callee_environment_id.into()),
        callee: Some(origin.callee.into()),
        callee_fingerprint: Some(origin.callee_fingerprint.0.into()),
        idempotency_key: Some(origin.idempotency_key.into()),
    }
}

async fn materialize_input<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    streams: &StreamSession,
    prepared: &PreparedRpcInvocation,
) -> anyhow::Result<SessionValue> {
    let caller_revision =
        with_import_access(accessor, |mut access| access.get().component_revision());
    streams
        .materialize_agent_input(
            &prepared.input_value,
            &prepared.remote_agent_type.schema,
            &rpc_input_root(prepared),
            caller_revision,
        )
        .await
        .map_err(SessionError::into_trap)
}

/// Unbound input cleanup and ephemeral-source best effort. Neither owns a durable intent or
/// keeps the invocation drain waiting for a target reply.
struct PendingWithdrawal {
    armed: Option<Box<dyn FnOnce() + Send>>,
    teardown: TeardownProbe,
}

impl PendingWithdrawal {
    /// Withdraws only the input streams of `streams`.
    fn of_inputs<U: Send + 'static, Ctx: WorkerCtx>(
        accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
        teardown: TeardownProbe,
        streams: StreamSession,
    ) -> Self {
        let worker = with_import_access(accessor, |mut access| {
            Arc::downgrade(&access.get().public_state.worker())
        });
        Self {
            teardown,
            armed: Some(Box::new(move || {
                if let Some(worker) = worker.upgrade() {
                    withdraw_inputs(&worker, streams);
                }
            })),
        }
    }

    fn arm<U: Send + 'static, Ctx: WorkerCtx>(
        accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
        handle: &InvokeAndAwaitCall,
        invocation_id: OwnedInvocationId,
        auth_ctx: AuthCtx,
        streams: Option<StreamSession>,
        caller: Caller,
        cancel_invocation: bool,
    ) -> Self {
        let (worker, rpc) = with_import_access(accessor, |mut access| {
            let ctx = access.get();
            (Arc::downgrade(&ctx.public_state.worker()), ctx.rpc())
        });
        Self {
            teardown: handle.teardown_probe(),
            armed: Some(Box::new(move || {
                let Some(worker) = worker.upgrade() else {
                    return;
                };
                if let Some(streams) = streams {
                    withdraw_inputs(&worker, streams);
                }
                if cancel_invocation {
                    worker.spawn_rpc_cleanup(async move {
                        if let Err(error) = rpc.invocation_handle(&invocation_id, &caller, &Default::default(), InvocationHandleOperation::Cancel, &auth_ctx, &[]).await {
                            tracing::info!(%error, "Best-effort cancellation of a dropped RPC call failed");
                        }
                    });
                }
            })),
        }
    }

    fn disarm(&mut self) {
        self.armed = None;
    }
}

fn withdraw_inputs<Ctx: WorkerCtx>(worker: &Worker<Ctx>, streams: StreamSession) {
    worker.spawn_rpc_cleanup(async move {
        if let Err(error) = streams.cancel_unbound_rpc_inputs(&[]).await {
            tracing::info!(%error, "Best-effort cancellation of unbound RPC inputs failed");
        }
    });
}

impl Drop for PendingWithdrawal {
    fn drop(&mut self) {
        if !self.teardown.is_tearing_down()
            && let Some(send) = self.armed.take()
        {
            send();
        }
    }
}

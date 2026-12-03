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
//! Dropping the subtask records `Cancelled` and, once the call was dispatched or its replay armed
//! it, sends a cancel to the target's invocation: the target withdraws it if it has not started
//! yet, and records a cancel request otherwise.

use super::{
    AwaitedRpc, CallResolution, CallerStreamsContext, CompletedReplay, DurableStreamingTaskParams,
    PreparedRpcInvocation, RpcCall, RpcCallKind, RpcCallOpening, RpcTask, WasmRpcEntry,
    admit_rpc_result_secret_holds, caller_durable_rpc_streams, claim_completed_preparation,
    deliver_rpc_result, invocation_metadata, invoke_and_await_response_to_wire, open_rpc_call,
    preparation_request, retry_after_backoff, rpc_input_root, rpc_output_root, rpc_span_finished,
    rpc_wait_target, spawn_invoke_and_await_task, spawn_streaming_invoke_and_await_task,
    suspendable,
};
use crate::durable_host::concurrent::{
    Cancellable, CompletionDelivery, DurableCallSession, TeardownProbe,
};
use crate::durable_host::durable_session::{StreamSession, strip_streams};
use crate::durable_host::durable_stream::SessionError;
use crate::durable_host::replay_state::ReplayState;
use crate::durable_host::with_import_access;
use crate::durable_host::{DurableWorkerCtx, StoreReplayState};
use crate::preview2::golem::agent::host::{InvocationResultWithMetadata, RpcError};
use crate::services::HasWorker;
use crate::services::rpc::{Rpc, RpcError as InternalRpcError};
use crate::workerctx::WorkerCtx;
use golem_api_grpc::proto::golem::worker::{
    AwaitedRpcRelayRequest, awaited_rpc_relay_request, awaited_rpc_relay_response,
};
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
use golem_common::model::oplog::{AwaitedRpcBinding, AwaitedRpcProof, AwaitedRpcSource};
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
    match open_rpc_call::<_, _, GolemRpcWasmRpcInvokeAndAwaitResult, _>(
        accessor,
        &this,
        RpcCallKind::Awaited,
        method_name,
        input,
        scope_card,
        // A call that the recorded run dropped parks in its replay until the guest drops it
        // again, which can happen before the opening finishes.
        |handle, final_id| {
            let auth_ctx = with_import_access(accessor, |mut access| access.get().agent_auth_ctx());
            PendingWithdrawal::arm(accessor, handle, final_id, auth_ctx, None)
        },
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
        RpcCallOpening::Open {
            handle,
            call,
            replayed,
        } => {
            let call_start = handle.is_persisted().then(|| handle.start_index());
            let outcome = resolve(accessor, handle, call, replayed).await?;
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
    mut replayed_withdrawal: Option<PendingWithdrawal>,
) -> anyhow::Result<CallOutcome> {
    let (scope_card, streaming_origin) = call.lending(accessor, &mut handle).await?;
    let resolution = call.replay_deferred(accessor, handle).await?;
    if let Some(withdrawal) = &mut replayed_withdrawal {
        withdrawal.disarm();
    }
    match resolution {
        CallResolution::Recorded((response, delivery, completed)) => {
            replay_completed(
                accessor,
                call,
                completed,
                streaming_origin,
                response,
                delivery,
            )
            .await
        }
        CallResolution::Live(handle) => {
            invoke_live(accessor, handle, call, scope_card, streaming_origin).await
        }
    }
}

/// The outcome of a completed call. Live, every call that was not denied bound and pumped its
/// input streams before its result was recorded, whether that result is a value or an error, so
/// the replay binds them again.
async fn replay_completed<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    call: RpcCall,
    completed: CompletedReplay,
    streaming_origin: Option<StreamInvocationId>,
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
        materialize_input(accessor, &opened, call.prepared()).await?;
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
) -> anyhow::Result<CallOutcome> {
    let worker = with_import_access(accessor, |mut access| access.get().public_state.worker());
    let existing = worker
        .get_repaired_status()
        .await
        .map_err(|error| handle.trap(error))?
        .awaited_rpc
        .bindings
        .get(&handle.start_index())
        .cloned();
    let request = handle
        .recorded_request_access(accessor, accessor.getter())
        .await
        .map_err(|error| handle.trap(error))?;
    let request_digest = AwaitedRpcBinding::request_digest(&request.into())
        .map_err(|error| handle.trap(anyhow::anyhow!(error)))?;
    if let Some((_, binding)) = &existing {
        if binding.source.owner != *worker.owned_agent_id()
            || binding.source.fingerprint != worker.get_initial_worker_metadata().fingerprint
            || binding.source.start_index != handle.start_index()
            || binding.source_request_digest != request_digest
            || binding.target != *call.remote_agent_id()
            || binding.request_key != InvocationRequestKey::Internal(call.idempotency_key().clone())
            || binding.method_name != call.prepared().method_name
            || binding.logical_streaming_origin != streaming_origin
        {
            return Err(handle.trap(anyhow::anyhow!(
                "awaited RPC repair differs from its committed binding"
            )));
        }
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
                existing,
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
    existing: Option<(OplogIndex, Box<AwaitedRpcBinding>)>,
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
        &auth_ctx,
    )
    .await?;

    let prepared = call.prepared();
    let (worker, rpc, source, caller, shard_service, source_mode) =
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
                ctx.rpc(),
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
        let binding_index = worker
            .bind_awaited_rpc(binding)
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
        let proof = AwaitedRpcProof {
            source,
            binding_index,
            source_epoch,
        };
        let reserved = rpc
            .relay_awaited_rpc(AwaitedRpcRelayRequest {
                agent_id: Some(call.remote_agent_id().agent_id.into()),
                environment_id: Some(call.remote_agent_id().environment_id.into()),
                operation: Some(awaited_rpc_relay_request::Operation::Reserve(
                    proof.clone().into(),
                )),
            })
            .await
            .map_err(|error| handle.trap(anyhow::anyhow!(error)))?;
        if !matches!(reserved, awaited_rpc_relay_response::Result::Reserved(_)) {
            return Err(handle.trap(anyhow::anyhow!(
                "awaited RPC reservation returned no durable receipt"
            )));
        }
        Some(proof)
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
    )
    .map_err(|error| handle.trap(error))?;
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
/// input streams, for the task that dispatches it. A streaming method without a recorded origin
/// traps.
async fn streaming_task_params<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    handle: &mut InvokeAndAwaitCall,
    call: &RpcCall,
    fingerprint: AgentFingerprint,
    final_id: &OwnedInvocationId,
    streaming_origin: Option<StreamInvocationId>,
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
    let input = materialize_input(accessor, &streams, call.prepared())
        .await
        .map_err(|error| handle.trap(error))?;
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
    /// Only a target's full pending bound, which refused the call before it accepted anything.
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
                matches!(result, Err(InternalRpcError::PendingBoundFull { .. }))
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
) -> anyhow::Result<crate::durable_host::durable_session::SessionValue> {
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

/// Sends a cancel to the target's invocation when the guest drops the awaiting subtask before
/// the call's result arrived: the target withdraws a pending invocation and records a cancel
/// request for a started one, which its code may honour or ignore. The send is not recorded: the
/// dropped call's durable answer is its `Cancelled` entry.
///
/// A store task of the caller's invocation sends it. Its wait for the guest's drop is passive for
/// suspension, so the caller can still suspend while it awaits the call. The invocation settles
/// only after the target answered, and a crash before the answer leaves the invocation open. A
/// drop that replays therefore sends again once the Store is live, when the recorded history
/// leaves the invocation open. The wait for live is parked: when the replay goes live only at its
/// tail, it settles the invocation first, the send counts on agent-level work, and a second crash
/// before the target answered loses it; when the Store went live earlier, the send holds the
/// settlement. The target records one request however often it is asked.
struct PendingWithdrawal {
    armed: Option<ArmedWithdrawal>,
}

struct ArmedWithdrawal {
    dropped: tokio::sync::oneshot::Sender<DroppedCall>,
    replay: ReplayState,
    store_replay_state: StoreReplayState,
    /// The `AgentInvocationStarted` index of the caller's invocation.
    invocation_start: Option<OplogIndex>,
    teardown: TeardownProbe,
}

/// A drop of an armed call that sends the cancel.
struct DroppedCall {
    /// The drop replayed: the send waits until the Store is live.
    replayed: bool,
}

struct Withdrawal {
    rpc: Arc<dyn Rpc>,
    invocation_id: OwnedInvocationId,
    caller: Caller,
    auth_ctx: AuthCtx,
    streams: Option<StreamSession>,
}

impl Withdrawal {
    async fn send(self) {
        if let Some(streams) = &self.streams
            && let Err(error) = streams.cancel_unbound_rpc_inputs(&[]).await
        {
            tracing::info!(%error, "Best-effort cancellation of unbound RPC inputs failed");
        }
        if let Err(error) = self
            .rpc
            .invocation_handle(
                &self.invocation_id,
                &self.caller,
                &Default::default(),
                InvocationHandleOperation::Cancel,
                &self.auth_ctx,
            )
            .await
        {
            tracing::info!(%error, "Best-effort cancellation of a dropped RPC call failed");
        }
    }
}

impl PendingWithdrawal {
    /// Arms the withdrawal of `invocation_id`, the target's invocation of `handle`.
    fn arm<U: Send + 'static, Ctx: WorkerCtx>(
        accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
        handle: &InvokeAndAwaitCall,
        invocation_id: OwnedInvocationId,
        auth_ctx: AuthCtx,
        streams: Option<StreamSession>,
        caller: Caller,
    ) -> anyhow::Result<Self> {
        let (withdrawal, replay, store_replay_state, invocation_start, activity, captured) =
            with_import_access(accessor, |mut access| {
                let ctx = access.get();
                (
                    Withdrawal {
                        rpc: ctx.rpc(),
                        invocation_id,
                        caller,
                        auth_ctx,
                        streams,
                    },
                    ctx.state.replay_state.clone(),
                    ctx.state.store_replay_state.clone(),
                    ctx.state.invocation_state().start_index,
                    ctx.tail_work_tracker().activity(),
                    ctx.attribution.capture(),
                )
            });
        let (dropped, on_drop) = tokio::sync::oneshot::channel::<DroppedCall>();
        let live = replay.clone();
        accessor
            .spawn(async move |accessor| {
                // Only a guest drop wakes the task, so its wait does not keep a durable agent
                // from suspending; a suspension ends the task, and the call's replay arms again.
                // An interrupt drops the Store and the task with it, so the wait takes none.
                let suspension_wait = accessor.with(|mut access| {
                    let ctx = access.get();
                    (ctx.agent_mode() == AgentMode::Durable
                        && !ctx.state.durability_is_suppressed())
                    .then(|| ctx.runtime_suspension.clone())
                    .flatten()
                    .and_then(|runtime| {
                        accessor
                            .runtime_activity()
                            .and_then(|activity| runtime.promise(activity))
                    })
                });
                captured
                    .run(async move {
                        // A drop that sends nothing, and disarming, drop the sender.
                        let dropped = match suspension_wait {
                            Some(wait) => activity
                                .park(wait.wait_result(on_drop, std::future::pending()))
                                .await
                                .ok()
                                .and_then(Result::ok),
                            None => activity.park(on_drop).await.ok(),
                        };
                        let Some(dropped) = dropped else {
                            return;
                        };
                        // A replayed drop waits parked for the Store to go live, so the wait
                        // cannot hold the invocation's drain at the replay tail, which may
                        // itself precede going live.
                        if dropped.replayed {
                            activity.park(live.await_live_published()).await;
                        }
                        // The activity counts while it sends, so a live drop's invocation does
                        // not settle before the target answered.
                        withdrawal.send().await;
                    })
                    .await;
                Ok(())
            })
            .map_err(|error| anyhow::anyhow!(error))?;
        Ok(Self {
            armed: Some(ArmedWithdrawal {
                dropped,
                replay,
                store_replay_state,
                invocation_start,
                teardown: handle.teardown_probe(),
            }),
        })
    }

    fn disarm(&mut self) {
        self.armed = None;
    }
}

impl Drop for PendingWithdrawal {
    fn drop(&mut self) {
        let Some(armed) = self.armed.take() else {
            return;
        };
        // An executor or Store shutting down does not drop the call: its `Start` stays
        // incomplete and recovery repairs it.
        if armed.teardown.is_tearing_down() {
            return;
        }
        let live = armed
            .store_replay_state
            .is_live(armed.replay.is_live_published());
        // A replayed drop sends again only while the recorded history leaves the invocation open.
        if live
            || armed
                .invocation_start
                .is_some_and(|start| armed.replay.invocation_open_in_history(start))
        {
            let _ = armed.dropped.send(DroppedCall { replayed: !live });
        }
    }
}

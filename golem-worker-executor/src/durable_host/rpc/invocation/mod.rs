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

//! The `golem:agent/host.invocation` resource: a handle that locates an accepted invocation by
//! its ID. Rebuilding, reading and dropping a handle are local. `status`, `await`, `await-tool`
//! and `cancel` are durable remote calls that the target authorizes; their recorded results replay
//! without contacting the target. `await` and `await-tool` record the same call. An operational
//! failure, such as an unreachable target or an unestablished owner, is retried in the call under
//! the agent's retry policy: the operations locate the invocation by its ID and never admit work,
//! so asking again is safe. Once the retries are exhausted, the failure traps and leaves the
//! call's `Start` incomplete for repair.

use super::values::{deliver_rpc_result, schema_value_to_wire_output};
use super::{
    AwaitedRpc, CallResolution, InvocationEntry, admit_rpc_result_secret_holds, replay_call,
    replay_call_deferred, suspendable,
};
use crate::durable_host::DurabilityHost;
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::concurrent::Cancellable;
use crate::durable_host::concurrent::CompletionDelivery;
use crate::durable_host::concurrent::DurableCallSession;
use crate::durable_host::concurrent::RecordedToolContract;
use crate::durable_host::concurrent::reserve_invocation_id_before_await;
use crate::durable_host::durability::{HostFailureKind, InternalRetryResult};
use crate::durable_host::schema_value_stream::StoreValueResolver;
use crate::durable_host::with_import_access;
use crate::preview2::golem::agent::host::HostInvocation;
use crate::preview2::golem::agent::host::HostInvocationWithStore;
use crate::preview2::golem::agent::host::HostToolResultDecoder;
use crate::preview2::golem::agent::host::InvocationStatus;
use crate::preview2::golem::agent::host::RpcError;
use crate::services::HasWorker;
use crate::services::oplog::read_tool_result_contract;
use crate::services::rpc::RpcError as InternalRpcError;
use crate::worker::tool_result_contracts::{EncodedContract, ToolContractUse};
use crate::workerctx::WorkerCtx;
use golem_api_grpc::proto::golem::worker::{InvocationSessionResult, invocation_session_result};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    HandleToolSuccess, HandleToolValue, InvocationHandleOperation, InvocationHandleSuccess,
    InvocationLifecycleState, invocation_handle_success,
};
use golem_common::model::InvocationId;
use golem_common::model::OplogIndex;
use golem_common::model::OwnedInvocationId;
use golem_common::model::RetryContext;
use golem_common::model::caller::Caller;
use golem_common::model::oplog::host_functions::{
    GolemRpcInvocationAwait, GolemRpcInvocationCancel, GolemRpcInvocationStatus,
};
use golem_common::model::oplog::payload::types::{
    RecordedInvocationOutput, SerializableInvocationOutput,
};
use golem_common::model::oplog::types::{
    SerializableInvocationStatus, SerializableRpcError, SerializableToolInvocationResult,
};
use golem_common::model::oplog::{
    DurableFunctionType, HostPayloadPair, HostRequestGolemRpcInvocationHandle,
    HostResponseGolemRpcInvocationAwait, HostResponseGolemRpcInvocationCancel,
    HostResponseGolemRpcInvocationStatus,
};
use golem_common::schema::schema_value::SchemaValue;
use golem_common::schema::validation::is_equivalent_cross_graph;
use golem_common::schema::{SchemaGraph, TypedSchemaValue};
use golem_schema::schema::wit::wire as core_wire;
use golem_schema::schema::wit::{decode_graph, encode_value_with_streams};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::AuthCtx;
use std::sync::{Arc, Mutex};
use wasmtime::component::{Accessor, HasSelf, Resource};

/// Host-side resource table entry backing the `golem:agent/host.tool-result-decoder` resource.
#[derive(Clone)]
pub struct ToolResultDecoderEntry {
    /// `None` expects a command that declares no result.
    expected: Arc<Option<SchemaGraph>>,
    /// The last contract that this decoder accepted. The target leaves it out of its next answer.
    known_contract: Arc<Mutex<Option<Arc<EncodedContract>>>>,
}

impl ToolResultDecoderEntry {
    fn known_contract(&self) -> Option<Arc<EncodedContract>> {
        self.known_contract.lock().unwrap().clone()
    }

    fn remember_contract(&self, contract: Arc<EncodedContract>) {
        *self.known_contract.lock().unwrap() = Some(contract);
    }

    /// Whether the guest can read the value of `output` without its schema. The error says why
    /// not. A value names no fields, so its schema must be the expected one.
    fn accepts(&self, output: &SerializableInvocationOutput) -> Result<(), &'static str> {
        let result = match output {
            SerializableInvocationOutput::Agent(_) => {
                return Err("the awaited invocation is not a tool invocation");
            }
            SerializableInvocationOutput::Tool(output) => output.result.as_deref(),
        };
        let accepted = match (self.expected.as_ref(), result) {
            (None, None) => true,
            (Some(expected), Some(result)) => is_equivalent_cross_graph(
                expected,
                &expected.root,
                result.graph(),
                &result.graph().root,
            ),
            _ => false,
        };
        accepted
            .then_some(())
            .ok_or("the tool declares another result than the client expects")
    }
}

impl<Ctx: WorkerCtx> HostToolResultDecoder for DurableWorkerCtx<Ctx> {
    async fn new(
        &mut self,
        schema: Option<core_wire::SchemaGraph>,
    ) -> anyhow::Result<Resource<ToolResultDecoderEntry>> {
        self.observe_function_call("golem::rpc::tool-result-decoder", "new");
        let expected = schema
            .map(|schema| decode_graph(&schema))
            .transpose()
            .map_err(|error| {
                anyhow::anyhow!("the expected tool result is not a valid schema graph: {error}")
            })?;
        Ok(self.table().push(ToolResultDecoderEntry {
            expected: Arc::new(expected),
            known_contract: Arc::default(),
        })?)
    }

    async fn drop(&mut self, rep: Resource<ToolResultDecoderEntry>) -> anyhow::Result<()> {
        self.observe_function_call("golem::rpc::tool-result-decoder", "drop");
        self.table().delete(rep)?;
        Ok(())
    }
}

impl<Ctx: WorkerCtx> HostInvocation for DurableWorkerCtx<Ctx> {
    async fn get(
        &mut self,
        id: core_wire::InvocationId,
    ) -> anyhow::Result<Resource<InvocationEntry>> {
        self.observe_function_call("golem::rpc::invocation", "get");
        let owner = match id.owner {
            core_wire::InvocationOwner::Agent(agent_id) => {
                golem_common::model::InvocationOwner::Agent(
                    golem_component_host::agent::decode_agent_id(agent_id),
                )
            }
            core_wire::InvocationOwner::Tool(tool) => golem_common::model::InvocationOwner::Tool(
                tool.parse().map_err(anyhow::Error::msg)?,
            ),
        };
        let id = OwnedInvocationId::new(owner, InvocationId(id.id.into()));
        Ok(self.table().push(InvocationEntry { id })?)
    }

    async fn id(
        &mut self,
        self_: Resource<InvocationEntry>,
    ) -> anyhow::Result<core_wire::InvocationId> {
        self.observe_function_call("golem::rpc::invocation", "id");
        let entry = self.table().get(&self_)?;
        Ok(wire_invocation_id(&entry.id))
    }

    async fn drop(&mut self, rep: Resource<InvocationEntry>) -> anyhow::Result<()> {
        self.observe_function_call("golem::rpc::invocation", "drop");
        self.table().delete(rep)?;
        Ok(())
    }
}

impl<U: Send + 'static, Ctx: WorkerCtx> HostInvocationWithStore<U>
    for HasSelf<DurableWorkerCtx<Ctx>>
{
    async fn status(
        accessor: &Accessor<U, Self>,
        self_: Resource<InvocationEntry>,
    ) -> anyhow::Result<Result<InvocationStatus, RpcError>> {
        let response = recorded_operation::<_, _, GolemRpcInvocationStatus, _>(
            accessor,
            self_,
            DurableFunctionType::ReadRemote,
            InvocationHandleOperation::Status,
            status_outcome,
            |result| HostResponseGolemRpcInvocationStatus { result },
        )
        .await?;
        Ok(accessor.with(|mut access| status_to_wire(response.result, access.get())))
    }

    async fn await_(
        accessor: &Accessor<U, Self>,
        self_: Resource<InvocationEntry>,
    ) -> anyhow::Result<Result<core_wire::InvocationOutput, RpcError>> {
        let awaited = await_output(accessor, self_, None).await?;
        deliver_rpc_result(accessor, awaited.delivery, None, |ctx| {
            output_to_wire(awaited.result, ctx, awaited.call_start)
        })
        .await
    }

    async fn await_tool(
        accessor: &Accessor<U, Self>,
        self_: Resource<InvocationEntry>,
        decoder: Resource<ToolResultDecoderEntry>,
    ) -> anyhow::Result<Result<Option<core_wire::SchemaValueTree>, RpcError>> {
        let decoder =
            accessor.with(|mut access| anyhow::Ok(access.get().table().get(&decoder)?.clone()))?;
        let awaited = await_output(accessor, self_, Some(&decoder)).await?;
        deliver_rpc_result(accessor, awaited.delivery, None, |ctx| {
            tool_value_to_wire(awaited.result, ctx, awaited.call_start)
        })
        .await
    }

    async fn cancel(
        accessor: &Accessor<U, Self>,
        self_: Resource<InvocationEntry>,
    ) -> anyhow::Result<Result<bool, RpcError>> {
        let response = recorded_operation::<_, _, GolemRpcInvocationCancel, _>(
            accessor,
            self_,
            DurableFunctionType::WriteRemote,
            InvocationHandleOperation::Cancel,
            cancel_outcome,
            |result| HostResponseGolemRpcInvocationCancel { result },
        )
        .await?;
        Ok(accessor.with(|mut access| rpc_result_to_wire(response.result, access.get())))
    }
}

/// An awaited result with what its delivery to the guest needs.
struct AwaitedResult {
    result: Result<SerializableInvocationOutput, SerializableRpcError>,
    delivery: CompletionDelivery,
    call_start: Option<OplogIndex>,
}

/// Awaits the invocation in one durable call, whether or not the guest names the tool result that
/// it expects. A result that `decoder` refuses is a recorded `protocol-error` in a live call. In
/// replay, a recorded success that `decoder` refuses is a divergence: the guest that recorded it
/// expected another result.
async fn await_output<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    self_: Resource<InvocationEntry>,
    decoder: Option<&ToolResultDecoderEntry>,
) -> anyhow::Result<AwaitedResult> {
    let id = handle_target(accessor, &self_)?;
    let handle = start_handle_call::<_, _, GolemRpcInvocationAwait>(
        accessor,
        &id,
        DurableFunctionType::ReadRemote,
    )
    .await?;
    let start_index = handle.start_index();
    let call_start = handle.is_persisted().then_some(start_index);
    let (result, delivery) = match replay_call_deferred(accessor, handle).await? {
        CallResolution::Recorded((response, delivery)) => {
            match replayed_output(accessor, response.result, delivery.tool_contract()).await {
                Ok(result) => {
                    if let (Some(decoder), Ok(output)) = (decoder, &result)
                        && let Err(refusal) = decoder.accepts(output)
                    {
                        delivery.suppress();
                        return Err(WorkerExecutorError::unexpected_oplog_entry(
                            start_index,
                            "an awaited result of another kind or declared type",
                            format!("an await whose result decoder refuses it: {refusal}"),
                        )
                        .into());
                    }
                    (result, delivery)
                }
                Err(error) => {
                    delivery.suppress();
                    return Err(error.into());
                }
            }
        }
        CallResolution::Live(mut handle) => {
            // `await` never admits work, so repairing an incomplete call asks the target
            // again without triggering the invocation a second time.
            let known_contract = decoder.and_then(ToolResultDecoderEntry::known_contract);
            let observed = observe_outcome(
                accessor,
                &mut handle,
                &id,
                InvocationHandleOperation::Await,
                known_contract.as_ref().map(|contract| contract.digest()),
                await_outcome,
            )
            .await?;
            let (result, contract) = match observed {
                Ok(observed) => {
                    let (output, contract) = typed_output(observed, known_contract)
                        .await
                        .map_err(|error| handle.trap(error))?;
                    match decoder.map(|decoder| (decoder, decoder.accepts(&output))) {
                        // The refused value is dropped here, before its secrets are admitted.
                        Some((_, Err(refusal))) => (
                            Err(InternalRpcError::ProtocolError {
                                details: refusal.to_string(),
                            }),
                            None,
                        ),
                        Some((decoder, Ok(()))) => {
                            if let Some(contract) = &contract {
                                decoder.remember_contract(contract.clone());
                            }
                            (Ok(output), contract)
                        }
                        None => (Ok(output), contract),
                    }
                }
                Err(error) => (Err(error), None),
            };
            let result = admit_output_secret_holds(accessor, result)
                .await
                .map_err(|error| handle.trap(error))?;
            let result = result.map_err(SerializableRpcError::from);
            let recorded = match result.clone() {
                Ok(output) => {
                    if let Some(contract) = contract {
                        let contracts = accessor.with(|mut access| {
                            let worker = access.get().public_state.worker();
                            worker.tool_result_contracts().clone()
                        });
                        handle.set_tool_contract(ToolContractUse::of_encoded(contracts, contract));
                    }
                    Ok(RecordedInvocationOutput::from_output(output).0)
                }
                Err(error) => Err(error),
            };
            let (_, delivery) = handle
                .complete_access_deferred(
                    accessor,
                    accessor.getter(),
                    HostResponseGolemRpcInvocationAwait { result: recorded },
                )
                .await?;
            (result, delivery)
        }
    };
    Ok(AwaitedResult {
        result,
        delivery,
        call_start,
    })
}

/// The target's answer to a handle operation, before it is split into a recorded result or a
/// trap.
type Observed = Result<InvocationHandleSuccess, WorkerExecutorError>;

/// Runs a handle operation whose result reaches the guest as soon as it is recorded: replays the
/// recorded response, or asks the target now and records its answer.
async fn recorded_operation<U, Ctx, Pair, T>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    self_: Resource<InvocationEntry>,
    function_type: DurableFunctionType,
    operation: InvocationHandleOperation,
    split: fn(Observed) -> Result<Result<T, InternalRpcError>, WorkerExecutorError>,
    respond: fn(Result<T, SerializableRpcError>) -> Pair::Resp,
) -> anyhow::Result<Pair::Resp>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    Pair: HostPayloadPair<Req = HostRequestGolemRpcInvocationHandle>,
{
    let id = handle_target(accessor, &self_)?;
    let handle = start_handle_call::<_, _, Pair>(accessor, &id, function_type).await?;
    match replay_call(accessor, handle).await? {
        CallResolution::Recorded(response) => Ok(response),
        CallResolution::Live(mut handle) => {
            let result =
                observe_outcome(accessor, &mut handle, &id, operation, None, split).await?;
            Ok(handle
                .complete_access(
                    accessor,
                    accessor.getter(),
                    respond(result.map_err(Into::into)),
                )
                .await?)
        }
    }
}

/// Starts the durable call of a handle operation under the calling agent's authority, or claims
/// its recorded `Start`, which must name the same invocation.
async fn start_handle_call<U, Ctx, Pair>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    id: &OwnedInvocationId,
    function_type: DurableFunctionType,
) -> anyhow::Result<DurableCallSession<Pair, Cancellable>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    Pair: HostPayloadPair<Req = HostRequestGolemRpcInvocationHandle>,
{
    let mut handle = DurableCallSession::<Pair, Cancellable>::start_access_with_agent_authority(
        accessor,
        accessor.getter(),
        function_type,
        HostRequestGolemRpcInvocationHandle {
            invocation_id: id.clone(),
        },
    )
    .await?;
    if !handle.is_live() {
        let recorded = handle
            .recorded_request_access(accessor, accessor.getter())
            .await
            .map_err(|error| handle.trap(error))?;
        if recorded.invocation_id != *id {
            return Err(handle.trap(WorkerExecutorError::unexpected_oplog_entry(
                handle.start_index(),
                format!(
                    "a handle operation on invocation {}",
                    recorded.invocation_id
                ),
                format!("a handle operation on invocation {id}"),
            )));
        }
    }
    Ok(handle)
}

/// Asks the target about the invocation and returns the result to record. An operational failure
/// asks again after the retry policy's delay; an interrupt, and an operational failure that
/// outlasts the retries, trap the call.
async fn observe_outcome<U, Ctx, Pair, T>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    handle: &mut DurableCallSession<Pair, Cancellable>,
    id: &OwnedInvocationId,
    operation: InvocationHandleOperation,
    known_contract: Option<[u8; 32]>,
    split: fn(Observed) -> Result<Result<T, InternalRpcError>, WorkerExecutorError>,
) -> anyhow::Result<Result<T, InternalRpcError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    Pair: HostPayloadPair,
{
    let properties = RetryContext::custom(operation_verb(operation), &format!("invocation://{id}"));
    // The caller is read once, when the call is made, so that every retry asks as the same caller.
    let caller = with_import_access(accessor, |mut access| access.get().outgoing_caller())
        .map_err(|error| handle.trap(error))?;
    let observed = loop {
        let observed = observe(
            accessor,
            id,
            operation,
            handle.agent_auth_ctx().clone(),
            caller.clone(),
            known_contract,
        )
        .await
        .map_err(|interrupt| handle.trap(interrupt))?;
        let operational_failure =
            matches!(&observed, Err(error) if recorded_refusal(error).is_none());
        let retry = operational_failure
            && handle
                .try_trigger_retry_or_loop_context(
                    accessor,
                    accessor.getter(),
                    &observed,
                    |_| HostFailureKind::Transient,
                    properties.clone(),
                )
                .await?
                == InternalRetryResult::RetryInternally;
        if !retry {
            break observed;
        }
    };
    split(observed).map_err(|error| handle.trap(error))
}

/// The verb of a handle operation in the properties that the retry policy matches.
fn operation_verb(operation: InvocationHandleOperation) -> &'static str {
    match operation {
        InvocationHandleOperation::Status => "invocation-status",
        InvocationHandleOperation::Await => "invocation-await",
        InvocationHandleOperation::Cancel => "invocation-cancel",
        InvocationHandleOperation::RegisterWaiter => "invocation-register-waiter",
        InvocationHandleOperation::Unspecified => "invocation-handle",
    }
}

pub fn wire_invocation_id(id: &OwnedInvocationId) -> core_wire::InvocationId {
    core_wire::InvocationId {
        owner: match id.owner() {
            golem_common::model::InvocationOwner::Agent(agent) => {
                core_wire::InvocationOwner::Agent(golem_component_host::agent::encode_agent_id(
                    *agent,
                ))
            }
            golem_common::model::InvocationOwner::Tool(tool) => {
                core_wire::InvocationOwner::Tool(tool.to_string())
            }
        },
        id: id.uuid().into(),
    }
}

/// Reserves the import's invocation id and reads the handle's target before the first `await`.
fn handle_target<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    self_: &Resource<InvocationEntry>,
) -> anyhow::Result<OwnedInvocationId> {
    reserve_invocation_id_before_await(accessor, accessor.getter())?;
    accessor.with(|mut access| Ok(access.get().table().get(self_)?.id.clone()))
}

/// Asks the target about the invocation as the calling agent, with the call tree a call made
/// here would carry. The wait is an RPC wait, so a long `await` lets the agent suspend; an
/// interrupt or a suspension ends it with its kind.
async fn observe<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    id: &OwnedInvocationId,
    operation: InvocationHandleOperation,
    auth: AuthCtx,
    caller: Caller,
    known_contract: Option<[u8; 32]>,
) -> Result<Observed, golem_common::model::InterruptKind> {
    let (rpc, ancestors) = with_import_access(accessor, |mut access| {
        let ctx = access.get();
        (ctx.rpc(), ctx.outgoing_ancestors())
    });
    // Only an `await` lasts until the invocation's result, which its owner wakes the agent for.
    let awaited = AwaitedRpc::Step(
        (operation == InvocationHandleOperation::Await)
            .then(|| Box::new((id.clone(), auth.clone(), caller.clone()))),
    );
    suspendable(accessor, awaited, async move {
        rpc.invocation_handle(id, &caller, &ancestors, operation, &auth, known_contract)
            .await
    })
    .await
}

/// The recorded refusal of a handle operation, or `None` when the error is operational and the
/// call must trap instead of recording it.
fn recorded_refusal(error: &WorkerExecutorError) -> Option<InternalRpcError> {
    match error {
        WorkerExecutorError::PermissionDenied { .. }
        | WorkerExecutorError::InvalidRequest { .. } => Some(error.clone().into()),
        _ => None,
    }
}

/// Splits the target's answer into a recorded result (the inner `Result`) or a trap (the outer
/// `Err`).
fn outcome(
    observed: Observed,
) -> Result<Result<invocation_handle_success::Result, InternalRpcError>, WorkerExecutorError> {
    match observed {
        Ok(success) => match success.result {
            Some(invocation_handle_success::Result::NotFound(_)) => {
                Ok(Err(InternalRpcError::NotFound {
                    details: "the invocation or its agent does not exist".to_string(),
                }))
            }
            Some(invocation_handle_success::Result::InvocationFailure(failure)) => {
                let error = WorkerExecutorError::try_from(failure).map_err(|error| {
                    WorkerExecutorError::runtime(format!(
                        "invocation handle returned an undecodable failure: {error}"
                    ))
                })?;
                Ok(Err(error.into()))
            }
            Some(result) => Ok(Ok(result)),
            None => Err(WorkerExecutorError::runtime(
                "invocation handle returned no result",
            )),
        },
        Err(error) => recorded_refusal(&error).map(Err).ok_or(error),
    }
}

fn mismatched(operation: &str) -> WorkerExecutorError {
    WorkerExecutorError::runtime(format!(
        "invocation handle returned a result of another operation than {operation}"
    ))
}

fn status_outcome(
    observed: Observed,
) -> Result<Result<SerializableInvocationStatus, InternalRpcError>, WorkerExecutorError> {
    match outcome(observed)? {
        Ok(invocation_handle_success::Result::Status(state)) => Ok(Ok(lifecycle_status(state)?)),
        Ok(_) => Err(mismatched("status")),
        Err(error) => Ok(Err(error)),
    }
}

/// The structured terminal of an invocation as its target sent it.
#[derive(Debug, PartialEq)]
enum ObservedOutput {
    Agent(SchemaValue),
    /// `None` when the command declares no result.
    Tool(Option<HandleToolValue>),
}

fn await_outcome(
    observed: Observed,
) -> Result<Result<ObservedOutput, InternalRpcError>, WorkerExecutorError> {
    match outcome(observed)? {
        Ok(invocation_handle_success::Result::Output(output)) => awaited_output(output),
        Ok(invocation_handle_success::Result::ToolSuccess(success)) => awaited_tool_value(success),
        Ok(_) => Err(mismatched("await")),
        Err(error) => Ok(Err(error)),
    }
}

/// The structured terminal of an invocation, without its stream attachments.
fn awaited_output(
    output: InvocationSessionResult,
) -> Result<Result<ObservedOutput, InternalRpcError>, WorkerExecutorError> {
    if !output.new_stream_mappings.is_empty() {
        return Ok(Err(streaming_result()));
    }
    match output.result {
        Some(invocation_session_result::Result::MethodResult(value)) => {
            Ok(Ok(ObservedOutput::Agent(decoded_value(value)?)))
        }
        Some(invocation_session_result::Result::NoResult(_)) => {
            Ok(Ok(ObservedOutput::Agent(SchemaValue::Tuple {
                elements: Vec::new(),
            })))
        }
        Some(invocation_session_result::Result::ToolResult(value)) => {
            let result = golem_common::model::oplog::PublicExternalToolResult::try_from(value)
                .map_err(WorkerExecutorError::runtime)?;
            match result {
                golem_common::model::oplog::PublicExternalToolResult::Success(_) => {
                    Err(WorkerExecutorError::runtime(
                        "invocation handle returned a tool success without its contract digest",
                    ))
                }
                golem_common::model::oplog::PublicExternalToolResult::Failure(error) => {
                    Ok(Err(error.into()))
                }
            }
        }
        None => Err(WorkerExecutorError::runtime(
            "invocation handle returned an output without a result",
        )),
    }
}

/// The value of a successful tool, without its stream attachments.
fn awaited_tool_value(
    success: HandleToolSuccess,
) -> Result<Result<ObservedOutput, InternalRpcError>, WorkerExecutorError> {
    let invocation = success.invocation.ok_or_else(|| {
        WorkerExecutorError::runtime("invocation handle returned a tool success of no invocation")
    })?;
    Ok(if invocation.new_stream_mappings.is_empty() {
        Ok(ObservedOutput::Tool(success.value))
    } else {
        Err(streaming_result())
    })
}

fn streaming_result() -> InternalRpcError {
    InternalRpcError::ProtocolError {
        details: "an invocation handle cannot await a streaming result".to_string(),
    }
}

fn decoded_value(
    value: golem_schema::proto::golem::schema::SchemaValue,
) -> Result<SchemaValue, WorkerExecutorError> {
    SchemaValue::try_from(value).map_err(|error| {
        WorkerExecutorError::runtime(format!(
            "invocation handle returned an undecodable result: {error}"
        ))
    })
}

/// The typed form of an observed output, and the contract of a tool value. The target leaves out
/// the contract only when it is `known_contract`.
async fn typed_output(
    observed: ObservedOutput,
    known_contract: Option<Arc<EncodedContract>>,
) -> Result<(SerializableInvocationOutput, Option<Arc<EncodedContract>>), WorkerExecutorError> {
    let sent = match observed {
        ObservedOutput::Agent(value) => {
            return Ok((SerializableInvocationOutput::Agent(value), None));
        }
        ObservedOutput::Tool(None) => {
            return Ok((
                SerializableInvocationOutput::Tool(SerializableToolInvocationResult {
                    result: None,
                }),
                None,
            ));
        }
        ObservedOutput::Tool(Some(sent)) => sent,
    };
    let malformed = |what: &str| {
        WorkerExecutorError::runtime(format!(
            "invocation handle returned a tool value with {what}"
        ))
    };
    let value = decoded_value(sent.value.ok_or_else(|| malformed("no value"))?)?;
    let digest = sent
        .contract_digest
        .try_into()
        .map_err(|_| malformed("an invalid contract digest"))?;
    let contract = match sent.contract {
        Some(contract) => Arc::new(
            EncodedContract::received(contract, digest)
                .await
                .map_err(WorkerExecutorError::runtime)?,
        ),
        None => known_contract
            .filter(|contract| contract.digest() == digest)
            .ok_or_else(|| malformed("no contract"))?,
    };
    let schema = contract
        .contract()
        .result
        .clone()
        .ok_or_else(|| malformed("the contract of a command without a result"))?;
    Ok((
        SerializableInvocationOutput::Tool(SerializableToolInvocationResult {
            result: Some(Box::new(TypedSchemaValue::new(schema, value))),
        }),
        Some(contract),
    ))
}

/// The typed result of a replayed `await`. The contract that its `End` names holds the schema of a
/// tool value, so the target is not asked again.
async fn replayed_output<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    result: Result<RecordedInvocationOutput, SerializableRpcError>,
    contract: Option<RecordedToolContract>,
) -> Result<Result<SerializableInvocationOutput, SerializableRpcError>, WorkerExecutorError> {
    let output = match result {
        Ok(output) => output,
        Err(error) => return Ok(Err(error)),
    };
    let declared = if output.has_declared_schema() {
        let contract = contract.ok_or_else(|| {
            WorkerExecutorError::runtime("a replayed await result has no recorded End")
        })?;
        let (oplog, agent_id) = accessor.with(|mut access| {
            let ctx = access.get();
            (ctx.state.oplog.clone(), ctx.owned_agent_id.agent_id)
        });
        read_tool_result_contract(&oplog, &agent_id, contract.end, contract.contract)
            .await?
            .result
    } else {
        None
    };
    output
        .into_output(declared)
        .map(Ok)
        .map_err(WorkerExecutorError::runtime)
}

/// Admit secret handles in both successful values and declared tool error payloads before
/// recording the result that the guest can observe.
async fn admit_output_secret_holds<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    result: Result<SerializableInvocationOutput, InternalRpcError>,
) -> Result<Result<SerializableInvocationOutput, InternalRpcError>, WorkerExecutorError> {
    use golem_common::model::oplog::types::SerializableToolError;

    let value = match &result {
        Ok(SerializableInvocationOutput::Agent(value)) => Some(value),
        Ok(SerializableInvocationOutput::Tool(value)) => value.result.as_ref().map(|v| v.value()),
        Err(InternalRpcError::RemoteToolError { error }) => match error.as_ref() {
            SerializableToolError::CustomError(error) => Some(error.payload.value()),
            _ => None,
        },
        _ => None,
    };
    if let Some(value) = value
        && let Err(error) = admit_rpc_result_secret_holds(accessor, Ok(value.clone())).await?
    {
        return Ok(Err(error));
    }
    Ok(result)
}

fn output_to_wire<Ctx: WorkerCtx>(
    result: Result<SerializableInvocationOutput, SerializableRpcError>,
    ctx: &mut DurableWorkerCtx<Ctx>,
    call_start: Option<OplogIndex>,
) -> anyhow::Result<Result<core_wire::InvocationOutput, RpcError>> {
    match result {
        Ok(SerializableInvocationOutput::Agent(value)) => Ok(Ok(
            core_wire::InvocationOutput::Agent(schema_value_to_wire_output(
                &value,
                &mut StoreValueResolver::for_rpc_reply(ctx, call_start),
            )?),
        )),
        Ok(SerializableInvocationOutput::Tool(result)) => {
            Ok(crate::durable_host::tool::project_tool_response_value(
                Ok(result),
                &mut StoreValueResolver::for_rpc_reply(ctx, call_start),
            )
            .map(core_wire::InvocationOutput::Tool))
        }
        Err(error) => Ok(Err(
            InternalRpcError::from(error).into_wit_for_reply(ctx, call_start)
        )),
    }
}

/// The value of an awaited tool result. The decoder accepted its schema.
fn tool_value_to_wire<Ctx: WorkerCtx>(
    result: Result<SerializableInvocationOutput, SerializableRpcError>,
    ctx: &mut DurableWorkerCtx<Ctx>,
    call_start: Option<OplogIndex>,
) -> anyhow::Result<Result<Option<core_wire::SchemaValueTree>, RpcError>> {
    match result {
        Ok(SerializableInvocationOutput::Tool(result)) => Ok(result
            .result
            .map(|result| {
                encode_value_with_streams(
                    result.value(),
                    &mut StoreValueResolver::for_rpc_reply(ctx, call_start),
                )
            })
            .transpose()
            .map_err(|error| RpcError::ProtocolError(error.to_string()))),
        Ok(SerializableInvocationOutput::Agent(_)) => Err(WorkerExecutorError::runtime(
            "an agent result passed the check of a tool result decoder",
        )
        .into()),
        Err(error) => Ok(Err(
            InternalRpcError::from(error).into_wit_for_reply(ctx, call_start)
        )),
    }
}

fn cancel_outcome(
    observed: Observed,
) -> Result<Result<bool, InternalRpcError>, WorkerExecutorError> {
    match outcome(observed)? {
        Ok(invocation_handle_success::Result::Cancelled(cancelled)) => Ok(Ok(cancelled)),
        Ok(_) => Err(mismatched("cancel")),
        Err(error) => Ok(Err(error)),
    }
}

fn lifecycle_status(state: i32) -> Result<SerializableInvocationStatus, WorkerExecutorError> {
    let status = match InvocationLifecycleState::try_from(state) {
        Ok(InvocationLifecycleState::Pending) => Some(SerializableInvocationStatus::Pending),
        Ok(InvocationLifecycleState::Scheduled) => Some(SerializableInvocationStatus::Scheduled),
        Ok(InvocationLifecycleState::Running) => Some(SerializableInvocationStatus::Running),
        Ok(InvocationLifecycleState::Waiting) => Some(SerializableInvocationStatus::Waiting),
        Ok(InvocationLifecycleState::Retrying) => Some(SerializableInvocationStatus::Retrying),
        Ok(InvocationLifecycleState::Interrupted) => {
            Some(SerializableInvocationStatus::Interrupted)
        }
        Ok(InvocationLifecycleState::Completed) => Some(SerializableInvocationStatus::Completed),
        Ok(InvocationLifecycleState::Failed) => Some(SerializableInvocationStatus::Failed),
        Ok(InvocationLifecycleState::Cancelled) => Some(SerializableInvocationStatus::Cancelled),
        Ok(InvocationLifecycleState::BackgroundFailed) => {
            Some(SerializableInvocationStatus::BackgroundFailed)
        }
        Ok(InvocationLifecycleState::Unspecified) | Err(_) => None,
    };
    status.ok_or_else(|| {
        WorkerExecutorError::runtime(format!(
            "invocation handle returned the invalid invocation state {state}"
        ))
    })
}

fn status_to_wire<Ctx: WorkerCtx>(
    result: Result<SerializableInvocationStatus, SerializableRpcError>,
    ctx: &mut DurableWorkerCtx<Ctx>,
) -> Result<InvocationStatus, RpcError> {
    rpc_result_to_wire(result, ctx).map(|status| match status {
        SerializableInvocationStatus::Pending => InvocationStatus::Pending,
        SerializableInvocationStatus::Scheduled => InvocationStatus::Scheduled,
        SerializableInvocationStatus::Running => InvocationStatus::Running,
        SerializableInvocationStatus::Waiting => InvocationStatus::Waiting,
        SerializableInvocationStatus::Retrying => InvocationStatus::Retrying,
        SerializableInvocationStatus::Interrupted => InvocationStatus::Interrupted,
        SerializableInvocationStatus::Completed => InvocationStatus::Completed,
        SerializableInvocationStatus::Failed => InvocationStatus::Failed,
        SerializableInvocationStatus::Cancelled => InvocationStatus::Cancelled,
        SerializableInvocationStatus::BackgroundFailed => InvocationStatus::BackgroundFailed,
    })
}

fn rpc_result_to_wire<T, Ctx: WorkerCtx>(
    result: Result<T, SerializableRpcError>,
    ctx: &mut DurableWorkerCtx<Ctx>,
) -> Result<T, RpcError> {
    result.map_err(|error| InternalRpcError::from(error).into_wit(ctx))
}

#[cfg(test)]
mod tests;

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

//! The local answer to an invocation handle operation: authority over the invocation is
//! established before anything about its owner or the invocation is answered.

use super::*;
use crate::model::LookupResult;
use crate::services::rpc_waiters::RpcWaiter;
use crate::worker::CancelInvocationOutcome;
use crate::worker::invocations::{InvocationState, ObservedInvocationResult};
use crate::worker::tool_result_contracts::EncodedContract;
use golem_api_grpc::proto::golem::worker::InvocationSessionResult;
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    HandleToolSuccess, HandleToolValue, InvocationLifecycleState, invocation_handle_success,
};
use golem_common::model::card::AgentInvocationIdPattern;
use golem_common::model::oplog::ToolResultContract;
use golem_common::model::oplog::types::{
    SerializableToolInvocationResult, SerializableToolRpcError,
};
use golem_common::model::{AgentInvocationOutput, InvocationId};

/// What an authorized caller reaches: the invocation's owner, or no owner.
enum HandleAccess<Ctx: WorkerCtx> {
    Owner(Arc<Worker<Ctx>>),
    NotFound,
}

impl<Ctx: WorkerCtx> DirectWorkerInvocationRpc<Ctx> {
    /// Answers a handle operation on an invocation whose owner this executor hosts.
    pub async fn local_invocation_handle(
        &self,
        target: &OwnedAgentId,
        invocation_id: &golem_common::model::OwnedInvocationId,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        operation: InvocationHandleOperation,
        auth: &AuthCtx,
        known_contract: Option<[u8; 32]>,
    ) -> Result<InvocationHandleSuccess, WorkerExecutorError> {
        let key = invocation_id.id();
        let resolved_target = ResolvedTarget::existing(target.clone());
        let management_authorization = self.authorize(
            auth.actor_account_id(),
            &resolved_target,
            if operation == InvocationHandleOperation::Cancel {
                AgentVerb::CancelInvocation
            } else {
                AgentVerb::View
            },
            AgentResourcePattern::InvocationId(AgentInvocationIdPattern::Uuid(key.0)),
            auth,
        );
        match self
            .authorized_access(target, &key, caller, management_authorization)
            .await?
        {
            HandleAccess::Owner(worker) => {
                let result = answer(
                    &worker,
                    target,
                    key,
                    caller,
                    ancestors,
                    operation,
                    known_contract,
                )
                .await;
                answer_after_deletion(&worker, result).await
            }
            HandleAccess::NotFound => Ok(not_found()),
        }
    }

    /// Loads the invocation's owner and establishes the caller's authority over the invocation:
    /// the caller started it, or holds management authority over the owner. Only a manager sees
    /// an operational failure to read the owner. Another caller learns only that authority could
    /// not be established yet, so an outage neither discloses its cause nor denies the starter
    /// for good.
    async fn authorized_access<A>(
        &self,
        target: &OwnedAgentId,
        key: &InvocationId,
        caller: &Caller,
        management_authorization: impl Future<Output = Result<A, RpcError>>,
    ) -> Result<HandleAccess<Ctx>, WorkerExecutorError> {
        match Worker::get_exact_existing_suspended(self, target).await {
            Ok(worker) => {
                prove_starter(&worker, key, caller, management_authorization).await?;
                addresses_invocation(&worker, key)?;
                Ok(HandleAccess::Owner(worker))
            }
            Err(WorkerExecutorError::AgentNotFound { .. }) => managed(management_authorization)
                .await
                .map(|()| HandleAccess::NotFound)
                .map_err(|error| match error {
                    RpcError::Denied { details } => WorkerExecutorError::permission_denied(details),
                    _ => unestablished(),
                }),
            Err(error) => Err(match managed(management_authorization).await {
                Ok(()) => error,
                Err(_) => unestablished(),
            }),
        }
    }
}

/// Management authority over the owner, which also covers an owner that the call does not find.
async fn managed<A>(
    management_authorization: impl Future<Output = Result<A, RpcError>>,
) -> Result<(), RpcError> {
    match management_authorization.await {
        Ok(_) | Err(RpcError::NotFound { .. }) => Ok(()),
        Err(error) => Err(error),
    }
}

/// The caller's authority over an invocation of a loaded owner. A starter check that fails falls
/// back to management authorization, which a manager passes whatever the check answered. Without
/// it, the caller is denied when the owner has no starter evidence for the caller, or a deletion
/// has removed it; a check that failed on a live owner is not yet a denial.
async fn prove_starter<Ctx: WorkerCtx, A>(
    worker: &Arc<Worker<Ctx>>,
    key: &InvocationId,
    caller: &Caller,
    management_authorization: impl Future<Output = Result<A, RpcError>>,
) -> Result<(), WorkerExecutorError> {
    match worker.invocation_was_started_by(key, caller).await {
        Ok(true) => Ok(()),
        proof => match managed(management_authorization).await {
            Ok(()) => Ok(()),
            Err(RpcError::Denied { details }) => Err(match proof {
                Err(_) if !worker.answers_as_deleted().await => unestablished(),
                _ => WorkerExecutorError::permission_denied(details),
            }),
            Err(_) => Err(unestablished()),
        },
    }
}

/// Validates the loaded owner after establishing authority. Processor owners have no public
/// invocations; a standalone owner addresses only its accepted declaration invocation.
fn addresses_invocation<Ctx: WorkerCtx>(
    worker: &Arc<Worker<Ctx>>,
    key: &InvocationId,
) -> Result<(), WorkerExecutorError> {
    use golem_common::model::agent::OwnerKind;
    let metadata = worker.get_initial_worker_metadata();
    match metadata.owner_kind {
        OwnerKind::ComponentAgent => Ok(()),
        OwnerKind::StandaloneTool => {
            let pin = metadata.standalone_tool.as_deref().ok_or_else(|| {
                WorkerExecutorError::invalid_request("standalone invocation has no acceptance pin")
            })?;
            pin.validate_owner(
                metadata.agent_id,
                metadata.environment_id,
                metadata.component_id,
            )
            .map_err(WorkerExecutorError::invalid_request)?;
            if pin.invocation_id != *key {
                return Err(WorkerExecutorError::invalid_request("Invocation not found"));
            }
            Ok(())
        }
        OwnerKind::OplogProcessor => Err(WorkerExecutorError::invalid_request(
            "invocation handles do not address oplog processors",
        )),
    }
}

pub(super) fn unestablished() -> WorkerExecutorError {
    WorkerExecutorError::runtime(
        "authority over the invocation could not be established; try again",
    )
}

fn not_found() -> InvocationHandleSuccess {
    InvocationHandleSuccess {
        result: Some(not_found_result()),
    }
}

fn not_found_result() -> invocation_handle_success::Result {
    invocation_handle_success::Result::NotFound(golem_schema::proto::golem::common::Empty {})
}

/// Answers the operation for an authorized caller.
async fn answer<Ctx: WorkerCtx>(
    worker: &Arc<Worker<Ctx>>,
    target: &OwnedAgentId,
    key: InvocationId,
    caller: &Caller,
    ancestors: &golem_common::base_model::InvocationAncestors,
    operation: InvocationHandleOperation,
    known_contract: Option<[u8; 32]>,
) -> Result<InvocationHandleSuccess, WorkerExecutorError> {
    let result = match worker.get_invocation(&key).await? {
        None => not_found_result(),
        Some(entry) => match operation {
            InvocationHandleOperation::Status => invocation_handle_success::Result::Status(
                InvocationLifecycleState::from(entry.state) as i32,
            ),
            InvocationHandleOperation::Await => {
                awaited(worker, target, key, entry.state, ancestors, known_contract).await?
            }
            InvocationHandleOperation::Cancel => cancelled(worker, key, caller).await?,
            InvocationHandleOperation::RegisterWaiter => {
                registered_waiter(worker, key, caller).await?
            }
            InvocationHandleOperation::Unspecified => unreachable!(),
        },
    };
    Ok(InvocationHandleSuccess {
        result: Some(result),
    })
}

/// Waits for the invocation's result. An invocation that has not started is refused with
/// `reentrant-call` when its wait would wait for an invocation of the awaiter's call tree, so it
/// would never end; a started one is awaited whatever the call tree. The await is marked with its
/// call tree before the check, so when the invocation starts to wait for that call tree after the
/// check, the invocation loop refuses this await. The invocation stays pending for its other
/// awaiters.
///
/// The answer holds the contract of a tool result unless its digest is `known_contract`.
async fn awaited<Ctx: WorkerCtx>(
    worker: &Arc<Worker<Ctx>>,
    target: &OwnedAgentId,
    key: InvocationId,
    state: InvocationState,
    ancestors: &golem_common::base_model::InvocationAncestors,
    known_contract: Option<[u8; 32]>,
) -> Result<invocation_handle_success::Result, WorkerExecutorError> {
    let mut awaiting = worker.await_invocation(key, ancestors);
    let reentrant_call = || {
        invocation_handle_success::Result::InvocationFailure(
            WorkerExecutorError::reentrant_call(&target.agent_id).into(),
        )
    };
    if matches!(state, InvocationState::Pending | InvocationState::Scheduled)
        && worker.await_reenters(&key, ancestors).await?
    {
        return Ok(reentrant_call());
    }
    let base = InvocationSessionResult {
        agent_id: Some(target.agent_id.into()),
        idempotency_key: Some(key.into()),
        agent_fingerprint: Some(worker.get_initial_worker_metadata().fingerprint.0.into()),
        ..Default::default()
    };
    let observed = tokio::select! {
        biased;
        observed = worker.observe_invocation_result(&key) => observed?,
        () = awaiting.refused() => return Ok(reentrant_call()),
    };
    Ok(match observed {
        Err(error) => invocation_handle_success::Result::InvocationFailure(error.into()),
        Ok(ObservedInvocationResult::NotFound) => not_found_result(),
        Ok(ObservedInvocationResult::Invocation(mut output)) => {
            output.component_revision = worker
                .get_initial_worker_metadata()
                .component_id
                .and(output.component_revision);
            invocation_output(base, output)?
                .into_handle_result(known_contract)
                .await?
        }
        Ok(ObservedInvocationResult::Session {
            value,
            component_revision,
            target,
        }) => {
            session_output(base, value, component_revision, target)?
                .into_handle_result(known_contract)
                .await?
        }
    })
}

/// The outcome of an awaited invocation, before the contract of a tool success is encoded.
#[derive(Debug)]
struct AwaitedTerminal {
    /// The execution metadata and the stream mappings, without the result.
    invocation: InvocationSessionResult,
    outcome: AwaitedOutcome,
}

#[derive(Debug)]
enum AwaitedOutcome {
    Method(golem_schema::proto::golem::schema::SchemaValue),
    Tool(Result<SerializableToolInvocationResult, SerializableToolRpcError>),
}

impl AwaitedTerminal {
    async fn into_handle_result(
        self,
        known_contract: Option<[u8; 32]>,
    ) -> Result<invocation_handle_success::Result, WorkerExecutorError> {
        let output = |result| {
            invocation_handle_success::Result::Output(InvocationSessionResult {
                result: Some(result),
                ..self.invocation.clone()
            })
        };
        Ok(match self.outcome {
            AwaitedOutcome::Method(value) => {
                output(invocation_session_result::Result::MethodResult(value))
            }
            AwaitedOutcome::Tool(Err(error)) => {
                output(invocation_session_result::Result::ToolResult(
                    golem_common::model::oplog::PublicExternalToolResult::Failure(error)
                        .try_into()
                        .map_err(WorkerExecutorError::runtime)?,
                ))
            }
            AwaitedOutcome::Tool(Ok(success)) => {
                invocation_handle_success::Result::ToolSuccess(HandleToolSuccess {
                    value: match success.result {
                        Some(typed) => Some(tool_value(*typed, known_contract).await?),
                        None => None,
                    },
                    invocation: Some(self.invocation),
                })
            }
        })
    }
}

/// The value of a tool result, with its contract unless the awaiting code holds it.
async fn tool_value(
    typed: golem_common::schema::TypedSchemaValue,
    known_contract: Option<[u8; 32]>,
) -> Result<HandleToolValue, WorkerExecutorError> {
    let (schema, value) = typed.into_parts();
    let contract = EncodedContract::encode(Arc::new(ToolResultContract {
        result: Some(schema),
    }))
    .await
    .map_err(WorkerExecutorError::runtime)?;
    let digest = contract.digest();
    Ok(HandleToolValue {
        value: Some(value.try_into().map_err(WorkerExecutorError::runtime)?),
        contract_digest: digest.to_vec(),
        contract: (known_contract != Some(digest)).then(|| contract.into_bytes()),
    })
}

fn session_output(
    base: InvocationSessionResult,
    value: crate::durable_host::durable_session::SessionValue,
    component_revision: Option<golem_common::model::component::ComponentRevision>,
    target: golem_common::model::durable_stream::PersistedInvocationTarget,
) -> Result<AwaitedTerminal, WorkerExecutorError> {
    use golem_common::model::durable_stream::PersistedInvocationTarget;
    use golem_common::schema::FromSchema;
    let new_stream_mappings = value.proto_mappings();
    let outcome = match target {
        PersistedInvocationTarget::AgentMethod { .. } => AwaitedOutcome::Method(value.value),
        PersistedInvocationTarget::ExternalTool { .. } => {
            let value = golem_common::schema::streaming::decode_recursive_stream_value(
                value.value,
                |_, _| {
                    Ok(golem_schema::schema::SchemaValueStream::from_host_endpoint(
                        (),
                    ))
                },
            )
            .map_err(WorkerExecutorError::runtime)?;
            let output = golem_common::model::tool::ToolInvocationOutput::from_value(&value)
                .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
            AwaitedOutcome::Tool(output.outcome)
        }
    };
    Ok(AwaitedTerminal {
        invocation: InvocationSessionResult {
            new_stream_mappings,
            component_revision: component_revision.map(|revision| revision.get()),
            ..base
        },
        outcome,
    })
}

/// The recorded structured output, including the invocation's execution metadata.
fn invocation_output(
    base: InvocationSessionResult,
    output: AgentInvocationOutput,
) -> Result<AwaitedTerminal, WorkerExecutorError> {
    let outcome = match output.result {
        AgentInvocationResult::AgentMethod { output: value } => {
            AwaitedOutcome::Method(value.try_into().map_err(WorkerExecutorError::runtime)?)
        }
        AgentInvocationResult::ExternalTool { result } => AwaitedOutcome::Tool(result),
        _ => {
            return Err(WorkerExecutorError::invalid_request(
                "invocation handle does not name an agent method or tool invocation",
            ));
        }
    };
    Ok(AwaitedTerminal {
        invocation: InvocationSessionResult {
            component_revision: output.component_revision.map(|revision| revision.get()),
            fuel_consumed: output.consumed_fuel,
            status: output.invocation_status.map(|status| {
                golem_api_grpc::proto::golem::worker::InvocationStatus::from(status) as i32
            }),
            oplog_index: output.oplog_index.map(u64::from),
            background_failure: output
                .background_failure
                .map(|failure| WorkerExecutorError::from(failure).into()),
            ..base
        },
        outcome,
    })
}

/// Withdraws an invocation that has not started, and records the cancel request of one that has
/// started and not settled, with `caller` as the requester of the cancel. An invocation that
/// settled, or ended without a settlement, is not cancelled. The worker decides from its status
/// under its instance lock, so a result that the listing shows while the invocation still settles
/// does not answer the request.
async fn cancelled<Ctx: WorkerCtx>(
    worker: &Arc<Worker<Ctx>>,
    key: InvocationId,
    caller: &Caller,
) -> Result<invocation_handle_success::Result, WorkerExecutorError> {
    let cancelled = match worker
        .cancel_invocation_in_current_generation(key, Some(caller))
        .await?
    {
        CancelInvocationOutcome::Withdrawn | CancelInvocationOutcome::Requested => true,
        CancelInvocationOutcome::NotPending => false,
    };
    Ok(invocation_handle_success::Result::Cancelled(cancelled))
}

/// Records the calling agent in the target's oplog as a waiter to wake when the invocation has a
/// result, unless it already has one. The registration is committed and folded before the result
/// is looked up, and the owner reads the waiters only after the result is committed and folded:
/// so either this lookup sees the result, or the owner finds the registration and wakes the
/// caller.
async fn registered_waiter<Ctx: WorkerCtx>(
    worker: &Arc<Worker<Ctx>>,
    key: InvocationId,
    caller: &Caller,
) -> Result<invocation_handle_success::Result, WorkerExecutorError> {
    let Principal::Agent(agent) = &caller.immediate else {
        return Err(WorkerExecutorError::invalid_request(
            "only an agent waits on an invocation",
        ));
    };
    if !worker.wakes_rpc_waiters() {
        return Err(WorkerExecutorError::invalid_request(
            "the invocation's owner does not wake waiters",
        ));
    }
    let waiter = RpcWaiter {
        owned_agent_id: OwnedAgentId::new(agent.environment_id, &agent.address),
        fingerprint: agent.fingerprint,
    };
    if let LookupResult::Complete(_) = worker.try_lookup_invocation_result(&key).await? {
        return Ok(invocation_handle_success::Result::WaiterRegistered(false));
    }
    worker.register_rpc_waiter(key, waiter).await?;
    match worker.try_lookup_invocation_result(&key).await? {
        LookupResult::Complete(_) => Ok(invocation_handle_success::Result::WaiterRegistered(false)),
        LookupResult::New | LookupResult::Pending | LookupResult::Interrupted => {
            Ok(invocation_handle_success::Result::WaiterRegistered(true))
        }
    }
}

/// The answer once the owner's deletion is accounted for. The authorized caller's invocation
/// ended with its owner's deletion, which an await that followed the owner to a later generation
/// reports as the owner not being found. A failed deletion keeps the agent until a retry or an
/// eviction replaces its generation, so its refusal is not the invocation's answer: the caller
/// tries again.
async fn answer_after_deletion<Ctx: WorkerCtx>(
    worker: &Arc<Worker<Ctx>>,
    result: Result<InvocationHandleSuccess, WorkerExecutorError>,
) -> Result<InvocationHandleSuccess, WorkerExecutorError> {
    if matches!(result, Err(WorkerExecutorError::AgentNotFound { .. }))
        || worker.answers_as_deleted().await
    {
        Ok(not_found())
    } else {
        match result {
            Err(WorkerExecutorError::InvalidRequest { .. })
                if worker.deletion_owns_retirement().await =>
            {
                Err(WorkerExecutorError::runtime(
                    "the agent's failed deletion blocks the invocation handle; try again",
                ))
            }
            result => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{AwaitedOutcome, AwaitedTerminal, invocation_output, session_output};
    use crate::durable_host::durable_session::SessionValue;
    use golem_api_grpc::proto::golem::worker::InvocationSessionResult;
    use golem_api_grpc::proto::golem::workerexecutor::v1::invocation_handle_success;
    use golem_common::model::agent::InvocationStatus;
    use golem_common::model::component::ComponentRevision;
    use golem_common::model::durable_stream::{
        DurableStreamHandle, PersistedInvocationTarget, SessionStreamRole, StreamId,
        StreamInvocationId, StreamSessionMappingRecord,
    };
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::oplog::ToolResultContract;
    use golem_common::model::oplog::types::{
        SerializableCustomToolError, SerializableToolError, SerializableToolInvocationResult,
        SerializableToolRpcError,
    };
    use golem_common::model::tool::ToolInvocationOutput;
    use golem_common::model::{
        AgentFingerprint, AgentId, AgentInvocationOutput, AgentInvocationResult, InvocationId,
        OplogIndex,
    };
    use golem_common::schema::{
        IntoSchema, SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue,
        schema_value_to_proto_with_streams,
    };
    use golem_schema::schema::{SchemaFingerprintV1, SchemaValueStream};
    use test_r::test;

    fn outcomes() -> Vec<Result<SerializableToolInvocationResult, SerializableToolRpcError>> {
        let typed = || {
            TypedSchemaValue::new(
                SchemaGraph::anonymous(SchemaType::string()),
                SchemaValue::String("payload".into()),
            )
        };
        vec![
            Ok(SerializableToolInvocationResult {
                result: Some(Box::new(typed())),
            }),
            Err(SerializableToolRpcError::RemoteToolError(Box::new(
                SerializableToolError::CustomError(Box::new(SerializableCustomToolError {
                    name: "Unavailable".into(),
                    payload: typed(),
                })),
            ))),
        ]
    }

    fn tool_invocation(
        terminal: AwaitedTerminal,
        expected: Result<SerializableToolInvocationResult, SerializableToolRpcError>,
    ) -> InvocationSessionResult {
        let AwaitedOutcome::Tool(outcome) = terminal.outcome else {
            panic!("a tool invocation has a tool outcome: {terminal:?}");
        };
        assert_eq!(outcome, expected);
        terminal.invocation
    }

    #[test]
    async fn a_tool_success_holds_its_contract_unless_the_awaiting_code_knows_it() {
        let schema = SchemaGraph::anonymous(SchemaType::string());
        let (bytes, digest) = ToolResultContract {
            result: Some(schema.clone()),
        }
        .encode()
        .unwrap();
        for (known, sent) in [
            (None, Some(bytes.clone())),
            (Some([7; 32]), Some(bytes)),
            (Some(digest), None),
        ] {
            let terminal = AwaitedTerminal {
                invocation: base(),
                outcome: AwaitedOutcome::Tool(Ok(SerializableToolInvocationResult {
                    result: Some(Box::new(TypedSchemaValue::new(
                        schema.clone(),
                        SchemaValue::String("payload".into()),
                    ))),
                })),
            };
            let invocation_handle_success::Result::ToolSuccess(success) =
                terminal.into_handle_result(known).await.unwrap()
            else {
                panic!("a tool success is not an output");
            };
            assert_eq!(success.invocation, Some(base()));
            let value = success.value.unwrap();
            assert_eq!(value.contract_digest, digest);
            assert_eq!(value.contract, sent);
            assert_eq!(
                SchemaValue::try_from(value.value.unwrap()).unwrap(),
                SchemaValue::String("payload".into())
            );
        }
    }

    #[test]
    async fn a_command_without_a_result_has_no_contract() {
        let terminal = AwaitedTerminal {
            invocation: base(),
            outcome: AwaitedOutcome::Tool(Ok(SerializableToolInvocationResult { result: None })),
        };
        let invocation_handle_success::Result::ToolSuccess(success) =
            terminal.into_handle_result(None).await.unwrap()
        else {
            panic!("a tool success is not an output");
        };
        assert_eq!(success.value, None);
    }

    fn base() -> InvocationSessionResult {
        InvocationSessionResult {
            agent_id: Some(AgentId::from_parts(3, 4).into()),
            idempotency_key: Some(InvocationId::from(uuid::Uuid::from_u128(5)).into()),
            agent_fingerprint: Some(uuid::Uuid::from_u128(6).into()),
            ..Default::default()
        }
    }

    #[test]
    fn ordinary_external_tool_projection_preserves_typed_outcome_and_metadata() {
        for outcome in outcomes() {
            let output = invocation_output(
                base(),
                AgentInvocationOutput {
                    result: AgentInvocationResult::ExternalTool {
                        result: outcome.clone(),
                    },
                    consumed_fuel: Some(42),
                    invocation_status: Some(InvocationStatus::Complete),
                    component_revision: Some(ComponentRevision::new(7).unwrap()),
                    agent_id: None,
                    idempotency_key: None,
                    oplog_index: Some(OplogIndex::from_u64(13)),
                    agent_fingerprint: None,
                    background_failure: None,
                },
            )
            .unwrap();
            let output = tool_invocation(output, outcome);
            assert_eq!(output.agent_id, base().agent_id);
            assert_eq!(output.idempotency_key, base().idempotency_key);
            assert_eq!(output.agent_fingerprint, base().agent_fingerprint);
            assert_eq!(output.component_revision, Some(7));
            assert_eq!(output.fuel_consumed, Some(42));
            assert_eq!(output.oplog_index, Some(13));
            assert_eq!(
                output.status,
                Some(golem_api_grpc::proto::golem::worker::InvocationStatus::Complete as i32)
            );
        }
    }

    #[test]
    fn persisted_external_tool_projection_preserves_typed_outcome_and_stream_mappings() {
        for outcome in outcomes() {
            for streamed in [false, true] {
                let envelope = ToolInvocationOutput {
                    outcome: outcome.clone(),
                    stdout: streamed.then(|| SchemaValueStream::from_host_endpoint(())),
                    stderr: None,
                };
                let environment_id = EnvironmentId(uuid::Uuid::from_u128(1));
                let agent_id = AgentId::from_parts(3, 4);
                let fingerprint = AgentFingerprint(uuid::Uuid::from_u128(6));
                let value = SessionValue {
                    value: schema_value_to_proto_with_streams(envelope.to_value(), |_| Ok(19))
                        .unwrap(),
                    mappings: if streamed {
                        vec![StreamSessionMappingRecord {
                            transport_stream_id: 19,
                            handle: DurableStreamHandle {
                                format_version: 1,
                                stream_id: StreamId(uuid::Uuid::from_u128(20)),
                                producer_environment_id: environment_id,
                                producer: agent_id,
                                expected_producer_fingerprint: fingerprint,
                                producer_generation: OplogIndex::INITIAL,
                                source_invocation: StreamInvocationId {
                                    callee_environment_id: environment_id,
                                    callee: agent_id,
                                    callee_fingerprint: fingerprint,
                                    idempotency_key: InvocationId::from(uuid::Uuid::from_u128(5)),
                                },
                                component_revision: ComponentRevision::new(7).unwrap(),
                                element_schema_fingerprint: SchemaFingerprintV1([0; 32]),
                            },
                            role: SessionStreamRole::ToolStdout,
                        }]
                    } else {
                        vec![]
                    },
                };
                let mappings = value.proto_mappings();
                let output = session_output(
                    base(),
                    value,
                    Some(ComponentRevision::new(7).unwrap()),
                    PersistedInvocationTarget::ExternalTool {
                        tool_name: "report".into(),
                        command_path: vec!["generate".into()],
                    },
                )
                .unwrap();
                let output = tool_invocation(output, outcome.clone());
                assert_eq!(output.new_stream_mappings, mappings);
                assert_eq!(output.new_stream_mappings.is_empty(), !streamed);
                assert_eq!(output.component_revision, Some(7));
                assert_eq!(output.agent_id, base().agent_id);
                assert_eq!(output.idempotency_key, base().idempotency_key);
                assert_eq!(output.agent_fingerprint, base().agent_fingerprint);
            }
        }
    }
}

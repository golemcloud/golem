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
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    InvocationLifecycleState, invocation_handle_success,
};
use golem_common::model::card::AgentInvocationIdPattern;
use golem_common::model::{AgentInvocationOutput, InvocationId};
use golem_common::schema::conversion::FromSchema;
use golem_common::schema::streaming::decode_recursive_stream_value;
use golem_schema::schema::SchemaValueStream;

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
                let result = answer(&worker, target, key, caller, ancestors, operation).await;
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

fn unestablished() -> WorkerExecutorError {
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
) -> Result<InvocationHandleSuccess, WorkerExecutorError> {
    let result = match worker.get_invocation(&key).await? {
        None => not_found_result(),
        Some(entry) => match operation {
            InvocationHandleOperation::Status => invocation_handle_success::Result::Status(
                InvocationLifecycleState::from(entry.state) as i32,
            ),
            InvocationHandleOperation::Await => {
                awaited(worker, target, key, entry.state, ancestors).await?
            }
            InvocationHandleOperation::Cancel => {
                cancelled(worker, key, entry.state, caller).await?
            }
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
async fn awaited<Ctx: WorkerCtx>(
    worker: &Arc<Worker<Ctx>>,
    target: &OwnedAgentId,
    key: InvocationId,
    state: InvocationState,
    ancestors: &golem_common::base_model::InvocationAncestors,
) -> Result<invocation_handle_success::Result, WorkerExecutorError> {
    let mut awaiting = worker.call_tree().await_pending(key, ancestors);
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
    let base = golem_api_grpc::proto::golem::worker::InvocationSessionResult {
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
            invocation_handle_success::Result::Output(invocation_output(base, output)?)
        }
        Ok(ObservedInvocationResult::Session {
            value,
            component_revision,
            external_tool,
        }) => {
            let mappings = value.proto_mappings();
            let (result, mappings) = if external_tool {
                let value = decode_recursive_stream_value(value.value, |_, _| {
                    Ok(SchemaValueStream::from_host_endpoint(()))
                })
                .map_err(WorkerExecutorError::runtime)?;
                let output = golem_common::model::tool::ToolInvocationOutput::from_value(&value)
                    .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
                let output = match output.outcome {
                    Ok(value) => {
                        golem_common::model::oplog::PublicExternalToolResult::Success(value)
                    }
                    Err(error) => {
                        golem_common::model::oplog::PublicExternalToolResult::Failure(error)
                    }
                };
                (
                    invocation_session_result::Result::ToolResult(
                        output.try_into().map_err(WorkerExecutorError::runtime)?,
                    ),
                    Vec::new(),
                )
            } else {
                (
                    invocation_session_result::Result::MethodResult(value.value),
                    mappings,
                )
            };
            invocation_handle_success::Result::Output(
                golem_api_grpc::proto::golem::worker::InvocationSessionResult {
                    new_stream_mappings: mappings,
                    result: Some(result),
                    component_revision: component_revision.map(|revision| revision.get()),
                    ..base
                },
            )
        }
    })
}

/// The recorded output of an agent method or standalone tool invocation.
fn invocation_output(
    base: golem_api_grpc::proto::golem::worker::InvocationSessionResult,
    output: AgentInvocationOutput,
) -> Result<golem_api_grpc::proto::golem::worker::InvocationSessionResult, WorkerExecutorError> {
    let result = match output.result {
        AgentInvocationResult::AgentMethod { output: value } => {
            invocation_session_result::Result::MethodResult(
                value.try_into().map_err(WorkerExecutorError::runtime)?,
            )
        }
        AgentInvocationResult::ExternalTool { result } => {
            let result = match result {
                Ok(value) => golem_common::model::oplog::PublicExternalToolResult::Success(value),
                Err(error) => golem_common::model::oplog::PublicExternalToolResult::Failure(error),
            };
            invocation_session_result::Result::ToolResult(
                result.try_into().map_err(WorkerExecutorError::runtime)?,
            )
        }
        _ => {
            return Err(WorkerExecutorError::invalid_request(
                "invocation handle does not name an agent method or standalone tool",
            ));
        }
    };
    Ok(
        golem_api_grpc::proto::golem::worker::InvocationSessionResult {
            result: Some(result),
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
    )
}

/// Withdraws an invocation that has not started, with `caller` as the requester of the cancel. A
/// finished invocation is not cancelled, and a running one refuses the cancellation.
async fn cancelled<Ctx: WorkerCtx>(
    worker: &Arc<Worker<Ctx>>,
    key: InvocationId,
    state: InvocationState,
    caller: &Caller,
) -> Result<invocation_handle_success::Result, WorkerExecutorError> {
    let cancelled = match state {
        InvocationState::Completed
        | InvocationState::Failed
        | InvocationState::Cancelled
        | InvocationState::BackgroundFailed => Ok(false),
        _ => match worker.cancel_invocation(key, Some(caller)).await? {
            CancelInvocationOutcome::Withdrawn => Ok(true),
            CancelInvocationOutcome::NotPending => Ok(false),
            CancelInvocationOutcome::Running => {
                Err(WorkerExecutorError::CannotCancelRunningInvocation)
            }
        },
    };
    cancelled.map(invocation_handle_success::Result::Cancelled)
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

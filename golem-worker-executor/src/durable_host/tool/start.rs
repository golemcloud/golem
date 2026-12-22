// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

//! Independent tool invocation admission. Completed replay rebuilds the handle and its input
//! source; incomplete acceptance uses the original activation, input and durable call key.

use super::*;
use crate::durable_host::concurrent::{
    AccessClaimOptions, AccessPermissionCheck, AccessorContext, CallReplayOutcome,
    DeferredCallReplayOutcome,
};
use crate::durable_host::rpc::{
    InvocationEntry, add_rpc_error_retry_properties, classify_rpc_error, permanent_refusal,
    rpc_retry_floor,
};
use crate::durable_host::runtime_image::resources::PushResource;
use crate::durable_host::with_import_access;
use crate::services::rpc::RpcError;
use crate::workerctx::InvocationContextManagement;
use golem_api_grpc::proto::golem::worker::{
    AgentInvocationMode, ExternalToolInvocation, InvocationStart,
};
use golem_common::base_model::InvocationAncestors;
use golem_common::model::oplog::host_functions::{
    GolemToolRpcSchedule, GolemToolRpcTrigger, GolemToolStartPreparation,
};
use golem_common::model::oplog::types::SerializableDateTime;
use golem_common::model::oplog::{
    HostPayloadPair, HostRequestGolemToolInvoke, HostRequestGolemToolSchedule,
    HostResponseGolemToolInvocationAccepted, HostResponseGolemToolStartPreparation,
};
use golem_common::model::type_id::TypeId;
use golem_common::model::{
    AgentId, IdempotencyKey, InvocationOperation, InvocationOwner, InvocationRequestKey,
    OwnedInvocationId, StandaloneToolInvocation,
};
use golem_common::serialization::{deserialize, serialize};

pub(super) async fn trigger<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    this: Resource<ToolRpcEntry>,
    command_path: Vec<String>,
    input: TypedSchemaValue,
    stdin: Option<Resource<ToolStdinEntry>>,
) -> anyhow::Result<Result<Resource<InvocationEntry>, WitRpcError>> {
    start::<U, Ctx, GolemToolRpcTrigger>(
        accessor,
        this,
        command_path,
        input,
        stdin,
        None,
        |request| request,
        |request| &request.ancestors,
    )
    .await
}

pub(super) async fn schedule<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    this: Resource<ToolRpcEntry>,
    scheduled_time: wasmtime_wasi::p3::bindings::clocks::system_clock::Instant,
    command_path: Vec<String>,
    input: TypedSchemaValue,
) -> anyhow::Result<Result<Resource<InvocationEntry>, WitRpcError>> {
    let scheduled_time = crate::wasi_oplog::time::record_instant(scheduled_time);
    start::<U, Ctx, GolemToolRpcSchedule>(
        accessor,
        this,
        command_path,
        input,
        None,
        Some(scheduled_time.clone()),
        |invocation| HostRequestGolemToolSchedule {
            invocation,
            scheduled_time,
        },
        |request| &request.invocation.ancestors,
    )
    .await
}

async fn start<U: Send + 'static, Ctx: WorkerCtx, Pair>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    this: Resource<ToolRpcEntry>,
    command_path: Vec<String>,
    input: TypedSchemaValue,
    stdin: Option<Resource<ToolStdinEntry>>,
    scheduled_time: Option<SerializableDateTime>,
    request: impl FnOnce(HostRequestGolemToolInvoke) -> Pair::Req + Send,
    request_ancestors: fn(&Pair::Req) -> &InvocationAncestors,
) -> anyhow::Result<Result<Resource<InvocationEntry>, WitRpcError>>
where
    Pair: HostPayloadPair<Resp = HostResponseGolemToolInvocationAccepted>,
    Pair::Req: TryFrom<golem_common::model::oplog::HostRequest, Error = String>,
{
    reserve_invocation_id_before_await(accessor, accessor.getter())?;
    let rpc = tool_rpc_resource(accessor, &this)?;
    accessor
        .with(|mut access| access.get().await_quota_snapshots(&input.value))
        .await;
    let input = match accessor.with(|mut access| decode_typed_tool_value(input, access.get())) {
        Ok(input) => input,
        Err(error) => {
            return Ok(Err(WitRpcError::ProtocolError(format!(
                "invalid tool input: {error:?}"
            ))));
        }
    };
    let mut stdin = stdin;
    let has_stdin = stdin.is_some();
    let deadline = scheduled_time
        .as_ref()
        .map(|time| {
            if time.nanoseconds >= 1_000_000_000
                || jiff::Timestamp::new(time.seconds, time.nanoseconds as i32).is_err()
            {
                Err(SerializableToolRpcError::ProtocolError(format!(
                    "invalid schedule datetime: seconds={}, nanoseconds={}",
                    time.seconds, time.nanoseconds,
                )))
            } else {
                Ok(prost_types::Timestamp {
                    seconds: time.seconds,
                    nanos: time.nanoseconds as i32,
                })
            }
        })
        .transpose();
    let prepared = prepare(accessor, &rpc)
        .await?
        .and_then(|(activation, type_id)| {
            call::describe_tool_command(
                activation.effective_definition(),
                &input,
                0,
                command_path.clone(),
                has_stdin,
                false,
                false,
                EntityCallMode::FireAndForget,
            )
            .map(|command| (activation, type_id, command))
        });
    let targets = match &prepared {
        Ok((activation, _, command)) => vec![
            call::tool_permission_target(
                accessor,
                &rpc.tool_name,
                &command_path,
                command.args.clone(),
                activation.effective_definition(),
            )
            .map_err(anyhow::Error::msg)?,
        ],
        Err(_) => Vec::new(),
    };
    let (permission_check, decision) = AccessPermissionCheck::new(Ok(targets));
    let ancestors = with_import_access(accessor, |mut access| {
        if scheduled_time.is_some() {
            InvocationAncestors::default()
        } else {
            access.get().outgoing_ancestors()
        }
    });
    let request = request(HostRequestGolemToolInvoke {
        tool_name: rpc.tool_name.to_string(),
        command_path: command_path.clone(),
        args: Vec::new(),
        input: input.clone(),
        has_stdin,
        ancestors: ancestors.clone(),
    });
    let mut handle = DurableCallSession::<Pair, Cancellable>::start_access_with_agent_authority_and_indexed_request(
        accessor, accessor.getter(), DurableFunctionType::WriteRemote,
        AccessClaimOptions { permission_check: Some(permission_check), ..Default::default() },
        move |_, _| Ok::<_, WorkerExecutorError>((request, None)),
    ).await?;
    let started_live = handle.is_live();
    let denial = decision.await.ok().flatten().and_then(Result::err);
    let key = accessor.with(|mut access| {
        handle
            .idempotency_key_position(access.get())
            .derive(handle.start_index())
    });
    let response = 'result: {
        if !handle.is_live() {
            match handle
                .replay_access_deferred(accessor, accessor.getter())
                .await?
            {
                DeferredCallReplayOutcome::Replayed(response, delivery) => {
                    if prepared.is_ok()
                        && denial.is_none()
                        && deadline.is_ok()
                        && let Some(stdin) = stdin.take()
                    {
                        super::start_input::materialize(accessor, stdin, &input, &key).await?;
                    }
                    delivery.deliver_at_accessor_terminal(accessor).await?;
                    break 'result response;
                }
                DeferredCallReplayOutcome::Incomplete(live) => handle = live,
            }
        }
        let result = if let Err(error) = prepared {
            Err(RpcError::from(error))
        } else if let Some(denial) = denial {
            Err(RpcError::Denied { details: denial })
        } else if let Err(error) = deadline {
            Err(RpcError::from(error))
        } else {
            let (activation, type_id, _) = prepared.unwrap();
            let ancestors = if started_live {
                ancestors
            } else {
                let recorded = handle
                    .recorded_request_access(accessor, accessor.getter())
                    .await
                    .map_err(|error| handle.trap(error))?;
                request_ancestors(&recorded).clone()
            };
            let mut request = with_import_access(accessor, |mut access| {
                let ctx = access.get();
                start_request(
                    ctx,
                    &rpc.tool_name,
                    type_id,
                    key.clone(),
                    command_path.clone(),
                    &input,
                    &activation,
                    handle.agent_auth_ctx(),
                    &ancestors,
                )
            })
            .map_err(|error| handle.trap(error))?;
            if let Some(stdin) = stdin.take() {
                let (origin, mappings) =
                    super::start_input::materialize(accessor, stdin, &input, &key)
                        .await
                        .map_err(|error| handle.trap(error))?;
                request.origin_invocation = Some(origin);
                request.durable_input_mappings = mappings;
                request.attempt_id = Some(
                    golem_common::model::durable_stream::AttemptId::fresh()
                        .0
                        .into(),
                );
                request.external_tool.as_mut().unwrap().stdin = true;
            }
            request.schedule_at = deadline.unwrap();
            let expected_owner = request.target.clone();
            let request_key: InvocationRequestKey = request
                .request_key
                .clone()
                .unwrap()
                .try_into()
                .map_err(anyhow::Error::msg)?;
            let fresh = request.external_tool.as_ref().unwrap().fresh_owner;
            let result = loop {
                let rpc_service = accessor.with(|mut access| access.get().rpc());
                let result = rpc_service.admit_external_tool(request.clone()).await;
                let mut properties = golem_common::model::RetryProperties::default();
                if let Err(error) = &result {
                    add_rpc_error_retry_properties(error, &mut properties);
                    handle.raise_next_retry_delay_to(rpc_retry_floor(error));
                }
                match handle
                    .try_trigger_retry_or_loop_context(
                        accessor,
                        accessor.getter(),
                        &result,
                        classify_rpc_error,
                        properties,
                    )
                    .await?
                {
                    InternalRetryResult::RetryInternally => continue,
                    InternalRetryResult::Persist => break result,
                }
            };
            match permanent_refusal(&mut handle, result)? {
                Err(error) => Err(error),
                Ok(accepted) => {
                    let target = accepted
                        .agent_id
                        .ok_or_else(|| handle.trap(anyhow!("tool acceptance omitted its owner")))?;
                    let id: golem_common::model::InvocationId = accepted
                        .idempotency_key
                        .ok_or_else(|| {
                            handle.trap(anyhow!("tool acceptance omitted its invocation ID"))
                        })?
                        .into();
                    anyhow::ensure!(
                        expected_owner
                            .as_ref()
                            .and_then(|target| target.target.as_ref())
                            == Some(
                                &golem_api_grpc::proto::golem::worker::agent_target::Target::Id(
                                    target
                                )
                            ),
                        "tool acceptance changed its owner"
                    );
                    let expected = if fresh {
                        StandaloneToolInvocation::for_request(
                            rpc.owner.owner_id.environment_id,
                            &rpc.tool_name,
                            &command_path,
                            &request_key,
                        )
                    } else {
                        request_key
                            .finalize(
                                target.try_into().map_err(anyhow::Error::msg)?,
                                accessor.with(|mut access| {
                                    access
                                        .get()
                                        .public_state
                                        .worker()
                                        .get_initial_worker_metadata()
                                        .fingerprint
                                }),
                                &InvocationOperation::tool_operation(&rpc.tool_name, &command_path),
                            )
                            .id()
                    };
                    anyhow::ensure!(id == expected, "tool acceptance changed its invocation ID");
                    Ok(OwnedInvocationId::new(
                        if fresh {
                            InvocationOwner::Tool(rpc.tool_name.clone())
                        } else {
                            InvocationOwner::Agent(target.try_into().map_err(anyhow::Error::msg)?)
                        },
                        id,
                    ))
                }
            }
        };
        handle
            .complete_access(
                accessor,
                accessor.getter(),
                HostResponseGolemToolInvocationAccepted {
                    result: result.map_err(Into::into),
                },
            )
            .await?
    };
    if let Some(stdin) = stdin {
        accessor.with(|mut access| access.get().table().delete(stdin))?;
    }
    accessor.with(|mut access| match response.result {
        Ok(id) => Ok(Ok(access
            .get()
            .table()
            .push_resource(InvocationEntry { id })?)),
        Err(error) => Ok(Err(RpcError::from(error).into_wit(access.get()))),
    })
}

async fn prepare<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    rpc: &ToolRpcEntry,
) -> anyhow::Result<Result<(ToolActivationSnapshot, TypeId), SerializableToolRpcError>> {
    let mut context = AccessorContext::new(accessor, accessor.getter());
    let mut handle = DurableCallSession::<GolemToolStartPreparation, NotCancellable>::start_access_with_agent_authority(
        accessor, accessor.getter(), DurableFunctionType::ReadRemote,
        HostRequestGolemToolGetTool { name: rpc.tool_name.to_string() },
    ).await?;
    let response = 'result: {
        if !handle.is_live() {
            match handle.replay_context(&mut context).await? {
                CallReplayOutcome::Replayed(response) => break 'result response,
                CallReplayOutcome::Incomplete(live) => handle = live,
            }
        }
        let owner = accessor.with(|mut access| access.get().tool_binding_owner())?;
        let activation = loop {
            let result = call::resolve_tool_activation(accessor, rpc, &owner).await;
            match handle
                .try_trigger_retry_or_loop_context(
                    accessor,
                    accessor.getter(),
                    &result,
                    classify_tool_discovery_error,
                    Default::default(),
                )
                .await?
            {
                InternalRetryResult::RetryInternally => continue,
                InternalRetryResult::Persist => break result,
            }
        }
        .map_err(|error| handle.trap(anyhow!(error.to_string())))?;
        let activation = if matches!(owner, ToolBindingOwner::ComponentBaseline { .. }) {
            match activation {
                ToolActivationOutcome::Ready(activation) => {
                    let (service, consumer) = accessor.with(|mut access| {
                        let ctx = access.get();
                        (
                            ctx.state.environment_state_service.clone(),
                            ctx.owner_environment_identity().clone(),
                        )
                    });
                    let deployment = service
                        .get_tool_deployment_state_at_revision(
                            rpc.owner.owner_id.environment_id,
                            activation.registered_tool.deployment_revision,
                        )
                        .await
                        .map_err(|error| handle.trap(anyhow!(error.to_string())))?;
                    service
                        .resolve_fresh_tool_activation(
                            &deployment,
                            &consumer,
                            &rpc.tool_name,
                            handle.agent_auth_ctx(),
                        )
                        .await
                        .map_err(|error| handle.trap(anyhow!(error.to_string())))?
                        .1
                }
                refusal => refusal,
            }
        } else {
            activation
        };
        let result = match activation {
            ToolActivationOutcome::Ready(activation) => {
                let service = accessor
                    .with(|mut access| access.get().state.environment_state_service.clone());
                let type_id = service
                    .resolve_tool_type_id(rpc.owner.owner_id.environment_id, &rpc.tool_name)
                    .await
                    .map_err(|error| handle.trap(anyhow!(error.to_string())))?
                    .ok_or_else(|| handle.trap(anyhow!("registered tool has no stable type ID")))?;
                Ok(serialize(&(*activation, type_id)).map_err(anyhow::Error::msg)?)
            }
            ToolActivationOutcome::NotBound => Err(SerializableToolRpcError::Denied(
                "tool is not bound to the caller".into(),
            )),
            ToolActivationOutcome::NotRegistered => Err(SerializableToolRpcError::NotFound(
                "tool is not registered".into(),
            )),
        };
        handle
            .complete(
                &mut context,
                HostResponseGolemToolStartPreparation { result },
            )
            .await?
    };
    match response.result {
        Ok(bytes) => Ok(Ok(deserialize(&bytes).map_err(anyhow::Error::msg)?)),
        Err(error) => Ok(Err(error)),
    }
}

fn start_request<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    tool: &ToolName,
    type_id: TypeId,
    key: IdempotencyKey,
    command_path: Vec<String>,
    input: &ModelTypedSchemaValue,
    activation: &ToolActivationSnapshot,
    auth: &golem_service_base::model::auth::AuthCtx,
    ancestors: &InvocationAncestors,
) -> anyhow::Result<InvocationStart> {
    let environment = ctx.state.owned_agent_id.environment_id;
    let request_key = InvocationRequestKey::Internal(key.clone());
    let hosted = matches!(ctx.owner_context(), ResolvedOwnerContext::Agent(_));
    let standalone_id =
        StandaloneToolInvocation::for_request(environment, tool, &command_path, &request_key);
    let owner = if hosted {
        *ctx.agent_id()
    } else {
        AgentId::standalone_tool_invocation(environment, type_id, standalone_id)
    };
    let span = ctx.state.invocation_state().current_span_id.clone();
    Ok(InvocationStart {
        target: Some(golem_api_grpc::proto::golem::worker::AgentTarget {
            target: Some(
                golem_api_grpc::proto::golem::worker::agent_target::Target::Id(owner.into()),
            ),
        }),
        environment_id: Some(environment.into()),
        idempotency_key: Some(
            if hosted {
                key
            } else {
                IdempotencyKey::from_uuid(standalone_id.0)
            }
            .into(),
        ),
        request_key: Some(request_key.into()),
        requires_own_record: true,
        expected_callee_fingerprint: hosted.then(|| {
            ctx.public_state
                .worker()
                .get_initial_worker_metadata()
                .fingerprint
                .0
                .into()
        }),
        mode: AgentInvocationMode::Schedule as i32,
        component_owner_account_id: Some(ctx.created_by().into()),
        caller: Some(ctx.outgoing_caller()?.into()),
        ancestors: Some(ancestors.into()),
        auth_ctx: Some(auth.clone().into()),
        context: Some(golem_api_grpc::proto::golem::worker::InvocationContext {
            parent: Some((*ctx.agent_id()).into()),
            tracing: Some(ctx.clone_as_inherited_stack(&span).into()),
            env: Default::default(),
        }),
        external_tool: Some(ExternalToolInvocation {
            tool_name: tool.to_string(),
            command_path,
            input: Some(input.clone().try_into().map_err(anyhow::Error::msg)?),
            expected_deployment_revision: Some(
                activation.registered_tool.deployment_revision.get(),
            ),
            fresh_owner: !hosted,
            admitted_activation: if hosted {
                None
            } else {
                Some(
                    serialize(&(ctx.owner_environment_identity(), activation))
                        .map_err(anyhow::Error::msg)?,
                )
            },
            ..Default::default()
        }),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use crate::services::rpc::RpcError;
    use golem_common::model::oplog::payload::types::{
        SerializableCustomToolError, SerializableRpcError, SerializableToolError,
    };
    use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue};
    use test_r::test;

    #[test]
    fn tool_start_preserves_rpc_error_categories_and_details() {
        let details = "original details".to_string();
        let cases = [
            (
                RpcError::ProtocolError {
                    details: details.clone(),
                },
                SerializableRpcError::ProtocolError {
                    details: details.clone(),
                },
            ),
            (
                RpcError::Denied {
                    details: details.clone(),
                },
                SerializableRpcError::Denied {
                    details: details.clone(),
                },
            ),
            (
                RpcError::NotFound {
                    details: details.clone(),
                },
                SerializableRpcError::NotFound {
                    details: details.clone(),
                },
            ),
            (
                RpcError::RemoteInternalError {
                    details: details.clone(),
                },
                SerializableRpcError::RemoteInternalError {
                    details: details.clone(),
                },
            ),
            (
                RpcError::ResourceExhausted {
                    details: details.clone(),
                },
                SerializableRpcError::ResourceExhausted {
                    details: details.clone(),
                },
            ),
            (
                RpcError::ReentrantCall {
                    details: details.clone(),
                },
                SerializableRpcError::ReentrantCall {
                    details: details.clone(),
                },
            ),
            (
                RpcError::Cancelled {
                    details: details.clone(),
                },
                SerializableRpcError::Cancelled { details },
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(SerializableRpcError::from(error), expected);
        }
    }

    #[test]
    fn tool_start_preserves_every_tool_error_and_typed_custom_payload() {
        let errors = [
            SerializableToolError::InvalidToolName("tool".to_string()),
            SerializableToolError::InvalidCommandPath(vec!["command".to_string()]),
            SerializableToolError::InvalidInput("input".to_string()),
            SerializableToolError::ConstraintViolation("constraint".to_string()),
            SerializableToolError::InvalidResult("result".to_string()),
            SerializableToolError::CustomError(Box::new(SerializableCustomToolError {
                name: "declared-error".to_string(),
                payload: TypedSchemaValue::new(
                    SchemaGraph::anonymous(SchemaType::string()),
                    SchemaValue::String("custom details".to_string()),
                ),
            })),
        ];
        for error in errors {
            assert_eq!(
                SerializableRpcError::from(RpcError::RemoteToolError {
                    error: Box::new(error.clone())
                }),
                SerializableRpcError::RemoteToolError {
                    error: Box::new(error)
                },
            );
        }
    }

    #[test]
    fn tool_start_keeps_shared_invocation_errors() {
        for error in [
            RpcError::RemoteAgentError {
                error: Box::new(golem_common::model::agent::AgentError::InvalidInput(
                    "agent-only error".to_string(),
                )),
            },
            RpcError::Conflict {
                details: "key conflict".to_string(),
            },
            RpcError::CannotCancelRunning {
                details: "already running".to_string(),
            },
        ] {
            let details = error.to_string();
            assert_eq!(
                RpcError::from(SerializableRpcError::from(error)).to_string(),
                details
            );
        }
    }
}

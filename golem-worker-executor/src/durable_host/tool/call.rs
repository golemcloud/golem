// Copyright 2024-2025 Golem Cloud
//
// Licensed under the Golem Source License v1.0 (the "License");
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

use super::ToolAccess;
use super::{
    AcceptedToolCall, Accessor, AccountEmail, AgentEntity, ApplicationName, Arc, AtomicBool,
    AuthorizedToolCall, ClassifiedHostError, DurableWorkerCtx, EntityCallMode,
    EntityInvocationDescriptor, EntityInvocationDurability, EntityInvocationKeyContext,
    EntityInvocationPlanReference, EnvOverlay, EnvironmentName, GolemSpecificWasmTrap,
    GuestCallSettlementError, HasSelf, HostFailureKind, HostRequestGolemToolInvocationRejected,
    ModelTypedSchemaValue, NamedToolErrorSchema, NativeToolTask, Ordering, PreparedToolCall,
    Resource, SchemaType, SerializableToolError, SerializableToolRpcError, StoreContextMut, Tool,
    ToolActivationOutcome, ToolActivationSnapshot, ToolBindingOwner, ToolCallAuthority,
    ToolCallCaching, ToolCallDispatch, ToolCallPreparation, ToolCallStdin, ToolCallTarget,
    ToolDiscoveryError, ToolInputDecodeFailure, ToolInvocationAttempt, ToolInvocationDescriptor,
    ToolInvocationReplayOutcome, ToolInvokeResponse, ToolName, ToolOutputContract, ToolOutputEntry,
    ToolOwnerPattern, ToolRpcEntry, ToolRpcOwnerContext, ToolStdinEntry, TypedSchemaValue,
    UnderlyingToolEntry, WorkerCtx, WorkerExecutorError, admit_tool_response_secret_holds, anyhow,
    authorize_live_permissions_at_serialized_access, classify_tool_discovery_error,
    cleanup_failed_tool_dispatch, close_stdin, decode_tool_terminal, decode_typed_tool_value,
    durability, join_or_park_at_runtime_shutdown, mcp, oneshot, operation,
    record_tool_rejection_access, reject_output, resolve_tool_command, run_guest_call_settled,
    tool_target, validate_stream_attachments,
};
use crate::durable_host::attribution::with_import_access;
use golem_common::model::caller::Caller;
use golem_common::model::card::{RequestAuthority, ToolArgPattern, ToolInvocationValue};

impl UnderlyingToolEntry {
    pub(crate) fn new(
        position: crate::durable_host::entity::ResolvedEntityInvocationPosition,
    ) -> Self {
        Self {
            position,
            revoked: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn revoke(&self) {
        self.revoked.store(true, Ordering::Release);
    }

    pub(super) fn next_definition(&self) -> anyhow::Result<&Tool> {
        match self.position.layer() {
            golem_common::model::entity::EntityInvocationPlanLayer::Middleware {
                next_effective_definition,
                ..
            } => Ok(next_effective_definition),
            golem_common::model::entity::EntityInvocationPlanLayer::Tool { .. } => {
                Err(anyhow!("the terminal tool layer has no underlying tool"))
            }
        }
    }

    pub(super) fn admit(&self) -> anyhow::Result<()> {
        (!self.revoked.load(Ordering::Acquire))
            .then_some(())
            .ok_or_else(|| anyhow!("underlying-tool capability is no longer active"))
    }
}

pub(super) fn caller_tool_owner(
    account: &AccountEmail,
    application: &ApplicationName,
    environment: &EnvironmentName,
    tool_name: &ToolName,
) -> ToolOwnerPattern {
    ToolOwnerPattern::Tool {
        account: account.clone(),
        application: application.clone(),
        environment: environment.clone(),
        tool: tool_name.to_string(),
    }
}

pub(super) fn tool_permission_target<Ctx: WorkerCtx>(
    accessor: &impl ToolAccess<Ctx>,
    tool_name: &ToolName,
    command_path: &[String],
    args: Vec<ToolArgPattern<ToolInvocationValue>>,
    definition: &Tool,
) -> Result<
    golem_common::model::card::PermissionTarget,
    crate::durable_host::authorization::targets::TargetError,
> {
    accessor.with_tool(|mut access| {
        let consumer = access.get().owner_environment_identity();
        let owner = caller_tool_owner(
            &consumer.account_email,
            &consumer.application_name,
            &consumer.environment_name,
            tool_name,
        );
        let path = command_path.iter().map(String::as_str).collect::<Vec<_>>();
        tool_target(owner, &path, args, Some(definition))
    })
}

impl ToolCallTarget {
    pub(super) fn tool_name(&self) -> anyhow::Result<ToolName> {
        match self {
            Self::Ambient(rpc) => Ok(rpc.tool_name.clone()),
            Self::Underlying(underlying) => match underlying
                .position
                .plan()
                .layer((underlying.position.plan().len() - 1) as u32)
                .map_err(anyhow::Error::msg)?
                .activation()
                .entity()
            {
                AgentEntity::Tool(name) => Ok(name),
                AgentEntity::ToolMiddleware(_) => {
                    Err(anyhow!("middleware plan has no terminal tool"))
                }
            },
        }
    }
}

pub(super) fn tool_rpc_for_current_owner<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    tool_name: ToolName,
) -> anyhow::Result<ToolRpcEntry> {
    Ok(ToolRpcEntry {
        tool_name,
        owner: ToolRpcOwnerContext {
            owner_id: ctx.state.owned_agent_id.clone(),
        },
    })
}

pub(super) fn tool_rpc_resource<U, Ctx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    resource: &Resource<ToolRpcEntry>,
) -> anyhow::Result<ToolRpcEntry>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
{
    accessor.with(|mut access| Ok(access.get().table().get(resource)?.clone()))
}

pub(super) async fn read_tool_attempt<U, Ctx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    target: ToolCallTarget,
    input: TypedSchemaValue,
) -> anyhow::Result<ToolInvocationAttempt>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
{
    let (parent, attempt_ordinal, key_context, quota_snapshots) =
        with_import_access(accessor, |mut access| {
            let ctx = access.get();
            if let ToolCallTarget::Ambient(rpc) = &target
                && ctx.state.owned_agent_id != rpc.owner.owner_id
            {
                return Err(anyhow!(
                    "tool RPC resource belongs to a different owner runtime"
                ));
            }
            if let ToolCallTarget::Underlying(underlying) = &target {
                underlying.admit()?;
                underlying
                    .position
                    .next_reference()
                    .ok_or_else(|| anyhow!("underlying-tool has no next chain layer"))?;
            }
            let (parent, attempt_ordinal) = next_tool_attempt_ordinal(ctx)?;
            let key_context = EntityInvocationKeyContext::capture(ctx, attempt_ordinal)?;
            Ok((
                parent,
                attempt_ordinal,
                key_context,
                ctx.await_quota_snapshots(&input.value),
            ))
        })?;
    quota_snapshots.await;
    Ok(ToolInvocationAttempt {
        target,
        input: with_import_access(accessor, |mut access| {
            decode_typed_tool_value(input, access.get())
        }),
        rejection: None,
        key_context,
        parent,
        attempt_ordinal,
        invocation_id: crate::durable_host::concurrent::InvocationIdSource::GuestImport,
    })
}

pub(super) fn next_tool_attempt_ordinal<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
) -> anyhow::Result<(crate::worker::owner_lane::OwnerInvocationId, u64)> {
    let parent = ctx.owner_invocation_id()?;
    let next = ctx
        .state
        .invocation_state_mut()
        .tool_invocation_attempt_ordinals
        .entry(parent.clone())
        .or_default();
    let ordinal = *next;
    *next = next
        .checked_add(1)
        .ok_or_else(|| anyhow!("tool invocation attempt ordinal overflow"))?;
    Ok((parent, ordinal))
}

pub(super) fn describe_tool_command(
    definition: &Tool,
    input: &ModelTypedSchemaValue,
    attempt_ordinal: u64,
    command_path: Vec<String>,
    has_stdin: bool,
    has_stdout: bool,
    has_stderr: bool,
    call_mode: EntityCallMode,
) -> Result<ToolInvocationDescriptor, SerializableToolRpcError> {
    let command = resolve_tool_command(definition, &command_path, input)
        .map_err(|error| SerializableToolRpcError::RemoteToolError(Box::new(error)))?;
    validate_stream_attachments(
        &command,
        &command_path,
        has_stdin,
        has_stdout,
        has_stderr,
        call_mode,
    )?;
    let declares_stdout = command.stdout_required.is_some();
    let declares_stderr = command.stderr_required.is_some();
    let body = definition.commands.nodes[command.command_index]
        .body
        .as_ref()
        .expect("a resolved command has a body");
    Ok(ToolInvocationDescriptor {
        attempt_ordinal,
        command_path,
        args: command.args,
        has_stdin,
        has_stdout,
        declares_stdout,
        has_stderr,
        declares_stderr,
        output_contract: ToolOutputContract {
            result: body
                .result
                .as_ref()
                .map(|result| golem_common::schema::SchemaGraph {
                    defs: golem_common::schema::agent::reachable_defs(
                        &definition.schema,
                        &result.type_,
                    ),
                    root: result.type_.clone(),
                }),
            errors: body
                .errors
                .iter()
                .map(|error| NamedToolErrorSchema {
                    name: error.name.clone(),
                    payload: golem_common::schema::SchemaGraph {
                        defs: definition.schema.defs.clone(),
                        root: error
                            .payload
                            .clone()
                            .unwrap_or_else(|| SchemaType::tuple(Vec::new())),
                    },
                })
                .collect(),
        },
    })
}

pub(super) fn rejected_tool_call(
    tool_name: &ToolName,
    attempt_ordinal: u64,
    command_path: &[String],
    input: Option<ModelTypedSchemaValue>,
    input_decode_failure: Option<ToolInputDecodeFailure>,
    has_stdin: bool,
    has_stdout: bool,
    has_stderr: bool,
    call_mode: EntityCallMode,
    error: SerializableToolRpcError,
    stdin: Option<ToolCallStdin>,
) -> ToolCallPreparation {
    ToolCallPreparation::Rejected {
        request: Box::new(HostRequestGolemToolInvocationRejected {
            attempt_ordinal,
            tool_name: tool_name.to_string(),
            command_path: command_path.to_vec(),
            input,
            input_decode_failure,
            has_stdin,
            has_stdout,
            has_stderr,
            call_mode,
            error,
        }),
        stdin,
    }
}

pub async fn resolve_tool_activation<Ctx: WorkerCtx>(
    accessor: &impl ToolAccess<Ctx>,
    rpc: &ToolRpcEntry,
    binding_owner: &ToolBindingOwner,
) -> Result<ToolActivationOutcome, ToolDiscoveryError> {
    use crate::services::environment_state::{
        get_tool_activation_from_deployment, tool_activation_from_mcp,
    };
    use golem_common::model::mcp_import::McpImportSource;

    crate::durable_host::call_coordinator::process_pending_replay_events_access(
        accessor,
        accessor.getter(),
    )
    .await
    .map_err(ToolDiscoveryError::Retrieval)?;
    let (service, consumer, standalone) = accessor.with_tool(|mut access| {
        let ctx = access.get();
        (
            ctx.state.environment_state_service.clone(),
            ctx.owner_environment_identity().clone(),
            ctx.standalone_tool_pin(),
        )
    });
    let deployment = if let Some(pin) = standalone {
        if !pin
            .activation
            .registered_tool
            .configuration
            .tools
            .contains(&rpc.tool_name)
        {
            return Ok(ToolActivationOutcome::NotBound);
        }
        let deployment = service
            .get_current_tool_deployment_state(rpc.owner.owner_id.environment_id)
            .await?;
        let Some(deployment) = deployment else {
            return Ok(ToolActivationOutcome::NotRegistered);
        };
        return deployment
            .declaration_activation(&rpc.tool_name, binding_owner)
            .map(|activation| {
                activation
                    .map(|activation| ToolActivationOutcome::Ready(Box::new(activation)))
                    .unwrap_or(ToolActivationOutcome::NotRegistered)
            })
            .map_err(|details| ToolDiscoveryError::InconsistentSnapshot { details });
    } else {
        let owner = accessor
            .with_tool(|mut access| access.get().require_owner_component_metadata().cloned())
            .map_err(ToolDiscoveryError::Retrieval)?;
        service
            .get_live_tool_deployment_state(
                rpc.owner.owner_id.environment_id,
                owner.id,
                owner.revision,
            )
            .await?
    };
    let fixed =
        get_tool_activation_from_deployment(deployment.as_deref(), binding_owner, &rpc.tool_name)?;
    if !matches!(fixed, ToolActivationOutcome::NotRegistered) {
        return Ok(fixed);
    }
    let Some(deployment) = deployment.filter(|deployment| !deployment.mcp_imports.is_empty())
    else {
        return Ok(fixed);
    };
    let auth = crate::durable_host::call_coordinator::agent_auth_ctx_at_serialized_access(
        accessor,
        accessor.getter(),
    )
    .await?;
    for index in 0..deployment.mcp_imports.len() {
        let source = McpImportSource {
            environment_id: rpc.owner.owner_id.environment_id,
            deployment_revision: deployment.deployment_revision,
            import_index: index.try_into().map_err(|_| {
                ToolDiscoveryError::InconsistentSnapshot {
                    details: "too many MCP imports".into(),
                }
            })?,
            upstream_tool_name: String::new(),
        };
        let observation = service
            .resolve_mcp_import(&source, &auth, false)
            .await
            .map_err(ToolDiscoveryError::Mcp)?;
        if let Some(tool) = observation
            .tools
            .into_iter()
            .find(|tool| tool.definition.name() == Some(rpc.tool_name.as_str()))
        {
            let binding_owner = binding_owner.clone();
            let deployment = deployment.clone();
            return join_or_park_at_runtime_shutdown(tokio::task::spawn_blocking(move || {
                tool_activation_from_mcp(
                    source,
                    observation.protocol_version,
                    tool,
                    &deployment,
                    &consumer,
                    &binding_owner,
                )
                .map(|activation| ToolActivationOutcome::Ready(Box::new(activation)))
            }))
            .await
            .map_err(|error| {
                ToolDiscoveryError::Retrieval(WorkerExecutorError::runtime(error.to_string()))
            })?;
        }
    }
    Ok(ToolActivationOutcome::NotRegistered)
}

pub async fn prepare_tool_call<Ctx: WorkerCtx>(
    accessor: &impl ToolAccess<Ctx>,
    attempt: ToolInvocationAttempt,
    command_path: Vec<String>,
    stdin: Option<ToolCallStdin>,
    stdout_requested: bool,
    stderr_requested: bool,
    call_mode: EntityCallMode,
    pinned_activation: Option<Arc<ToolActivationSnapshot>>,
    caller: Caller,
    env_overlay: &EnvOverlay,
    client_authority: Option<RequestAuthority>,
) -> anyhow::Result<ToolCallPreparation> {
    crate::durable_host::call_coordinator::process_pending_replay_events_access(
        accessor,
        accessor.getter(),
    )
    .await?;
    let has_stdin = stdin.is_some();
    let ToolInvocationAttempt {
        target,
        input,
        rejection,
        key_context: _,
        parent,
        attempt_ordinal,
        invocation_id: _,
    } = attempt;
    let externally_admitted =
        pinned_activation.is_some() && matches!(&target, ToolCallTarget::Ambient(_));
    let tool_name = target.tool_name()?;
    let call_authority = match &target {
        ToolCallTarget::Underlying(_) => {
            let layer = accessor.with_tool(|mut access| access.get().entity_tool_operation());
            ToolCallAuthority::NextLayer(ToolCallCaching::start_next_layer_call(layer.as_ref()))
        }
        ToolCallTarget::Ambient(_) if externally_admitted => {
            ToolCallAuthority::Client(client_authority)
        }
        ToolCallTarget::Ambient(_) => ToolCallAuthority::CallingCode,
    };
    let input = match input {
        Ok(input) => input,
        Err(error) => {
            return Ok(rejected_tool_call(
                &tool_name,
                attempt_ordinal,
                &command_path,
                None,
                Some(error),
                has_stdin,
                stdout_requested,
                stderr_requested,
                call_mode,
                SerializableToolRpcError::RemoteToolError(Box::new(
                    SerializableToolError::InvalidInput(match error {
                        ToolInputDecodeFailure::InvalidSchemaGraph => {
                            "invalid typed input schema graph".to_string()
                        }
                        ToolInputDecodeFailure::InvalidSchemaValue => {
                            "invalid typed input schema value".to_string()
                        }
                    }),
                )),
                stdin,
            ));
        }
    };

    if let Some(error) = rejection {
        return Ok(rejected_tool_call(
            &tool_name,
            attempt_ordinal,
            &command_path,
            Some(input),
            None,
            has_stdin,
            stdout_requested,
            stderr_requested,
            call_mode,
            error,
            stdin,
        ));
    }

    let (effective_definition, activation, plan) = match &target {
        ToolCallTarget::Ambient(rpc) => {
            let binding_owner =
                accessor.with_tool(|mut access| access.get().tool_binding_owner())?;
            let activation_snapshot = if let Some(activation) = pinned_activation {
                (*activation).clone()
            } else {
                match resolve_tool_activation(accessor, rpc, &binding_owner).await {
                    Ok(ToolActivationOutcome::Ready(activation)) => *activation,
                    Ok(ToolActivationOutcome::NotBound) => {
                        return Ok(rejected_tool_call(
                            &tool_name,
                            attempt_ordinal,
                            &command_path,
                            Some(input),
                            None,
                            has_stdin,
                            stdout_requested,
                            stderr_requested,
                            call_mode,
                            SerializableToolRpcError::Denied(format!(
                                "tool '{}' is not bound to owner '{binding_owner:?}'",
                                rpc.tool_name
                            )),
                            stdin,
                        ));
                    }
                    Ok(ToolActivationOutcome::NotRegistered) => {
                        return Ok(rejected_tool_call(
                            &tool_name,
                            attempt_ordinal,
                            &command_path,
                            Some(input),
                            None,
                            has_stdin,
                            stdout_requested,
                            stderr_requested,
                            call_mode,
                            SerializableToolRpcError::NotFound(format!(
                                "tool '{}' is not registered",
                                rpc.tool_name
                            )),
                            stdin,
                        ));
                    }
                    Err(ToolDiscoveryError::Mcp(
                        golem_service_base::clients::registry::RegistryServiceError::LimitExceeded(
                            _,
                        ),
                    )) => {
                        return Err(
                            GolemSpecificWasmTrap::WorkerMonthlyHttpCallBudgetExhausted.into()
                        );
                    }
                    Err(ToolDiscoveryError::Mcp(error))
                        if matches!(
                            classify_tool_discovery_error(&ToolDiscoveryError::Mcp(error.clone())),
                            HostFailureKind::Permanent
                        ) =>
                    {
                        return Ok(rejected_tool_call(
                            &tool_name,
                            attempt_ordinal,
                            &command_path,
                            Some(input),
                            None,
                            has_stdin,
                            stdout_requested,
                            stderr_requested,
                            call_mode,
                            mcp::registry_failure(&error),
                            stdin,
                        ));
                    }
                    Err(error) => {
                        return Err(anyhow::Error::new(ClassifiedHostError {
                            kind: classify_tool_discovery_error(&error),
                            message: error.to_string(),
                        }));
                    }
                }
            };
            let plan = activation_snapshot.runtime_plan().map_err(|error| {
                let error = ToolDiscoveryError::InconsistentSnapshot { details: error };
                anyhow::Error::new(ClassifiedHostError {
                    kind: classify_tool_discovery_error(&error),
                    message: error.to_string(),
                })
            })?;
            let activation = Arc::new(
                plan.layer(0)
                    .expect("runtime plan is non-empty")
                    .activation()
                    .clone(),
            );
            (
                activation_snapshot.effective_definition().clone(),
                activation,
                EntityInvocationPlanReference::Root { plan },
            )
        }
        ToolCallTarget::Underlying(underlying) => {
            let next_reference = underlying
                .position
                .next_reference()
                .ok_or_else(|| anyhow!("underlying-tool has no next chain layer"))?;
            let definition = underlying.next_definition()?.clone();
            let activation = Arc::new(
                underlying
                    .position
                    .plan()
                    .layer(underlying.position.position() + 1)
                    .map_err(anyhow::Error::msg)?
                    .activation()
                    .clone(),
            );
            (definition, activation, next_reference)
        }
    };

    let descriptor = match describe_tool_command(
        &effective_definition,
        &input,
        attempt_ordinal,
        command_path.clone(),
        has_stdin,
        stdout_requested,
        stderr_requested,
        call_mode,
    ) {
        Ok(descriptor) => descriptor,
        Err(error) => {
            return Ok(rejected_tool_call(
                &tool_name,
                attempt_ordinal,
                &command_path,
                Some(input),
                None,
                has_stdin,
                stdout_requested,
                stderr_requested,
                call_mode,
                error,
                stdin,
            ));
        }
    };

    // External roots carry their admitted activation; body authority does not need self-Invoke.
    // Guest and Underlying calls still require authority for the projected command and arguments.
    let permission_target = tool_permission_target(
        accessor,
        &tool_name,
        &command_path,
        descriptor.args.clone(),
        &effective_definition,
    );
    let permission_target = match permission_target {
        Ok(target) => target,
        Err(error) => {
            return Ok(rejected_tool_call(
                &tool_name,
                attempt_ordinal,
                &command_path,
                Some(input),
                None,
                has_stdin,
                stdout_requested,
                stderr_requested,
                call_mode,
                SerializableToolRpcError::ProtocolError(error.to_string()),
                stdin,
            ));
        }
    };
    let permit = if externally_admitted {
        None
    } else {
        match authorize_live_permissions_at_serialized_access(
            accessor,
            accessor.getter(),
            &[permission_target],
        )
        .await?
        {
            Ok(permit) => Some(permit),
            Err(error) => {
                return Ok(rejected_tool_call(
                    &tool_name,
                    attempt_ordinal,
                    &command_path,
                    Some(input),
                    None,
                    has_stdin,
                    stdout_requested,
                    stderr_requested,
                    call_mode,
                    SerializableToolRpcError::Denied(error.to_string()),
                    stdin,
                ));
            }
        }
    };

    // Authorization may await, and the middleware handler can return in the meantime. The
    // capability must still be active when the child operation is registered, which is the
    // admission point; a use that loses this race is rejected, never admitted after revocation.
    if let ToolCallTarget::Underlying(underlying) = &target
        && let Err(error) = underlying.admit()
    {
        return Ok(rejected_tool_call(
            &tool_name,
            attempt_ordinal,
            &command_path,
            Some(input),
            None,
            has_stdin,
            stdout_requested,
            stderr_requested,
            call_mode,
            SerializableToolRpcError::Denied(error.to_string()),
            stdin,
        ));
    }

    let (layers, position) = match (&plan, &target) {
        (EntityInvocationPlanReference::Root { plan }, _) => (plan, 0),
        (_, ToolCallTarget::Underlying(underlying)) => (
            underlying.position.plan().as_ref(),
            underlying.position.position() + 1,
        ),
        _ => {
            return Err(anyhow!(
                "an ambient tool call starts at the root of its plan"
            ));
        }
    };
    let operation = accessor.with_tool(|mut access| {
        let ctx = access.get();
        let call = AuthorizedToolCall {
            plan: layers,
            position,
            definition: &effective_definition,
            tool_name: &tool_name,
            descriptor: &descriptor,
            input: &input,
            env_overlay,
            caller: &caller,
        };
        if externally_admitted {
            ctx.state.invocation_state_mut().reads_with_tool = call.is_read_only();
        }
        let caching = Arc::new(ToolCallCaching::of_call(ctx, call, call_authority));
        ctx.owner_execution
            .tool_operations()
            .create(operation::OwnerToolOperationContext {
                parent,
                call_mode,
                activation,
                caller,
                descriptor: EntityInvocationDescriptor::Tool(descriptor),
                input,
                caching,
            })
    });
    if operation.is_rejected() {
        return Err(anyhow!(
            "owner generation was fenced before tool operation registration"
        ));
    }

    Ok(ToolCallPreparation::Ready(PreparedToolCall {
        stdin,
        permit,
        operation,
        plan,
        parent_position: match target {
            ToolCallTarget::Underlying(underlying) => Some(underlying.position.clone()),
            _ => None,
        },
    }))
}

pub async fn dispatch_tool_attempt<Ctx: WorkerCtx>(
    accessor: &impl ToolAccess<Ctx>,
    attempt: ToolInvocationAttempt,
    command_path: Vec<String>,
    stdin: Option<ToolCallStdin>,
    has_stdout: bool,
    has_stderr: bool,
    call_mode: EntityCallMode,
    pinned_activation: Option<Arc<ToolActivationSnapshot>>,
    caller: Caller,
    env_overlay: Option<EnvOverlay>,
    client_authority: Option<RequestAuthority>,
) -> anyhow::Result<ToolCallDispatch> {
    let input = super::endpoints::ToolAdmissionInput::new(accessor, attempt.input.as_ref().ok());
    let result = dispatch_tool_attempt_inner(
        accessor,
        attempt,
        command_path,
        stdin,
        has_stdout,
        has_stderr,
        call_mode,
        pinned_activation,
        caller,
        env_overlay,
        client_authority,
    )
    .await;
    if matches!(&result, Ok(ToolCallDispatch::Accepted(_))) {
        input.disarm();
    }
    result
}

async fn dispatch_tool_attempt_inner<Ctx: WorkerCtx>(
    accessor: &impl ToolAccess<Ctx>,
    attempt: ToolInvocationAttempt,
    command_path: Vec<String>,
    stdin: Option<ToolCallStdin>,
    has_stdout: bool,
    has_stderr: bool,
    call_mode: EntityCallMode,
    pinned_activation: Option<Arc<ToolActivationSnapshot>>,
    caller: Caller,
    env_overlay: Option<EnvOverlay>,
    client_authority: Option<RequestAuthority>,
) -> anyhow::Result<ToolCallDispatch> {
    let invocation_id = attempt.invocation_id;
    if accessor.with_tool(|mut access| !access.get().state.durable_call_is_live()) {
        match EntityInvocationDurability::replay_tool_access(
            accessor,
            accessor.getter(),
            accessor.guest_accessor(),
            attempt.parent.clone(),
            &attempt.key_context,
            invocation_id,
        )
        .await?
        {
            ToolInvocationReplayOutcome::Rejected(response) => {
                return Ok(ToolCallDispatch::Rejected {
                    response: Box::new(decode_tool_terminal(*response, None)?),
                    stdin,
                });
            }
            ToolInvocationReplayOutcome::Accepted(durability) => {
                let durability = *durability;
                let descriptor = durability.operation().clone();
                let input = attempt
                    .input
                    .expect("accepted replay validated the attempt input");
                let operation = accessor.with_tool(|mut access| {
                    access.get().owner_execution.tool_operations().create(
                        operation::OwnerToolOperationContext {
                            parent: durability.parent().clone(),
                            call_mode: durability.call_mode(),
                            activation: durability.scope().activation().clone(),
                            caller: durability.caller().clone(),
                            descriptor,
                            input,
                            caching: Arc::default(),
                        },
                    )
                });
                let operation = operation
                    .accept(durability.scope().invocation_id().clone())
                    .ok_or_else(|| anyhow!("owner generation fenced replayed tool invocation"))?;
                accessor.with_tool(|mut access| {
                    durability::install_cancellation_effect(access.get(), &operation)
                })?;
                return Ok(ToolCallDispatch::Accepted(Box::new(AcceptedToolCall {
                    durability,
                    operation,
                    stdin,
                    graph_registration: None,
                })));
            }
            ToolInvocationReplayOutcome::ReplayEnded => {}
        }
    }

    let parent = attempt.parent.clone();
    let key_context = attempt.key_context.clone();
    // A call from an entity Store passes that Store's overlay on, so every level of a nested call
    // sees the overlay of the invocation that started the chain. The primary Store has no entity
    // scope and passes none.
    let env_overlay = env_overlay.unwrap_or_else(|| {
        accessor.with_tool(|mut access| {
            access
                .get()
                .entity_invocation_scope()
                .map(|scope| scope.env_overlay().clone())
                .unwrap_or_default()
        })
    });
    match prepare_tool_call(
        accessor,
        attempt,
        command_path,
        stdin,
        has_stdout,
        has_stderr,
        call_mode,
        pinned_activation,
        caller,
        &env_overlay,
        client_authority,
    )
    .await?
    {
        ToolCallPreparation::Rejected { request, stdin } => {
            let response = record_tool_rejection_access(
                accessor,
                accessor.getter(),
                accessor.guest_accessor(),
                parent,
                *request,
                invocation_id,
            )
            .await?;
            Ok(ToolCallDispatch::Rejected {
                response: Box::new(decode_tool_terminal(response, None)?),
                stdin,
            })
        }
        ToolCallPreparation::Ready(prepared) => {
            let context = prepared.operation.context();
            let durability = EntityInvocationDurability::start_live_access(
                accessor,
                accessor.getter(),
                accessor.guest_accessor(),
                context.parent.clone(),
                &key_context,
                context.activation.entity(),
                context.caller.clone(),
                context.call_mode,
                context.descriptor.clone(),
                prepared.plan,
                prepared.parent_position,
                context.input.clone(),
                env_overlay,
                invocation_id,
            )
            .await?;
            let operation = prepared
                .operation
                .accept(durability.scope().invocation_id().clone())
                .ok_or_else(|| anyhow!("owner generation fenced tool invocation"))?;
            accessor.with_tool(|mut access| {
                durability::install_cancellation_effect(access.get(), &operation)
            })?;
            let _permit = prepared.permit;
            Ok(ToolCallDispatch::Accepted(Box::new(AcceptedToolCall {
                durability,
                operation,
                stdin: prepared.stdin,
                graph_registration: None,
            })))
        }
    }
}

/// Counts a guest tool admission as tail work without depending on the guest scheduler to keep
/// its task alive. Supported SDK runtimes retain or cancel pending imports before normal task
/// exit; this guard also defends admission ordering for raw-ABI or custom-scheduler guests.
/// Every guest admission entry point holds the returned activity until that handoff, and drops it
/// before awaiting the execution result, which may wait for the parent's end.
pub(super) fn tool_admission_activity<U, Ctx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
) -> crate::durable_host::tail_work::TailActivity
where
    U: Send + 'static,
    Ctx: WorkerCtx,
{
    accessor.with(|mut access| access.get().tail_work_tracker().activity())
}

/// Invokes a component-backed tool directly from the owner invocation driver.
///
/// The activation and optional byte stream mappings are pinned at queue admission. Stream
/// readers are reconstructed from the owner's session journal, not from the client connection.
pub(crate) async fn invoke_external_tool<Ctx: WorkerCtx>(
    store: &mut StoreContextMut<'_, Ctx>,
    activation: Arc<ToolActivationSnapshot>,
    tool_name: ToolName,
    command_path: Vec<String>,
    input: ModelTypedSchemaValue,
    stdin: bool,
    stdout: bool,
    stderr: bool,
    caller: Caller,
    env_overlay: EnvOverlay,
    authority: Option<RequestAuthority>,
) -> Result<anyhow::Result<ToolInvokeResponse>, GuestCallSettlementError> {
    let call = ExternalToolCall {
        activation,
        tool_name,
        command_path,
        input,
        stdin,
        stdout,
        stderr,
        caller,
        env_overlay,
        authority,
    };
    run_guest_call_settled(store, async move |accessor| call.run(accessor).await).await
}

/// The call of a component-backed tool that the owner invocation driver makes for an
/// external-tool invocation.
pub(crate) struct ExternalToolCall {
    pub activation: Arc<ToolActivationSnapshot>,
    pub tool_name: ToolName,
    pub command_path: Vec<String>,
    pub input: ModelTypedSchemaValue,
    pub stdin: bool,
    pub stdout: bool,
    pub stderr: bool,
    pub caller: Caller,
    pub env_overlay: EnvOverlay,
    /// The authority of the client's request.
    pub authority: Option<RequestAuthority>,
}

impl ExternalToolCall {
    /// Runs the tool's body as a store task attributed to the invocation of the running host
    /// code, and gives back its response once the body returned.
    pub(crate) async fn run<Ctx: WorkerCtx>(
        self,
        accessor: &Accessor<Ctx>,
    ) -> anyhow::Result<ToolInvokeResponse> {
        let accessor =
            accessor.with_getter::<HasSelf<DurableWorkerCtx<Ctx>>>(|ctx| ctx.durable_ctx_mut());
        let (task, receiver) = self.into_task();
        let captured = accessor.with(|mut access| access.get().attribution.capture());
        accessor.spawn(async move |accessor| captured.run(task.run(accessor)).await)?;
        receiver
            .await
            .map_err(|_| anyhow!("native tool task ended without a result"))
    }

    /// Runs the tool's body in the calling store task, which runs under the scope of the
    /// external-tool invocation. An error of the body's host code is the error of this call, so
    /// the failure names the tool invocation; like any trap, it still stops every invocation in
    /// flight.
    pub(crate) async fn run_in_task<Ctx: WorkerCtx>(
        self,
        accessor: &Accessor<Ctx>,
    ) -> wasmtime::Result<ToolInvokeResponse> {
        let accessor =
            accessor.with_getter::<HasSelf<DurableWorkerCtx<Ctx>>>(|ctx| ctx.durable_ctx_mut());
        let (task, receiver) = self.into_task();
        task.run(&accessor).await?;
        receiver
            .await
            .map_err(|_| wasmtime::Error::msg("native tool task ended without a result"))
    }

    fn into_task(self) -> (NativeToolTask, oneshot::Receiver<ToolInvokeResponse>) {
        let (result, receiver) = oneshot::channel();
        let task = NativeToolTask {
            activation: self.activation,
            tool_name: self.tool_name,
            command_path: self.command_path,
            input: self.input,
            stdin: self.stdin,
            stdout: self.stdout,
            stderr: self.stderr,
            caller: self.caller,
            env_overlay: self.env_overlay,
            authority: self.authority,
            result,
        };
        (task, receiver)
    }
}

pub fn register_tool_admission<Ctx: WorkerCtx>(
    accessor: &impl ToolAccess<Ctx>,
    accepted: &mut AcceptedToolCall,
) -> anyhow::Result<()> {
    let lane = accessor.with_tool(|mut access| access.get().owner_execution.lane());
    accepted.graph_registration = Some(lane.register_entity(
        accepted.durability.parent().clone(),
        accepted.durability.scope().invocation_id().clone(),
        accepted.durability.call_mode(),
    )?);
    Ok(())
}

/// The outcome of the admission of a synchronous tool call.
enum SynchronousToolAdmission {
    Rejected(ToolInvokeResponse),
    Accepted {
        execution: Arc<super::ToolExecution>,
        cancellation: super::execution::SynchronousToolExecution,
        observer: Option<Box<super::execution::ToolResultObserver>>,
    },
}

/// The import's wait for the admission of its synchronous tool call. An admission that arrived
/// while the guest dropped the import still holds an opened observer, which the drop abandons
/// as the guest's drop of its wait does.
struct SynchronousToolAdmissionWait<'a, U: Send + 'static, Ctx: WorkerCtx> {
    receiver: Option<oneshot::Receiver<anyhow::Result<SynchronousToolAdmission>>>,
    accessor: &'a Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
}

impl<U: Send + 'static, Ctx: WorkerCtx> SynchronousToolAdmissionWait<'_, U, Ctx> {
    async fn admission(&mut self) -> anyhow::Result<SynchronousToolAdmission> {
        let admission = self
            .receiver
            .as_mut()
            .expect("the admission is awaited once")
            .await;
        self.receiver = None;
        admission.map_err(|_| anyhow!("tool admission task ended without a result"))?
    }
}

impl<U: Send + 'static, Ctx: WorkerCtx> Drop for SynchronousToolAdmissionWait<'_, U, Ctx> {
    fn drop(&mut self) {
        if let Some(mut receiver) = self.receiver.take()
            && let Ok(Ok(SynchronousToolAdmission::Accepted {
                observer: Some(observer),
                ..
            })) = receiver.try_recv()
        {
            (*observer).abandon(self.accessor);
        }
    }
}

/// Calls a tool and waits for its result.
///
/// A Store task admits the call, so the guest's drop of the import cannot stop an admission
/// that has begun. A replayed guest can drop the import before the replayed admission reaches
/// the point where the live run dropped it; the body must still be dispatched and reconstructed,
/// as it was in the live run. The task also opens the observer of the accepted body before it
/// hands the call to the import, so the observer's `Start` exists whenever the body was accepted,
/// whether or not the guest dropped the import before. An accepted call whose import is gone
/// abandons its observer and gets a cancellation request when the task drops its
/// [`super::execution::SynchronousToolExecution`].
pub(super) async fn invoke_tool_terminal<U, Ctx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    rpc: ToolRpcEntry,
    command_path: Vec<String>,
    input: TypedSchemaValue,
    stdin: Option<Resource<ToolStdinEntry>>,
    stdout: Option<Resource<ToolOutputEntry>>,
    stderr: Option<Resource<ToolOutputEntry>>,
) -> anyhow::Result<(ToolInvokeResponse, Option<golem_common::model::OplogIndex>)>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
{
    let stdout_requested = stdout.is_some();
    let stderr_requested = stderr.is_some();
    let stdin_rep = stdin.as_ref().map(Resource::rep);
    let stdout_rep = stdout.as_ref().map(Resource::rep);
    let stderr_rep = stderr.as_ref().map(Resource::rep);
    let admission_activity = tool_admission_activity(accessor);
    let endpoints =
        super::endpoints::ToolAdmissionEndpoints::new(accessor, stdin_rep, stdout_rep, stderr_rep)?;
    // The task is not a guest import, so the import reserves its invocation id for it.
    let prepared = async {
        let caller = accessor.with(|mut access| access.get().outgoing_caller())?;
        let mut attempt = read_tool_attempt(accessor, ToolCallTarget::Ambient(rpc), input).await?;
        attempt.invocation_id =
            crate::durable_host::concurrent::access_invocation_id(accessor, accessor.getter())?;
        anyhow::Ok((caller, attempt))
    }
    .await;
    let (caller, attempt) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            endpoints.disarm();
            return Err(cleanup_failed_tool_dispatch(
                accessor, stdin_rep, stdout_rep, stderr_rep, error,
            ));
        }
    };
    let invocation_id = attempt.invocation_id;
    let (admitted, admission) = oneshot::channel();
    // Captured outside the Store access, where the guest task context of the import is readable.
    let captured = accessor
        .with(|mut access| access.get().attribution.clone())
        .capture();
    accessor.spawn(async move |accessor| {
        let attribution = captured.clone();
        captured
            .run(async move {
                let dispatch = dispatch_tool_attempt(
                    accessor,
                    attempt,
                    command_path,
                    stdin.map(ToolCallStdin::Attachment),
                    stdout_requested,
                    stderr_requested,
                    EntityCallMode::Synchronous,
                    None,
                    caller,
                    None,
                    None,
                )
                .await;
                endpoints.disarm();
                let admission = async {
                    match dispatch {
                        Err(error) => Err(cleanup_failed_tool_dispatch(
                            accessor, stdin_rep, stdout_rep, stderr_rep, error,
                        )),
                        Ok(ToolCallDispatch::Rejected { response, stdin }) => {
                            close_stdin(accessor, stdin)?;
                            reject_output(accessor, stdout)?;
                            reject_output(accessor, stderr)?;
                            Ok(SynchronousToolAdmission::Rejected(*response))
                        }
                        Ok(ToolCallDispatch::Accepted(accepted)) => {
                            let (execution, cancellation) =
                                super::execution::spawn_synchronous_tool_execution(
                                    accessor, *accepted, stdout, stderr,
                                )
                                .await?;
                            let observer = match super::execution::open_tool_result_observer(
                                accessor,
                                &[execution.get_plan()],
                                invocation_id,
                                Some(attribution),
                            )
                            .await
                            {
                                Ok(observer) => observer.map(Box::new),
                                Err(error) => {
                                    // The host failed; the guest did not drop the import.
                                    cancellation.disarm();
                                    return Err(error);
                                }
                            };
                            Ok(SynchronousToolAdmission::Accepted {
                                execution,
                                cancellation,
                                observer,
                            })
                        }
                    }
                }
                .await;
                drop(admission_activity);
                match admitted.send(admission) {
                    Ok(()) | Err(Ok(SynchronousToolAdmission::Rejected(_))) => Ok(()),
                    Err(Ok(SynchronousToolAdmission::Accepted {
                        cancellation,
                        observer,
                        ..
                    })) => {
                        if let Some(observer) = observer {
                            (*observer).abandon(accessor);
                        }
                        drop(cancellation);
                        Ok(())
                    }
                    // Without a waiting import, the failure of the admission fails the Store.
                    Err(Err(error)) => Err(wasmtime::Error::from_anyhow(error)),
                }
            })
            .await
    })?;
    let admission = SynchronousToolAdmissionWait {
        receiver: Some(admission),
        accessor,
    }
    .admission()
    .await?;
    let response = match admission {
        SynchronousToolAdmission::Rejected(response) => response,
        SynchronousToolAdmission::Accepted {
            execution,
            cancellation,
            observer,
        } => {
            let response = super::execution::observe_opened_tool_invoke_plans(
                accessor,
                vec![execution.get_plan()],
                observer.map(|observer| *observer),
                async |mut results, owner| {
                    let response = results.pop().expect("one tool invocation has one result");
                    let start = owner.map(|(call, _)| call.start_index());
                    let response = super::endpoints::admit_tool_response_secret_holds_owned(
                        accessor,
                        response,
                        crate::durable_host::concurrent::InvocationIdSource::GuestImport,
                        None,
                        owner,
                    )
                    .await?;
                    Ok((response, start))
                },
            )
            .await;
            // Only a guest that drops the import cancels the body. A failure of the host does
            // not: recovery runs the body again, and a recorded request would cancel it.
            cancellation.disarm();
            return response;
        }
    };
    admit_tool_response_secret_holds(
        accessor,
        response,
        crate::durable_host::concurrent::InvocationIdSource::GuestImport,
        None,
    )
    .await
    .map(|response| (response, None))
}

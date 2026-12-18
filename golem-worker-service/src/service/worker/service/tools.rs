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

use super::{
    AgentAccess, AgentPermission, ManagedAgent, WorkerResult, WorkerService, WorkerServiceError,
    agent_verb_for_invocation_mode, is_agent_not_found, native_tool_result, request_key_text,
    tool_access,
};
use crate::api::agents::{
    NativeToolDefinition, NativeToolDescribeRequest, NativeToolInvocationMode,
    NativeToolInvocationRequest, NativeToolInvocationResponse,
};
use crate::service::worker::RoutedTarget;
use golem_api_grpc::proto::golem::worker::{ExternalToolInvocation, InvocationStart};
use golem_common::model::agent::OwnerKind;
use golem_common::model::authority::{CatalogOperation, Resource};
use golem_common::model::card::{AgentResourcePattern, AgentVerb};
use golem_common::model::component::ComponentId;
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_session_public::validate_env_overlay;
use golem_common::model::tool::{ToolBindingOwner, ToolName};
use golem_common::model::{
    AgentFingerprint, AgentId, IdempotencyKey, InvocationRequestKey, OwnedAgentId,
    StandaloneToolInvocation,
};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::auth::surface::Surface;
use golem_service_base::model::component::Component;

impl WorkerService {
    /// The target of a tool call: an existing agent, or a fresh owner on a component of the
    /// environment. Returns the target, the component, the expected fingerprint of an
    /// existing agent, whether the owner is fresh, and the canonical form of the command path,
    /// from which the invocation ID and a fresh owner's agent ID are derived, the final key,
    /// and the validated tool name.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn tool_target(
        &self,
        environment_id: EnvironmentId,
        agent_id: Option<AgentId>,
        component_id: Option<ComponentId>,
        request_key: &InvocationRequestKey,
        tool_name: &str,
        command_path: &[String],
        verb: AgentVerb,
        auth: &AuthCtx,
        surface: Surface,
    ) -> WorkerResult<(
        RoutedTarget,
        Component,
        Option<AgentFingerprint>,
        bool,
        Vec<String>,
        Option<IdempotencyKey>,
        ToolName,
    )> {
        let name = ToolName::try_from(tool_name).map_err(WorkerServiceError::TypeChecker)?;
        match (agent_id, component_id) {
            (Some(agent_id), None) => {
                self.require_agent_address(
                    &OwnedAgentId::new(environment_id, &agent_id),
                    auth,
                    verb,
                    AgentResourcePattern::Any,
                    surface,
                )
                .await?;
                let agent = self
                    .managed_agent(
                        &OwnedAgentId::new(environment_id, &agent_id),
                        None,
                        auth,
                        &tool_access(
                            verb == AgentVerb::View,
                            request_key_text(request_key),
                            verb,
                            tool_name,
                            command_path,
                        ),
                        surface,
                    )
                    .await?;
                if agent.metadata.owner_kind != OwnerKind::ComponentAgent {
                    return Err(WorkerServiceError::TypeChecker(
                        "existing external-tool target is not a real component agent".to_string(),
                    ));
                }
                let owner = match (&agent.metadata.owner_kind, &agent.metadata.agent_type_name) {
                    (OwnerKind::ComponentAgent, Some(agent_type_name)) => {
                        ToolBindingOwner::AgentType {
                            agent_type_name: agent_type_name.clone(),
                        }
                    }
                    _ => ToolBindingOwner::ComponentBaseline {
                        component_id: agent.component.id,
                    },
                };
                let command_path = self
                    .canonical_tool_command_path(
                        &agent.component,
                        &owner,
                        tool_name,
                        command_path,
                        auth,
                    )
                    .await?;
                let fingerprint = agent.metadata.fingerprint;
                Ok((
                    agent.routed(),
                    agent.component,
                    Some(fingerprint),
                    false,
                    command_path,
                    None,
                    name,
                ))
            }
            (None, Some(component_id)) => {
                let (target, component, command_path, final_key) = self
                    .standalone_tool_target(
                        environment_id,
                        Some(component_id),
                        tool_name,
                        command_path,
                        request_key,
                        &AgentAccess::new(
                            CatalogOperation::InvokeTool,
                            Resource::None,
                            [AgentPermission::Agent(verb, AgentResourcePattern::Any)],
                        ),
                        auth,
                        surface,
                    )
                    .await?;
                Ok((target, component, None, true, command_path, final_key, name))
            }
            _ => Err(WorkerServiceError::TypeChecker(
                "exactly one of agent_id and component_id is required".to_string(),
            )),
        }
    }

    pub async fn invoke_tool_rest(
        &self,
        environment_id: EnvironmentId,
        request: NativeToolInvocationRequest,
        idempotency_key: Option<IdempotencyKey>,
        auth: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<NativeToolInvocationResponse> {
        if request.input.is_none() {
            return Err(WorkerServiceError::TypeChecker(
                "external tool input is required".to_string(),
            ));
        }
        validate_env_overlay(&request.env_overlay).map_err(WorkerServiceError::TypeChecker)?;
        if request.schedule_at.is_some()
            && !matches!(request.mode, NativeToolInvocationMode::Schedule)
        {
            return Err(WorkerServiceError::TypeChecker(
                "schedule_at requires schedule mode".to_string(),
            ));
        }
        let request_key = InvocationRequestKey::external(
            self.rest_idempotency_scope(&auth),
            idempotency_key.as_ref(),
        );
        let proto_mode = match request.mode {
            NativeToolInvocationMode::Await => {
                golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32
            }
            NativeToolInvocationMode::Schedule => {
                golem_api_grpc::proto::golem::worker::AgentInvocationMode::Schedule as i32
            }
        };
        let (
            target,
            component,
            expected_callee_fingerprint,
            fresh_owner,
            command_path,
            final_key,
            name,
        ) = self
            .tool_target(
                environment_id,
                request.agent_id,
                request.component_id,
                &request_key,
                &request.tool_name,
                &request.command_path,
                agent_verb_for_invocation_mode(proto_mode),
                &auth,
                surface,
            )
            .await?;

        let input = request
            .input
            .map(|input| input.into_inner().try_into())
            .transpose()
            .map_err(|error| {
                WorkerServiceError::TypeChecker(format!(
                    "external tool input cannot cross the worker boundary: {error}"
                ))
            })?;
        let caller: golem_api_grpc::proto::golem::component::Caller =
            self.rest_caller(&auth).into();
        let mut start = InvocationStart {
            requires_own_record: false,
            target: None,
            constructor: None,
            component_id: None,
            method_name: None,
            captured_method_input: None,
            allow_streams: false,
            input: None,
            request_key: Some(request_key.into()),
            idempotency_key: final_key.or(idempotency_key).map(Into::into),
            context: None,
            auth_ctx: Some(auth.into()),
            caller: Some(caller),
            environment_id: Some(environment_id.into()),
            config: Vec::new(),
            component_owner_account_id: Some(component.account_id.into()),
            mode: proto_mode,
            schedule_at: request.schedule_at.map(|at| ::prost_types::Timestamp {
                seconds: at.0.as_nanosecond().div_euclid(1_000_000_000) as i64,
                nanos: at.0.as_nanosecond().rem_euclid(1_000_000_000) as i32,
            }),
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: expected_callee_fingerprint
                .map(|fingerprint| fingerprint.0.into()),
            durable_input_mappings: Vec::new(),
            scope_card: None,
            origin_invocation: None,
            ancestors: None,
            external_tool: Some(ExternalToolInvocation {
                tool_name: request.tool_name,
                command_path,
                input,
                stdin: false,
                stdout: false,
                stderr: false,
                fresh_owner,
                expected_deployment_revision: None,
                env_overlay: request.env_overlay.into_iter().collect(),
            }),
        };
        target.apply(&mut start);
        let public_tool = (fresh_owner && target.agent_id.type_id().is_some()).then_some(name);
        let mut output = self
            .worker_client
            .invoke_agent_session_one_shot(&target.agent_id, start)
            .await
            .map_err(|error| match (error, public_tool.as_ref()) {
                (
                    WorkerServiceError::AcceptedInvocation {
                        mut accepted,
                        source,
                    },
                    Some(name),
                ) => {
                    accepted.id = golem_common::model::OwnedInvocationId::new(
                        golem_common::model::InvocationOwner::Tool(name.clone()),
                        accepted.id.id(),
                    );
                    WorkerServiceError::AcceptedInvocation { accepted, source }
                }
                (error, _) => error,
            })?;
        let response_agent_id = output.agent_id.take().unwrap_or(target.agent_id);
        let response_key = output
            .idempotency_key
            .take()
            .ok_or_else(|| WorkerServiceError::Internal("Missing idempotency key".to_string()))?;
        let result = match output.result {
            golem_common::model::AgentInvocationResult::ExternalTool { result } => {
                Some(native_tool_result(result)?)
            }
            _ if proto_mode
                != golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32 =>
            {
                None
            }
            _ => {
                return Err(WorkerServiceError::Internal(
                    "native external-tool invocation returned a non-tool result".to_string(),
                ));
            }
        };
        Ok(NativeToolInvocationResponse {
            invocation_id: match public_tool {
                Some(tool) => format!("{tool}.{response_key}"),
                None => {
                    golem_common::model::OwnedInvocationId::new(response_agent_id, response_key)
                        .to_string()
                }
            },
            agent_id: response_agent_id,
            idempotency_key: response_key,
            result,
            status: output.invocation_status,
            component_revision: output.component_revision,
            agent_fingerprint: output.agent_fingerprint,
            oplog_index: output.oplog_index,
        })
    }

    pub async fn describe_tool_rest(
        &self,
        environment_id: EnvironmentId,
        request: NativeToolDescribeRequest,
        auth: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<NativeToolDefinition> {
        // A tool name that is not valid names no tool, so the request is refused before any
        // check, and reveals nothing.
        let tool_name = ToolName::try_from(request.tool_name.as_str())
            .map_err(WorkerServiceError::TypeChecker)?;
        let (component, owner) = match (request.agent_id, request.component_id) {
            (Some(agent_id), None) => {
                self.require_agent_address(
                    &OwnedAgentId::new(environment_id, &agent_id),
                    &auth,
                    AgentVerb::View,
                    AgentResourcePattern::Any,
                    surface,
                )
                .await?;
                let agent = self
                    .managed_agent(
                        &OwnedAgentId::new(environment_id, &agent_id),
                        None,
                        &auth,
                        &AgentAccess::hosted_tool(tool_name.clone()),
                        surface,
                    )
                    .await?;
                let agent_type_name =
                    match (&agent.metadata.owner_kind, &agent.metadata.agent_type_name) {
                        (OwnerKind::ComponentAgent, Some(agent_type_name)) => {
                            agent_type_name.clone()
                        }
                        _ => {
                            return Err(WorkerServiceError::TypeChecker(
                                "existing external-tool target is not a real component agent"
                                    .to_string(),
                            ));
                        }
                    };
                (
                    agent.component,
                    ToolBindingOwner::AgentType { agent_type_name },
                )
            }
            (None, Some(component_id)) => {
                let component = self
                    .creating_component(environment_id, Some(component_id))
                    .await?;
                self.authorize_component_tool(&auth, &component, &tool_name, surface)
                    .await?;
                (
                    component,
                    ToolBindingOwner::ComponentBaseline { component_id },
                )
            }
            _ => {
                return Err(WorkerServiceError::TypeChecker(
                    "exactly one of agent_id and component_id is required".to_string(),
                ));
            }
        };
        let (definition, deployment_revision) = self
            .effective_tool_definition(&component, &owner, tool_name.as_str(), &auth)
            .await?;
        Ok(NativeToolDefinition {
            definition,
            component_revision: component.revision,
            deployment_revision,
        })
    }

    /// The definition of the tool named `tool_name` as `owner` of `component` sees it, with the
    /// deployment revision that selected it.
    async fn effective_tool_definition(
        &self,
        component: &Component,
        owner: &ToolBindingOwner,
        tool_name: &str,
        auth: &AuthCtx,
    ) -> WorkerResult<(golem_common::schema::tool::Tool, DeploymentRevision)> {
        let state = self
            .component_service
            .get_tool_deployment_state(component.environment_id, component.id, component.revision)
            .await?
            .ok_or_else(|| {
                WorkerServiceError::TypeChecker(
                    "no tool deployment is active for the target".to_string(),
                )
            })?;
        let tool_name = ToolName::try_from(tool_name).map_err(WorkerServiceError::TypeChecker)?;
        let Some(registered) = state.registered_tools.get(&tool_name) else {
            if !state.mcp_imports.is_empty() {
                self.agent_types
                    .authorize_environment(component.environment_id, auth)
                    .await?;
            }
            for index in 0..state.mcp_imports.len() {
                let source = golem_common::model::mcp_import::McpImportSource {
                    environment_id: component.environment_id,
                    deployment_revision: state.deployment_revision,
                    import_index: index.try_into().map_err(|_| {
                        WorkerServiceError::TypeChecker("too many MCP imports".into())
                    })?,
                    upstream_tool_name: String::new(),
                };
                let observation = self
                    .component_service
                    .resolve_mcp_import(&source, auth)
                    .await?;
                if let Some(tool) = observation
                    .tools
                    .into_iter()
                    .find(|tool| tool.definition.name() == Some(tool_name.as_str()))
                {
                    let activation =
                        golem_service_base::model::mcp_import::tool_activation_from_mcp(
                            source,
                            observation.protocol_version,
                            tool,
                            &state,
                            component,
                            owner,
                        )
                        .map_err(WorkerServiceError::TypeChecker)?;
                    let definition = activation
                        .middleware_chain
                        .map(|chain| chain.effective_definition)
                        .unwrap_or(activation.registered_tool.definition);
                    return Ok((definition, state.deployment_revision));
                }
            }
            return Err(WorkerServiceError::TypeChecker(format!(
                "tool '{tool_name}' is not registered"
            )));
        };
        if !state
            .tool_bindings
            .get(owner)
            .is_some_and(|bindings| bindings.contains_key(&tool_name))
        {
            return Err(WorkerServiceError::TypeChecker(format!(
                "tool '{tool_name}' is not bound to the target owner"
            )));
        }
        let definition = state
            .tool_middleware_chains
            .get(owner)
            .and_then(|chains| chains.get(&tool_name))
            .map(|chain| chain.effective_definition.clone())
            .unwrap_or_else(|| registered.registration.definition.clone());
        Ok((definition, state.deployment_revision))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn standalone_tool_target(
        &self,
        environment_id: EnvironmentId,
        component_id: Option<ComponentId>,
        tool_name: &str,
        command_path: &[String],
        request_key: &InvocationRequestKey,
        access: &AgentAccess,
        auth: &AuthCtx,
        surface: Surface,
    ) -> WorkerResult<(RoutedTarget, Component, Vec<String>, Option<IdempotencyKey>)> {
        let component_id = component_id.ok_or_else(|| {
            WorkerServiceError::TypeChecker("component_id is required for a standalone tool".into())
        })?;
        let name = ToolName::try_from(tool_name).map_err(WorkerServiceError::TypeChecker)?;
        // The root has no aliases. Named retries use the current presentation, not the
        // retained activation: an old canonical spelling may now name another command.
        let retained_path = if command_path.is_empty() {
            Some(Vec::new())
        } else {
            let component = self
                .creating_component(environment_id, Some(component_id))
                .await?;
            let state = self
                .component_service
                .get_tool_deployment_state(environment_id, component_id, component.revision)
                .await?;
            if let Some(state) = state {
                let owner = ToolBindingOwner::ComponentBaseline { component_id };
                let registrations = state
                    .registered_tool_middlewares
                    .values()
                    .cloned()
                    .collect::<Vec<_>>();
                let definition = if let Some(registered) = state.registered_tools.get(&name) {
                    if !state
                        .tool_bindings
                        .get(&owner)
                        .is_some_and(|bindings| bindings.contains_key(&name))
                    {
                        return Err(WorkerServiceError::TypeChecker(format!(
                            "tool '{name}' is not bound to the target owner"
                        )));
                    }
                    Some(
                        state
                            .tool_middleware_chains
                            .get(&owner)
                            .and_then(|chains| chains.get(&name))
                            .map(|chain| &chain.effective_definition)
                            .unwrap_or(&registered.registration.definition),
                    )
                } else if !state.mcp_imports.is_empty() {
                    let configuration = &state.tool_middleware_configuration;
                    golem_common::model::tool_middleware::compile::tool_middleware_command_presentation(
                        &registrations,
                        &configuration.universal,
                        configuration.environment_bindings.get(&name),
                        None,
                    )
                    .map_err(WorkerServiceError::TypeChecker)?
                } else {
                    None
                };
                definition.and_then(|definition| definition.canonical_command_path(command_path))
            } else {
                None
            }
        };
        if let Some(command_path) = retained_path
            && let Some(type_id) = self.agent_types.tool_type_id(environment_id, &name).await?
        {
            let (owner, final_key) = Self::standalone_tool_identity(
                environment_id,
                type_id,
                &name,
                &command_path,
                request_key,
            );
            // Authorize the candidate owner against its pinned binding component before the
            // metadata probe, so a denied caller never reaches the executor and a probe failure
            // cannot hide the denial.
            let component = self
                .creating_component(environment_id, Some(component_id))
                .await?;
            self.authorize_fresh_tool_owner(
                auth,
                &component,
                owner,
                tool_name,
                &command_path,
                access,
                surface,
            )
            .await?;
            match self
                .worker_client
                .get_metadata(&owner, environment_id, false, auth.clone())
                .await
            {
                Ok(existing) => {
                    let pinned_revision = component.revision;
                    let component = self
                        .component_service
                        .get_revision(existing.component_id, existing.metadata.component_revision)
                        .await?;
                    let agent = ManagedAgent {
                        agent_id: OwnedAgentId::new(environment_id, &owner),
                        component,
                        metadata: existing.metadata,
                        state_oplog_index: existing.state_oplog_index,
                        requester: access.requester(auth, &self.golem_issuer.to_string()),
                    };
                    if agent.metadata.owner_kind != OwnerKind::StandaloneTool
                        || agent.component.id != component_id
                    {
                        return Err(WorkerExecutorError::CreateIdempotencyKeyConflict {
                            agent_id: owner,
                        }
                        .into());
                    }
                    // The retained owner keeps the revision it started with; authorize that
                    // revision too when it differs from the current binding component.
                    if agent.component.revision != pinned_revision {
                        self.authorize_fresh_tool_owner(
                            auth,
                            &agent.component,
                            owner,
                            tool_name,
                            &command_path,
                            access,
                            surface,
                        )
                        .await?;
                    }
                    return Ok((
                        RoutedTarget::fresh_tool_owner(owner, component_id),
                        agent.component,
                        command_path,
                        final_key,
                    ));
                }
                Err(error) if is_agent_not_found(&error) => {
                    // The candidate's canonical path already determines its identity. It was
                    // authorized before discovery; validate that the current tool exposes it.
                    let command_path = self
                        .canonical_tool_command_path(
                            &component,
                            &ToolBindingOwner::ComponentBaseline { component_id },
                            tool_name,
                            &command_path,
                            auth,
                        )
                        .await?;
                    return Ok((
                        RoutedTarget::fresh_tool_owner(owner, component_id),
                        component,
                        command_path,
                        final_key,
                    ));
                }
                Err(error) => return Err(error),
            }
        }
        let component = self
            .creating_component(environment_id, Some(component_id))
            .await?;
        let command_path = self
            .canonical_tool_command_path(
                &component,
                &ToolBindingOwner::ComponentBaseline { component_id },
                tool_name,
                command_path,
                auth,
            )
            .await?;
        let retained = self.agent_types.tool_type_id(environment_id, &name).await?;
        let allocation = match retained {
            Some(type_id) => {
                golem_service_base::model::auth::tool_invocation::ToolTypeIdAllocation::Allowed(
                    type_id,
                )
            }
            None if access.is_lookup() => {
                return Err(WorkerServiceError::TypeChecker(format!(
                    "tool '{name}' is not registered"
                )));
            }
            None => {
                self.agent_types
                    .allocate_imported_tool_type_id(
                        &golem_service_base::model::auth::tool_invocation::ImportedToolInvocation {
                            environment_id,
                            component_id,
                            component_revision: component.revision,
                            tool_name: name.clone(),
                            command_path: command_path.clone(),
                            unique: StandaloneToolInvocation::for_request(
                                environment_id,
                                &name,
                                &command_path,
                                request_key,
                            ),
                            method_name: access.tool_invocation_method_name()?.map(str::to_string),
                        },
                        auth,
                    )
                    .await?
            }
        };
        use golem_service_base::model::auth::tool_invocation::ToolTypeIdAllocation;
        let (ToolTypeIdAllocation::Allowed(type_id) | ToolTypeIdAllocation::Denied(type_id)) =
            allocation;
        let (owner, final_key) = Self::standalone_tool_identity(
            environment_id,
            type_id,
            &name,
            &command_path,
            request_key,
        );
        let target = RoutedTarget::fresh_tool_owner(owner, component_id);
        self.authorize_fresh_tool_owner(
            auth,
            &component,
            owner,
            tool_name,
            &command_path,
            access,
            surface,
        )
        .await?;
        if matches!(allocation, ToolTypeIdAllocation::Denied(_)) {
            return Err(WorkerServiceError::Internal(
                "tool allocation and ordinary admission decisions disagree".into(),
            ));
        }
        Ok((target, component, command_path, final_key))
    }

    pub(crate) async fn standalone_tool_owner(
        &self,
        component: &Component,
        tool_name: &str,
        command_path: &[String],
        request_key: &InvocationRequestKey,
    ) -> WorkerResult<(AgentId, Option<IdempotencyKey>)> {
        let name = ToolName::try_from(tool_name).map_err(WorkerServiceError::TypeChecker)?;
        let type_id = self
            .agent_types
            .tool_type_id(component.environment_id, &name)
            .await?
            .ok_or_else(|| {
                WorkerServiceError::TypeChecker(format!("tool '{name}' is not registered"))
            })?;
        Ok(Self::standalone_tool_identity(
            component.environment_id,
            type_id,
            &name,
            command_path,
            request_key,
        ))
    }

    fn standalone_tool_identity(
        environment_id: EnvironmentId,
        type_id: golem_common::model::type_id::TypeId,
        name: &ToolName,
        command_path: &[String],
        request_key: &InvocationRequestKey,
    ) -> (AgentId, Option<IdempotencyKey>) {
        let unique =
            StandaloneToolInvocation::for_request(environment_id, name, command_path, request_key);
        (
            AgentId::standalone_tool_invocation(environment_id, type_id, unique),
            Some(IdempotencyKey::new(unique.to_string())),
        )
    }

    /// The canonical form of `command_path` in the tool named `tool_name` as `owner` of
    /// `component` sees it. Invocation IDs are derived from the canonical form, so an alias and
    /// the name of a command give the same ID.
    pub(super) async fn canonical_tool_command_path(
        &self,
        component: &Component,
        owner: &ToolBindingOwner,
        tool_name: &str,
        command_path: &[String],
        auth: &AuthCtx,
    ) -> WorkerResult<Vec<String>> {
        let (definition, _) = self
            .effective_tool_definition(component, owner, tool_name, auth)
            .await?;
        definition
            .canonical_command_path(command_path)
            .ok_or_else(|| {
                WorkerServiceError::TypeChecker(format!(
                    "command path {command_path:?} does not name a command of tool '{tool_name}'"
                ))
            })
    }
}

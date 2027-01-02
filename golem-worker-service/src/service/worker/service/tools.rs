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
    AgentAccess, AgentPermission, WorkerResult, WorkerService, WorkerServiceError,
    agent_verb_for_invocation_mode, is_agent_not_found, native_tool_result, request_key_text,
    tool_access,
};
use crate::api::agents::{
    NativeToolDefinition, NativeToolDescribeRequest, NativeToolInvocationMode,
    NativeToolInvocationRequest, NativeToolInvocationResponse,
};
use crate::service::auth::AuthServiceError;
use crate::service::worker::RoutedTarget;
use golem_api_grpc::proto::golem::worker::{ExternalToolInvocation, InvocationStart};
use golem_common::model::agent::OwnerKind;
use golem_common::model::authority::{CatalogOperation, Resource};
use golem_common::model::card::{AgentResourcePattern, AgentVerb};
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::environment::{EnvironmentId, EnvironmentIdentity};
use golem_common::model::invocation_session_public::validate_env_overlay;
use golem_common::model::tool::{
    ToolActivationSnapshot, ToolBindingOwner, ToolDeploymentState, ToolName,
};
use golem_common::model::{
    AgentFingerprint, AgentId, IdempotencyKey, InvocationRequestKey, OwnedAgentId,
    OwnedInvocationId, StandaloneToolInvocation,
};
use golem_common::schema::TypedSchemaValue;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::auth::surface::Surface;
use golem_service_base::model::component::Component;

impl WorkerService {
    /// The target of a tool call: an existing host agent, or a standalone declaration owner.
    /// Returns the target, the consumer identity, the expected fingerprint of an
    /// existing agent, whether the owner is fresh, and the canonical form of the command path,
    /// from which the invocation ID and a fresh owner's agent ID are derived, the final key,
    /// and the validated tool name.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn tool_target(
        &self,
        environment_id: EnvironmentId,
        agent_id: Option<AgentId>,
        expected_fingerprint: Option<AgentFingerprint>,
        request_key: &InvocationRequestKey,
        tool_name: &str,
        command_path: &[String],
        input: &TypedSchemaValue,
        expected_deployment_revision: Option<DeploymentRevision>,
        verb: AgentVerb,
        auth: &AuthCtx,
        surface: Surface,
    ) -> WorkerResult<(
        RoutedTarget,
        EnvironmentIdentity,
        Option<AgentFingerprint>,
        bool,
        Vec<String>,
        Option<IdempotencyKey>,
        ToolName,
        Option<Vec<u8>>,
    )> {
        let name = ToolName::try_from(tool_name).map_err(WorkerServiceError::TypeChecker)?;
        match agent_id {
            Some(agent_id) => {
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
                        expected_fingerprint,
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
                        expected_deployment_revision,
                        auth,
                    )
                    .await?;
                let fingerprint = agent.metadata.fingerprint;
                Ok((
                    agent.routed(),
                    EnvironmentIdentity::from(&agent.component),
                    Some(fingerprint),
                    false,
                    command_path,
                    None,
                    name,
                    None,
                ))
            }
            None if expected_fingerprint.is_some() => Err(WorkerServiceError::TypeChecker(
                "expected_fingerprint requires an agent_id target".to_string(),
            )),
            None => {
                let (target, identity, command_path, final_key, admitted_activation) = self
                    .standalone_tool_target(
                        environment_id,
                        tool_name,
                        command_path,
                        input,
                        expected_deployment_revision,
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
                Ok((
                    target,
                    identity,
                    None,
                    true,
                    command_path,
                    final_key,
                    name,
                    Some(admitted_activation),
                ))
            }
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
        let typed_input: TypedSchemaValue = request
            .input
            .as_ref()
            .ok_or_else(|| {
                WorkerServiceError::TypeChecker("external tool input is required".into())
            })?
            .clone()
            .into_inner();
        let (
            target,
            identity,
            expected_callee_fingerprint,
            fresh_owner,
            command_path,
            final_key,
            name,
            admitted_activation,
        ) = self
            .tool_target(
                environment_id,
                request.agent_id,
                request.expected_fingerprint,
                &request_key,
                &request.tool_name,
                &request.command_path,
                &typed_input,
                request.expected_deployment_revision,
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
            awaited_rpc_proof: None,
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
            component_owner_account_id: Some(identity.account_id.into()),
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
                refuse_provisioned_files: request.refuse_provisioned_files,
                expected_deployment_revision: request
                    .expected_deployment_revision
                    .map(DeploymentRevision::get),
                env_overlay: request.env_overlay.into_iter().collect(),
                admitted_activation,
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
            agent_id: public_tool.is_none().then_some(response_agent_id),
            invocation_id: match public_tool {
                Some(tool) => OwnedInvocationId::new(
                    golem_common::model::InvocationOwner::Tool(tool),
                    response_key,
                )
                .to_string(),
                None => {
                    golem_common::model::OwnedInvocationId::new(response_agent_id, response_key)
                        .to_string()
                }
            },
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
        if let Some(agent_id) = request.agent_id {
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
                    (OwnerKind::ComponentAgent, Some(agent_type_name)) => agent_type_name.clone(),
                    _ => {
                        return Err(WorkerServiceError::TypeChecker(
                            "existing external-tool target is not a real component agent"
                                .to_string(),
                        ));
                    }
                };
            let (definition, deployment_revision) = self
                .effective_tool_definition(
                    &agent.component,
                    &ToolBindingOwner::AgentType { agent_type_name },
                    tool_name.as_str(),
                    None,
                    &auth,
                )
                .await?;
            return Ok(NativeToolDefinition {
                definition,
                component_revision: Some(agent.component.revision),
                deployment_revision,
            });
        }
        let identity = self
            .agent_types
            .environment_identity(environment_id)
            .await?;
        self.authorize_declaration_view(&auth, &identity, &tool_name, surface)
            .await?;
        let state = self
            .agent_types
            .tool_deployment(environment_id)
            .await?
            .ok_or_else(|| {
                WorkerServiceError::TypeChecker("no tool deployment is active".into())
            })?;
        let activation = self
            .resolve_tool_activation(
                &state,
                &identity,
                &ToolBindingOwner::Declaration,
                &tool_name,
                &auth,
            )
            .await?
            .ok_or_else(|| {
                WorkerServiceError::TypeChecker(format!("tool '{tool_name}' is not registered"))
            })?;
        let component_revision = match activation.binding.source {
            golem_common::model::tool::ToolSource::Component {
                component_revision, ..
            } => Some(component_revision),
            golem_common::model::tool::ToolSource::Host { .. } => None,
        };
        Ok(NativeToolDefinition {
            definition: Self::tool_definition(&activation).clone(),
            component_revision,
            deployment_revision: state.deployment_revision,
        })
    }

    async fn authorize_declaration_view(
        &self,
        auth: &AuthCtx,
        identity: &EnvironmentIdentity,
        tool_name: &ToolName,
        surface: Surface,
    ) -> WorkerResult<()> {
        let (operation, checks) =
            golem_service_base::model::auth::tool_invocation::tool_view_authorization(
                identity,
                tool_name.clone(),
            )
            .map_err(WorkerServiceError::TypeChecker)?;
        self.decide_with(
            &self.audit,
            auth,
            self.entry_request(auth, operation),
            checks,
            surface,
        )
        .await
        .map_err(AuthServiceError::Unauthorized)?;
        Ok(())
    }

    /// The declaration's canonical definition, with the current deployment revision. The
    /// definition comes from the deployment that `expected_deployment_revision` names, when it
    /// names another one: the executor checks the command path against that deployment, and an
    /// alias can name another command in the current one. The owner attributes the activation;
    /// it does not select the declaration's configuration.
    async fn effective_tool_definition(
        &self,
        component: &Component,
        owner: &ToolBindingOwner,
        tool_name: &str,
        expected_deployment_revision: Option<DeploymentRevision>,
        auth: &AuthCtx,
    ) -> WorkerResult<(golem_common::schema::tool::Tool, DeploymentRevision)> {
        let current = self
            .component_service
            .get_tool_deployment_state(component.environment_id, component.id, component.revision)
            .await?
            .ok_or_else(|| {
                WorkerServiceError::TypeChecker(
                    "no tool deployment is active for the target".to_string(),
                )
            })?;
        let actual = current.deployment_revision;
        let state = match expected_deployment_revision {
            Some(expected) if expected != actual => self
                .component_service
                .get_tool_deployment_state_at_revision(component.environment_id, expected)
                .await?
                .ok_or(WorkerExecutorError::DeploymentRevisionMismatch { expected, actual })?,
            _ => current,
        };
        let tool_name = ToolName::try_from(tool_name).map_err(WorkerServiceError::TypeChecker)?;
        let identity = EnvironmentIdentity::from(component);
        let activation = self
            .resolve_tool_activation(&state, &identity, owner, &tool_name, auth)
            .await?
            .ok_or_else(|| {
                missing_tool_error(
                    expected_deployment_revision,
                    actual,
                    format!("tool '{tool_name}' is not registered"),
                )
            })?;
        Ok((Self::tool_definition(&activation).clone(), actual))
    }

    pub(super) fn tool_definition(
        activation: &ToolActivationSnapshot,
    ) -> &golem_common::schema::tool::Tool {
        activation
            .middleware_chain
            .as_ref()
            .map(|chain| &chain.effective_definition)
            .unwrap_or(&activation.registered_tool.definition)
    }

    async fn resolve_tool_activation(
        &self,
        state: &ToolDeploymentState,
        identity: &EnvironmentIdentity,
        owner: &ToolBindingOwner,
        tool_name: &ToolName,
        auth: &AuthCtx,
    ) -> WorkerResult<Option<ToolActivationSnapshot>> {
        if let Some(activation) = state
            .declaration_activation(tool_name, &ToolBindingOwner::Declaration)
            .map_err(WorkerServiceError::TypeChecker)?
        {
            return Ok(Some(activation));
        }
        {
            if !state.mcp_imports.is_empty() {
                self.agent_types
                    .authorize_environment(identity.environment_id, auth)
                    .await?;
            }
            for index in 0..state.mcp_imports.len() {
                let source = golem_common::model::mcp_import::McpImportSource {
                    environment_id: identity.environment_id,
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
                            state,
                            identity,
                            owner,
                        )
                        .map_err(WorkerServiceError::TypeChecker)?;
                    return Ok(Some(activation));
                }
            }
            Ok(None)
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn standalone_tool_target(
        &self,
        environment_id: EnvironmentId,
        tool_name: &str,
        command_path: &[String],
        input: &TypedSchemaValue,
        expected_deployment_revision: Option<DeploymentRevision>,
        request_key: &InvocationRequestKey,
        access: &AgentAccess,
        auth: &AuthCtx,
        surface: Surface,
    ) -> WorkerResult<(
        RoutedTarget,
        EnvironmentIdentity,
        Vec<String>,
        Option<IdempotencyKey>,
        Vec<u8>,
    )> {
        let name = ToolName::try_from(tool_name).map_err(WorkerServiceError::TypeChecker)?;
        let identity = self
            .agent_types
            .environment_identity(environment_id)
            .await?;
        if let Some((operation, checks)) =
            golem_service_base::model::auth::tool_invocation::tool_invocation_denial_preflight(
                auth,
                &identity,
                &name,
                command_path,
            )
            .map_err(WorkerServiceError::TypeChecker)?
        {
            self.decide_with(
                &self.audit.denials_only(),
                auth,
                self.access_request(auth, access, operation),
                checks,
                surface,
            )
            .await
            .map_err(AuthServiceError::Unauthorized)?;
            return Err(WorkerServiceError::Internal(
                "tool denial preflight and ordinary admission decisions disagree".into(),
            ));
        }
        let state = self.agent_types.tool_deployment(environment_id).await?;
        let activation = state
            .as_ref()
            .map(|state| state.declaration_activation(&name, &ToolBindingOwner::Declaration))
            .transpose()
            .map_err(WorkerServiceError::TypeChecker)?
            .flatten();
        // Named retries use the current presentation, not the retained activation: an old
        // canonical spelling may now name another command.
        let requested_path = command_path;
        let retained_path = match &state {
            Some(state) => presented_command_path(state, activation.as_ref(), &name, command_path)?,
            None => Some(command_path.to_vec()),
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
            match self
                .worker_client
                .get_metadata(&owner, environment_id, false, auth.clone())
                .await
            {
                Ok(existing) => {
                    if existing.metadata.owner_kind != OwnerKind::StandaloneTool {
                        return Err(WorkerExecutorError::CreateIdempotencyKeyConflict {
                            agent_id: owner,
                        }
                        .into());
                    }
                    let pin = existing.standalone_tool.ok_or_else(|| {
                        WorkerServiceError::Internal(
                            "Standalone tool metadata has no accepted activation".into(),
                        )
                    })?;
                    pin.validate_owner(owner, environment_id, existing.component_id)
                        .map_err(WorkerServiceError::TypeChecker)?;
                    if pin.tool_name != name || pin.command_path != command_path {
                        return Err(WorkerExecutorError::CreateIdempotencyKeyConflict {
                            agent_id: owner,
                        }
                        .into());
                    }
                    self.authorize_fresh_tool_owner(
                        auth,
                        &pin.consumer,
                        &name,
                        Self::tool_definition(&pin.activation),
                        &command_path,
                        input,
                        access,
                        surface,
                    )
                    .await?;
                    // The owner holds the command that the path names in the current
                    // deployment. A pinned request reaches it only when the path names that
                    // command in the pinned deployment too; otherwise it would get the result of
                    // another command.
                    self.require_pinned_command_path(
                        environment_id,
                        &name,
                        requested_path,
                        &command_path,
                        expected_deployment_revision,
                        state.as_ref().map(|state| state.deployment_revision),
                    )
                    .await?;
                    let admitted_activation =
                        golem_common::serialization::serialize(&(&pin.consumer, &pin.activation))
                            .map_err(WorkerServiceError::Internal)?;
                    return Ok((
                        RoutedTarget::fresh_tool_owner(owner),
                        pin.consumer,
                        command_path,
                        final_key,
                        admitted_activation,
                    ));
                }
                Err(error) if is_agent_not_found(&error) => {
                    if access.is_lookup() {
                        return Err(error);
                    }
                }
                Err(error) => return Err(error),
            }
        }
        if access.is_lookup() {
            return Err(WorkerServiceError::TypeChecker(
                "tool lookup has no retained owner".into(),
            ));
        }
        let state = state.ok_or_else(|| {
            WorkerServiceError::TypeChecker("no tool deployment is active".into())
        })?;
        let activation = match activation {
            Some(activation) => activation,
            // The caller is not authorized yet, so a missing tool is not compared with the
            // expected revision: its mismatch would show the current deployment revision.
            None => self
                .resolve_tool_activation(
                    &state,
                    &identity,
                    &ToolBindingOwner::Declaration,
                    &name,
                    auth,
                )
                .await?
                .ok_or_else(|| {
                    WorkerServiceError::TypeChecker(format!("tool '{name}' is not registered"))
                })?,
        };
        let definition = Self::tool_definition(&activation);
        let command_path = definition
            .canonical_command_path(command_path)
            .ok_or_else(|| {
                WorkerServiceError::TypeChecker(format!(
                    "command path {command_path:?} does not name a command of tool '{name}'"
                ))
            })?;
        let actual = golem_service_base::model::auth::tool_invocation::tool_invocation(
            definition,
            &command_path,
            input,
        )
        .map_err(WorkerServiceError::TypeChecker)?;
        let retained = self.agent_types.tool_type_id(environment_id, &name).await?;
        let allocation = match retained {
            Some(type_id) => {
                golem_service_base::model::auth::tool_invocation::ToolTypeIdAllocation::Allowed(
                    type_id,
                )
            }
            None => {
                self.agent_types
                    .allocate_imported_tool_type_id(
                        &golem_service_base::model::auth::tool_invocation::ImportedToolInvocation {
                            environment_id,
                            tool_name: name.clone(),
                            command_path: command_path.clone(),
                            unique: StandaloneToolInvocation::for_request(
                                environment_id,
                                &name,
                                &command_path,
                                request_key,
                            ),
                            input: input.clone(),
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
        let target = RoutedTarget::fresh_tool_owner(owner);
        if matches!(allocation, ToolTypeIdAllocation::Denied(_)) {
            let (operation, checks) =
                golem_service_base::model::auth::tool_invocation::tool_invocation_authorization(
                    &identity,
                    name.clone(),
                    &actual,
                )
                .map_err(WorkerServiceError::TypeChecker)?;
            self.decide_with(
                &self.audit.denials_only(),
                auth,
                self.access_request(auth, access, operation),
                checks,
                surface,
            )
            .await
            .map_err(AuthServiceError::Unauthorized)?;
            return Err(WorkerServiceError::Internal(
                "tool allocation and ordinary admission decisions disagree".into(),
            ));
        }
        self.authorize_fresh_tool_owner(
            auth,
            &identity,
            &name,
            definition,
            &command_path,
            input,
            access,
            surface,
        )
        .await?;
        self.require_pinned_command_path(
            environment_id,
            &name,
            requested_path,
            &command_path,
            expected_deployment_revision,
            Some(state.deployment_revision),
        )
        .await?;
        let admitted_activation = golem_common::serialization::serialize(&(&identity, &activation))
            .map_err(WorkerServiceError::Internal)?;
        Ok((
            target,
            identity,
            command_path,
            final_key,
            admitted_activation,
        ))
    }

    /// Requires that `requested_path` names the command `command_path` in the deployment that
    /// `expected_deployment_revision` names. The owner of a standalone tool request takes its
    /// identity from `command_path`, which the deployment with `selected_revision` gave before
    /// authorization, and an alias can name another command in the pinned deployment. The check
    /// reads the stored presentation of the pinned deployment, as the selection does, and no
    /// upstream tool. The root has no aliases, so it needs no check.
    async fn require_pinned_command_path(
        &self,
        environment_id: EnvironmentId,
        name: &ToolName,
        requested_path: &[String],
        command_path: &[String],
        expected_deployment_revision: Option<DeploymentRevision>,
        selected_revision: Option<DeploymentRevision>,
    ) -> WorkerResult<()> {
        let (Some(expected), Some(actual)) = (expected_deployment_revision, selected_revision)
        else {
            return Ok(());
        };
        if expected == actual || requested_path.is_empty() {
            return Ok(());
        }
        let pinned = self
            .component_service
            .get_tool_deployment_state_at_revision(environment_id, expected)
            .await?;
        let presented = pinned.as_ref().and_then(|state| {
            let activation = state
                .declaration_activation(name, &ToolBindingOwner::Declaration)
                .ok()
                .flatten();
            presented_command_path(state, activation.as_ref(), name, requested_path)
                .ok()
                .flatten()
        });
        if presented.as_deref() == Some(command_path) {
            Ok(())
        } else {
            Err(WorkerExecutorError::DeploymentRevisionMismatch { expected, actual }.into())
        }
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
        expected_deployment_revision: Option<DeploymentRevision>,
        auth: &AuthCtx,
    ) -> WorkerResult<Vec<String>> {
        let (definition, deployment_revision) = self
            .effective_tool_definition(
                component,
                owner,
                tool_name,
                expected_deployment_revision,
                auth,
            )
            .await?;
        definition
            .canonical_command_path(command_path)
            .ok_or_else(|| {
                missing_tool_error(
                    expected_deployment_revision,
                    deployment_revision,
                    format!(
                        "command path {command_path:?} does not name a command of tool '{tool_name}'"
                    ),
                )
            })
    }
}

/// The error of a tool lookup that found no tool or command. When the request names another
/// deployment revision than the one that the lookup read, the revision mismatch is the error: the
/// named deployment can have the tool.
fn missing_tool_error(
    expected: Option<DeploymentRevision>,
    actual: DeploymentRevision,
    details: String,
) -> WorkerServiceError {
    match expected {
        Some(expected) if expected != actual => {
            WorkerExecutorError::DeploymentRevisionMismatch { expected, actual }.into()
        }
        _ => WorkerServiceError::TypeChecker(details),
    }
}

/// The canonical form of `command_path` in the presentation that `state` has of the standalone
/// tool `name`, where `activation` is the declaration activation of `name` in `state`: the
/// effective definition of the declaration, or else the command presentation of the
/// middlewares of an imported tool, which keeps the path when the middlewares present no
/// commands. It reads only the deployment state and no upstream tool. `None` when the path names
/// no command in the presentation. The root has no aliases.
fn presented_command_path(
    state: &ToolDeploymentState,
    activation: Option<&ToolActivationSnapshot>,
    name: &ToolName,
    command_path: &[String],
) -> WorkerResult<Option<Vec<String>>> {
    if command_path.is_empty() {
        return Ok(Some(Vec::new()));
    }
    if let Some(activation) = activation {
        return Ok(WorkerService::tool_definition(activation).canonical_command_path(command_path));
    }
    let registrations = state
        .registered_tool_middlewares
        .values()
        .cloned()
        .collect::<Vec<_>>();
    let configuration = &state.tool_middleware_configuration;
    Ok(
        golem_common::model::tool_middleware::compile::tool_middleware_command_presentation(
            &registrations,
            &configuration.universal,
            configuration.environment_bindings.get(name),
            None,
        )
        .map_err(WorkerServiceError::TypeChecker)?
        .map_or_else(
            || Some(command_path.to_vec()),
            |definition| definition.canonical_command_path(command_path),
        ),
    )
}

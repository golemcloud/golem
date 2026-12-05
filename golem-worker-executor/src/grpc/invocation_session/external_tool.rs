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

use super::*;
use crate::durable_host::schema_value_stream::contains_stream;
use crate::grpc::invocation::CanStartWorker;
use crate::model::LookupResult;
use crate::services::{HasActiveAgents, HasEnvironmentStateService};
use crate::worker::ResultOrSubscription;
use golem_api_grpc::proto::golem::worker::{AgentInvocationMode, ExternalToolInvocation};
use golem_common::model::RESERVED_TYPE_TAG;
use golem_common::model::agent::AgentTarget;
use golem_common::model::{InvocationRequestKey, OwnedAgentId};
use golem_common::schema::TypedSchemaValue;

fn standalone_invocation_identity(
    request: &InvocationStart,
    tool: &ExternalToolInvocation,
    agent_id: AgentId,
) -> Result<
    Option<(
        golem_common::model::InvocationId,
        golem_common::model::component::ComponentId,
    )>,
    WorkerExecutorError,
> {
    if !tool.fresh_owner || agent_id.type_tag() == RESERVED_TYPE_TAG {
        return Ok(None);
    }
    let component_id = request.component_id()?.ok_or_else(|| {
        WorkerExecutorError::invalid_request("a standalone tool owner requires component_id")
    })?;
    let invocation_id = request
        .idempotency_key
        .as_ref()
        .ok_or_else(|| {
            WorkerExecutorError::invalid_request(
                "a standalone tool owner requires its invocation ID",
            )
        })?
        .value
        .parse::<golem_common::model::InvocationId>()
        .map_err(|error| WorkerExecutorError::invalid_request(error.to_string()))?;
    Ok(Some((invocation_id, component_id)))
}

fn validate_live_stream_mode(
    tool: &ExternalToolInvocation,
    mode: AgentInvocationMode,
    scheduled: bool,
) -> Result<bool, WorkerExecutorError> {
    let streaming = tool.stdin || tool.stdout || tool.stderr;
    if streaming && (mode != AgentInvocationMode::Await || scheduled) {
        return Err(WorkerExecutorError::invalid_request(
            "live streams require an attached Await invocation session",
        ));
    }
    Ok(streaming)
}

impl<Ctx, Svcs> WorkerExecutorImpl<Ctx, Svcs>
where
    Ctx: WorkerCtx,
    Svcs: HasAll<Ctx> + UsesAllDeps<Ctx = Ctx> + Send + Sync + 'static,
{
    pub(super) async fn invoke_external_tool_internal(
        &self,
        request: &InvocationStart,
        acceptance_committed: tokio::sync::oneshot::Sender<()>,
        accepted: tokio::sync::oneshot::Sender<AcceptedInvocation>,
        scope: &crate::worker::tasks::TaskScope,
    ) -> Result<AgentInvocationOutput, WorkerExecutorError> {
        use golem_api_grpc::proto::golem::worker::AgentInvocationMode as Mode;

        let tool = request
            .external_tool
            .as_ref()
            .ok_or_else(|| WorkerExecutorError::invalid_request("external_tool is required"))?;
        let AgentTarget::Id(agent_id) = request.agent_target()? else {
            return Err(WorkerExecutorError::invalid_request(
                "an external tool invocation names its owner by ID",
            ));
        };
        let owned = OwnedAgentId::new(request.environment_id()?, &agent_id);
        self.ensure_worker_belongs_to_this_executor(&owned.agent_id)?;
        let operation = golem_common::model::InvocationOperation::tool_operation(
            &tool.tool_name,
            &tool.command_path,
        );
        let env_overlay: golem_common::model::entity::EnvOverlay =
            tool.env_overlay.clone().into_iter().collect();
        golem_common::model::invocation_session_public::validate_env_overlay(&env_overlay)
            .map_err(WorkerExecutorError::invalid_request)?;
        let mode = request.mode();
        let standalone_identity = standalone_invocation_identity(request, tool, agent_id)?;
        let standalone = standalone_identity.is_some();
        let virtual_lookup = mode == Mode::Lookup && owned.agent_id.type_tag() == RESERVED_TYPE_TAG;
        if !tool.fresh_owner && owned.agent_id.type_tag() == RESERVED_TYPE_TAG && !virtual_lookup {
            return Err(WorkerExecutorError::invalid_request(
                "existing tool target must be a real agent",
            ));
        }
        // A fresh owner is created on the component that the request names.
        let fresh_owner_component = if tool.fresh_owner {
            Some(request.component_id()?.ok_or_else(|| {
                WorkerExecutorError::invalid_request(
                    "a fresh external tool owner requires component_id",
                )
            })?)
        } else {
            None
        };
        // An existing agent is named by its fingerprint, and the guard pins that incarnation in
        // every mode. A virtual receipt can also be observed without a fingerprint; its lookup
        // acquires only an existing owner and never starts it.
        let expected_fingerprint = match (tool.fresh_owner, request.expected_callee_fingerprint) {
            (false, Some(fingerprint)) => {
                Some(golem_common::model::AgentFingerprint(fingerprint.into()))
            }
            (false, None) if virtual_lookup => None,
            (true, None) => None,
            (true, Some(_)) => {
                return Err(WorkerExecutorError::invalid_request(
                    "a fresh external tool owner cannot have an expected agent fingerprint",
                ));
            }
            (false, None) => {
                return Err(WorkerExecutorError::invalid_request(
                    "an external tool invocation on an existing agent requires its expected agent fingerprint",
                ));
            }
        };
        let caller = crate::grpc::extract_caller(&request.caller)?;
        let context = self
            .limit_invocation_context_stack_depth(from_proto_invocation_context(&request.context));
        let scope_card: Option<ScopeCard> = request
            .scope_card
            .clone()
            .map(TryInto::try_into)
            .transpose()
            .map_err(WorkerExecutorError::permission_denied)?;
        if scope_card.is_some() && mode != Mode::Await {
            return Err(WorkerExecutorError::permission_denied(
                "scope cards are supported only for invoke-and-await",
            ));
        }
        let mut response = AgentInvocationOutput {
            result: AgentInvocationResult::AgentInitialization,
            consumed_fuel: None,
            invocation_status: None,
            component_revision: None,
            agent_id: Some(owned.agent_id),
            idempotency_key: None,
            oplog_index: None,
            agent_fingerprint: None,
            background_failure: None,
        };
        if mode == Mode::Lookup {
            let key = request
                .idempotency_key
                .clone()
                .ok_or_else(|| {
                    WorkerExecutorError::invalid_request(
                        "external tool lookup requires an invocation identity",
                    )
                })?
                .value
                .parse::<golem_common::model::InvocationId>()
                .map_err(|error| {
                    WorkerExecutorError::invalid_request(format!(
                        "invalid invocation identity: {error}"
                    ))
                })?;
            response.idempotency_key = Some(key);
            let (worker, metadata, _response_lease) = if let Some(expected) = expected_fingerprint {
                // The guard pins the named incarnation, and the response describes that worker,
                // so a delete or re-create between reads cannot answer for another incarnation.
                let (worker, response_lease) =
                    Worker::get_exact_existing_suspended_for_response(self, &owned, Some(expected))
                        .await?;
                let bound = scope
                    .bind(&worker.tasks)
                    .map_err(WorkerExecutorError::runtime);
                worker
                    .deleted_incarnation_as_not_found(Some(expected), bound)
                    .await?;
                let metadata = Worker::<Ctx>::get_latest_metadata(self, &owned)
                    .await?
                    .filter(|metadata| metadata.fingerprint == expected)
                    .ok_or_else(|| WorkerExecutorError::worker_not_found(owned.agent_id()))?;
                (worker, metadata, response_lease)
            } else {
                let metadata = Worker::<Ctx>::get_latest_metadata(self, &owned).await?;
                let Some(metadata) = metadata else {
                    response.invocation_status = Some(InvocationStatus::Unknown);
                    publish_acceptance(
                        acceptance_committed,
                        accepted,
                        &owned.agent_id,
                        &key,
                        None,
                    )?;
                    return Ok(response);
                };
                let (worker, response_lease) =
                    Worker::get_exact_existing_suspended_for_response(self, &owned, None).await?;
                scope
                    .bind(&worker.tasks)
                    .map_err(WorkerExecutorError::runtime)?;
                (worker, metadata, response_lease)
            };
            response.component_revision = Some(metadata.last_known_status.component_revision);
            response.agent_fingerprint = Some(metadata.fingerprint);
            match worker.lookup_invocation_result(&key).await? {
                LookupResult::Complete(Ok(mut output)) => {
                    output.agent_id = response.agent_id;
                    output.idempotency_key = response.idempotency_key;
                    output.invocation_status = Some(InvocationStatus::Complete);
                    response = output;
                }
                LookupResult::Complete(Err(WorkerExecutorError::InvocationCancelled)) => {
                    response.invocation_status = Some(InvocationStatus::Cancelled)
                }
                LookupResult::Complete(Err(error)) => return Err(error),
                LookupResult::Pending => {
                    response.invocation_status = Some(InvocationStatus::Pending)
                }
                LookupResult::New | LookupResult::Interrupted => {
                    response.invocation_status = Some(InvocationStatus::Unknown)
                }
            }
            publish_acceptance(
                acceptance_committed,
                accepted,
                &owned.agent_id,
                &key,
                response.component_revision,
            )?;
            return Ok(response);
        }
        let request_key: InvocationRequestKey = request
            .request_key
            .clone()
            .ok_or_else(|| WorkerExecutorError::invalid_request("request_key is required"))?
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;
        let owner_key = request_key.owner_key(&operation);
        if let Some(component_id) = fresh_owner_component.filter(|_| !standalone)
            && owned.agent_id
                != AgentId::external_tool_owner(owned.environment_id, component_id, &owner_key)
        {
            return Err(WorkerExecutorError::invalid_request(
                "virtual owner identity does not match the prepared request",
            ));
        }
        let raw = tool.input.clone().ok_or_else(|| {
            WorkerExecutorError::invalid_request("external tool input is required")
        })?;
        let encoded_len = raw.encoded_len();
        let graph: SchemaGraph = raw
            .graph
            .ok_or_else(|| {
                WorkerExecutorError::invalid_request("external tool input schema is required")
            })?
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;
        let value = decode_invocation_input(raw.value.ok_or_else(|| {
            WorkerExecutorError::invalid_request("external tool input value is required")
        })?)
        .map_err(WorkerExecutorError::invalid_request)?;
        golem_common::schema::validation::validate_value(&graph, &graph.root, &value).map_err(
            |errors| {
                WorkerExecutorError::invalid_request(
                    errors
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", "),
                )
            },
        )?;
        if contains_stream(&value) {
            return Err(WorkerExecutorError::invalid_request(
                "typed tool input cannot contain streams; use the stdin attachment",
            ));
        }
        let streaming = validate_live_stream_mode(tool, mode, request.schedule_at.is_some())?;
        if let Some((invocation_id, component_id)) = standalone_identity {
            let existing = Worker::<Ctx>::get_latest_metadata(self, &owned).await?;
            if let Some(existing) = existing {
                let matches = existing.component_id == component_id
                    && existing.owner_kind == golem_common::model::agent::OwnerKind::StandaloneTool
                    && existing.standalone_tool.as_ref().is_some_and(|accepted| {
                        accepted.tool_name.as_str() == tool.tool_name
                            && accepted.command_path == tool.command_path
                            && accepted.invocation_id == invocation_id
                    });
                if !matches {
                    return Err(WorkerExecutorError::CreateIdempotencyKeyConflict { agent_id });
                }
            } else {
                let component = self
                    .component_service()
                    .get_metadata(component_id, None)
                    .await?;
                if component.environment_id != owned.environment_id {
                    return Err(WorkerExecutorError::invalid_request(
                        "standalone owner environment does not match the component",
                    ));
                }
                let tool_name: golem_common::model::tool::ToolName = tool
                    .tool_name
                    .clone()
                    .try_into()
                    .map_err(WorkerExecutorError::invalid_request)?;
                let deployment = self
                    .environment_state_service()
                    .get_live_tool_deployment_state(
                        owned.environment_id,
                        component.id,
                        component.revision,
                    )
                    .await
                    .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?
                    .ok_or_else(|| {
                        WorkerExecutorError::invalid_request("tool is not registered")
                    })?;
                let registered = deployment.registered_tools.get(&tool_name).ok_or_else(|| {
                    WorkerExecutorError::invalid_request("tool is not registered")
                })?;
                if !matches!(
                    registered.registration.source,
                    golem_common::model::tool::ToolSource::Component { .. }
                ) {
                    return Err(WorkerExecutorError::invalid_request(
                        "standalone durable owners require a component tool",
                    ));
                }
                if agent_id
                    != AgentId::standalone_tool_invocation(
                        owned.environment_id,
                        registered.type_id,
                        invocation_id,
                    )
                {
                    return Err(WorkerExecutorError::invalid_request(
                        "standalone owner identity does not match the invocation",
                    ));
                }
                let owner =
                    golem_common::model::tool::ToolBindingOwner::ComponentBaseline { component_id };
                let activation = match crate::services::environment_state::get_tool_activation_from_deployment(
                    Some(&deployment),
                    &owner,
                    &tool_name,
                )
                    .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?
                {
                    crate::services::environment_state::ToolActivationOutcome::Ready(activation) => activation,
                    crate::services::environment_state::ToolActivationOutcome::NotBound => {
                        return Err(WorkerExecutorError::permission_denied("tool is not bound to component owner"));
                    }
                    crate::services::environment_state::ToolActivationOutcome::NotRegistered => {
                        return Err(WorkerExecutorError::invalid_request("tool is not registered"));
                    }
                };
                crate::worker::require_expected_tool_deployment_revision(
                    tool.expected_deployment_revision
                        .map(golem_common::model::deployment::DeploymentRevision::try_from)
                        .transpose()
                        .map_err(WorkerExecutorError::invalid_request)?,
                    activation.registered_tool.deployment_revision,
                )?;
                crate::worker::require_canonical_command_path(
                    &activation,
                    &tool_name,
                    &tool.command_path,
                )?;
                self.active_agents()
                    .get_or_add_standalone_tool(
                        self,
                        &owned,
                        component_id,
                        component.revision,
                        golem_common::model::oplog::StandaloneToolInvocation {
                            tool_name,
                            command_path: tool.command_path.clone(),
                            invocation_id,
                            caller: caller.clone(),
                            activation: *activation,
                        },
                        &context,
                    )
                    .await?;
            }
        }
        if let Some(component_id) = fresh_owner_component.filter(|_| !standalone)
            && mode == Mode::Schedule
            && let Some(timestamp) = request.schedule_at.as_ref()
        {
            let component = self
                .component_service()
                .get_metadata(component_id, None)
                .await?;
            if component.environment_id != owned.environment_id {
                return Err(WorkerExecutorError::invalid_request(
                    "external tool owner environment does not match the component environment",
                ));
            }
            let tool_name = tool
                .tool_name
                .clone()
                .try_into()
                .map_err(WorkerExecutorError::invalid_request)?;
            let owner = golem_common::model::tool::ToolBindingOwner::ComponentBaseline {
                component_id: component.id,
            };
            let activation = match self
                .environment_state_service()
                .get_tool_activation(
                    owned.environment_id,
                    component.id,
                    component.revision,
                    &owner,
                    &tool_name,
                )
                .await
                .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?
            {
                crate::services::environment_state::ToolActivationOutcome::Ready(activation) => {
                    activation
                }
                crate::services::environment_state::ToolActivationOutcome::NotBound => {
                    return Err(WorkerExecutorError::permission_denied(
                        "tool is not bound to component owner",
                    ));
                }
                crate::services::environment_state::ToolActivationOutcome::NotRegistered => {
                    return Err(WorkerExecutorError::invalid_request(
                        "tool is not registered",
                    ));
                }
            };
            crate::worker::require_expected_tool_deployment_revision(
                tool.expected_deployment_revision
                    .map(golem_common::model::deployment::DeploymentRevision::try_from)
                    .transpose()
                    .map_err(WorkerExecutorError::invalid_request)?,
                activation.registered_tool.deployment_revision,
            )?;
            crate::worker::require_canonical_command_path(
                &activation,
                &tool_name,
                &tool.command_path,
            )?;
            if !(0..1_000_000_000).contains(&timestamp.nanos) {
                return Err(WorkerExecutorError::invalid_request(
                    "invalid schedule timestamp",
                ));
            }
            let at = jiff::Timestamp::new(timestamp.seconds, timestamp.nanos)
                .map_err(|_| WorkerExecutorError::invalid_request("invalid schedule timestamp"))?;
            let _account_id: golem_common::model::account::AccountId = request
                .component_owner_account_id
                .ok_or_else(|| WorkerExecutorError::invalid_request("account_id not found"))?
                .try_into()
                .map_err(WorkerExecutorError::invalid_request)?;
            let worker = self
                .active_agents()
                .get_or_add_ephemeral_external_tool_pinned(
                    self,
                    component_id,
                    owned.environment_id,
                    &owner_key,
                    component.revision,
                    &context,
                    caller.clone(),
                )
                .await?;
            scope
                .bind(&worker.tasks)
                .map_err(WorkerExecutorError::runtime)?;
            let metadata = worker.get_initial_worker_metadata();
            let key = request_key
                .finalize(metadata.agent_id, metadata.fingerprint, &operation)
                .id();
            response.idempotency_key = Some(key);
            let invocation = AgentInvocation::ExternalTool {
                idempotency_key: key,
                tool_name,
                command_path: tool.command_path.clone(),
                input: Box::new(TypedSchemaValue::new(graph, value)),
                stdin: false,
                stdout: false,
                stderr: false,
                activation,
                ancestors: Default::default(),
                invocation_context: context.clone(),
                caller: caller.clone(),
                scope_card,
                env_overlay,
            };
            worker.schedule_invocation(invocation, at).await?;
            response.agent_fingerprint = Some(worker.get_initial_worker_metadata().fingerprint);
            response.component_revision = Some(component.revision);
            publish_acceptance(
                acceptance_committed,
                accepted,
                &owned.agent_id,
                &key,
                response.component_revision,
            )?;
            return Ok(response);
        }
        if let Some(component_id) = fresh_owner_component.filter(|_| !standalone) {
            self.active_agents()
                .get_or_add_ephemeral_external_tool(
                    self,
                    component_id,
                    owned.environment_id,
                    &owner_key,
                    &context,
                    caller.clone(),
                )
                .await?;
        }
        // A missing, replaced or deleting incarnation is answered before the call reads or
        // prepares it. A deletion that starts later cancels this session and waits for it before
        // it stops the agent.
        let (worker, _response_lease) =
            Worker::get_exact_existing_suspended_for_response(self, &owned, expected_fingerprint)
                .await?;
        let bound = scope
            .bind(&worker.tasks)
            .map_err(WorkerExecutorError::runtime);
        worker
            .deleted_incarnation_as_not_found(expected_fingerprint, bound)
            .await?;
        let metadata = worker.get_latest_worker_metadata().await;
        let key = standalone_identity.map(|(id, _)| id).unwrap_or_else(|| {
            request_key
                .finalize(owned.agent_id, metadata.fingerprint, &operation)
                .id()
        });
        response.idempotency_key = Some(key);
        response.component_revision = Some(metadata.last_known_status.component_revision);
        response.agent_fingerprint = Some(metadata.fingerprint);
        if streaming && let Some((prepared, _)) = worker.native_tool_session(&key).await? {
            response.component_revision =
                Some(prepared.attempt.invocation.target_component_revision);
        }
        let expected_deployment_revision = tool
            .expected_deployment_revision
            .map(golem_common::model::deployment::DeploymentRevision::try_from)
            .transpose()
            .map_err(WorkerExecutorError::invalid_request)?;
        let invocation = worker
            .prepare_external_tool_invocation(
                key,
                tool.tool_name
                    .clone()
                    .try_into()
                    .map_err(WorkerExecutorError::invalid_request)?,
                tool.command_path.clone(),
                TypedSchemaValue::new(graph, value),
                tool.stdin,
                tool.stdout,
                tool.stderr,
                expected_deployment_revision,
                context,
                caller,
                scope_card,
                env_overlay,
            )
            .await?;
        if !streaming
            && !(mode == Mode::Schedule && request.schedule_at.is_some())
            && worker.lookup_invocation_result(&key).await? != LookupResult::New
        {
            publish_acceptance(
                acceptance_committed,
                accepted,
                &owned.agent_id,
                &key,
                response.component_revision,
            )?;
            if mode == Mode::Await {
                let mut output = worker.await_enqueued_invocation(key).await?;
                output.agent_id = response.agent_id;
                output.idempotency_key = Some(key);
                return Ok(output);
            }
            return Ok(response);
        }
        if streaming {
            let component = self
                .component_service()
                .get_metadata(metadata.component_id, response.component_revision)
                .await?;
            let mut pinned_request = request.clone();
            pinned_request.expected_callee_fingerprint = Some(metadata.fingerprint.0.into());
            let durable_request = build_durable_streaming_request(
                &pinned_request,
                owned.agent_id,
                None,
                &component.metadata,
                component.revision,
                metadata.fingerprint,
                invocation,
                encoded_len,
                acceptance_committed,
                self.services
                    .config()
                    .limits
                    .live_stream_event_broadcast_capacity
                    .get(),
            )?;
            let acceptance = worker
                .accept_durable_streaming_invocation(durable_request)
                .await?;
            accepted
                .send(AcceptedInvocation {
                    agent_id: owned.agent_id,
                    idempotency_key: key,
                    component_revision: response.component_revision,
                    durable_streams: Some(acceptance.streams),
                    prepared: Some(acceptance.prepared),
                    durable_replayed: acceptance.replayed,
                    joined_origin_observer: acceptance.joined_origin_observer,
                    queued: None,
                })
                .map_err(|_| {
                    WorkerExecutorError::runtime(
                        "invocation session ended before durable acceptance",
                    )
                })?;
            Worker::start_if_needed(worker.clone()).await?;
        } else if mode == Mode::Schedule && request.schedule_at.is_some() {
            let timestamp = request.schedule_at.as_ref().unwrap();
            if !(0..1_000_000_000).contains(&timestamp.nanos) {
                return Err(WorkerExecutorError::invalid_request(
                    "invalid schedule timestamp",
                ));
            }
            let at = jiff::Timestamp::new(timestamp.seconds, timestamp.nanos)
                .map_err(|_| WorkerExecutorError::invalid_request("invalid schedule timestamp"))?;
            let _account_id: golem_common::model::account::AccountId = request
                .component_owner_account_id
                .ok_or_else(|| WorkerExecutorError::invalid_request("account_id not found"))?
                .try_into()
                .map_err(WorkerExecutorError::invalid_request)?;
            worker.schedule_invocation(invocation, at).await?;
            publish_acceptance(
                acceptance_committed,
                accepted,
                &owned.agent_id,
                &key,
                response.component_revision,
            )?;
            return Ok(response);
        } else {
            let result = worker.clone().invoke(invocation).await?;
            if let ResultOrSubscription::Finished(Err(error)) = result {
                return Err(error);
            }
            publish_acceptance(
                acceptance_committed,
                accepted,
                &owned.agent_id,
                &key,
                response.component_revision,
            )?;
            Worker::start_if_needed(worker.clone()).await?;
            if mode == Mode::Schedule {
                return Ok(response);
            }
        }
        let mut output = worker.await_enqueued_invocation(key).await?;
        output.agent_id = response.agent_id;
        output.idempotency_key = Some(key);
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::{standalone_invocation_identity, validate_live_stream_mode};
    use crate::grpc::invocation_session::InvocationStart;
    use golem_api_grpc::proto::golem::worker::{AgentInvocationMode, ExternalToolInvocation};
    use golem_common::model::component::ComponentId;
    use golem_common::model::{AgentId, IdempotencyKey, InvocationId};
    use golem_service_base::error::worker_executor::WorkerExecutorError;
    use test_r::test;

    #[test]
    fn standalone_request_requires_both_component_and_invocation_identity() {
        let tool = ExternalToolInvocation {
            fresh_owner: true,
            ..Default::default()
        };
        let agent = AgentId::from_parts(7, 1);
        let component = ComponentId(uuid::Uuid::from_u128(41));
        let invocation = InvocationId(uuid::Uuid::from_u128(42));
        let valid = InvocationStart {
            component_id: Some(component.into()),
            idempotency_key: Some(IdempotencyKey::new(invocation.to_string()).into()),
            ..Default::default()
        };
        assert_eq!(
            standalone_invocation_identity(&valid, &tool, agent).unwrap(),
            Some((invocation, component))
        );
        let mut malformed = valid.clone();
        malformed.component_id = None;
        assert!(matches!(
            standalone_invocation_identity(&malformed, &tool, agent),
            Err(WorkerExecutorError::InvalidRequest { .. })
        ));
        for key in [None, Some(IdempotencyKey::new("not-a-uuid".into()).into())] {
            let mut malformed = valid.clone();
            malformed.idempotency_key = key;
            assert!(matches!(
                standalone_invocation_identity(&malformed, &tool, agent),
                Err(WorkerExecutorError::InvalidRequest { .. })
            ));
        }
        assert_eq!(
            standalone_invocation_identity(&valid, &tool, AgentId::from_parts(0, 1)).unwrap(),
            None
        );
        assert_eq!(
            standalone_invocation_identity(&valid, &ExternalToolInvocation::default(), agent)
                .unwrap(),
            None
        );
    }

    #[test]
    fn stderr_only_requires_an_attached_await_session() {
        let tool = ExternalToolInvocation {
            stderr: true,
            ..Default::default()
        };

        assert!(validate_live_stream_mode(&tool, AgentInvocationMode::Await, false).unwrap());
        assert!(validate_live_stream_mode(&tool, AgentInvocationMode::Schedule, false).is_err());
        assert!(validate_live_stream_mode(&tool, AgentInvocationMode::Await, true).is_err());
    }
}

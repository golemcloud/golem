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

//! The environment-scoped invocation reads and cancel.

use super::{
    AgentAccess, AgentPermission, WorkerResult, WorkerService, WorkerServiceError,
    native_tool_result,
};
use crate::api::invocation::{
    Invocation, InvocationBackgroundFailure, InvocationCancellation, InvocationFailure,
    InvocationKind, InvocationMethodResult, InvocationOutcome, InvocationPage, InvocationState,
    InvocationSummary, InvocationToolResult,
};
use crate::service::worker::ExistingAgent;
use crate::service::worker::InvocationCallerRead;
use golem_api_grpc::proto::golem::worker::{Cursor, InvocationStart};
use golem_api_grpc::proto::golem::workerexecutor::v1 as executor;
use golem_common::SafeDisplay;
use golem_common::model::authority::{
    CatalogOperation, InvocationOwner as DecisionInvocationOwner, InvocationTarget, Operation,
    Resource, Target, ToolTarget,
};
use golem_common::model::caller::{Caller, ClaimVisibility, PublicCaller};
use golem_common::model::card::owner::ToolOwnerPattern;
use golem_common::model::card::{
    AgentInvocationIdPattern, AgentResourcePattern, AgentVerb, ClassPermissionTarget,
    OplogResourcePattern, OplogVerb, PermissionTarget, ToolResourcePattern, ToolVerb,
};
use golem_common::model::environment::{EnvironmentId, EnvironmentIdentity};
use golem_common::model::oplog::{OplogCursor, OplogIndex};
use golem_common::model::tool::{ToolBindingOwner, ToolName};
use golem_common::model::{
    AgentId, AgentInvocationResult, BackgroundFailure, IdempotencyKey, InvocationOwner,
    OwnedAgentId, OwnedInvocationId, RESERVED_TYPE_TAG, StandaloneToolInvocation,
};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::GetOplogResponse;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::auth::surface::Surface;
use jiff::Timestamp;
use std::time::SystemTime;
use tracing::warn;

enum ToolInvocationAccess {
    Interrupt,
    Resume,
    Oplog { start: Option<u64>, count: u64 },
}

pub(super) struct InvocationAgent {
    pub(super) agent_id: OwnedAgentId,
    pub(super) metadata: golem_common::model::agent::AgentMetadataDto,
    component: Option<golem_service_base::model::component::Component>,
    pub(super) account_id: golem_common::model::account::AccountId,
    /// The caller that the decision on this agent named. A control records it as its requester.
    pub(super) requester: golem_common::model::caller::Caller,
}

/// The most request entries that one shown-claims read authorizes. The request entry of an
/// invocation changes once, when a pending invocation starts.
const MAX_CLAIMS_READS: usize = 3;

/// A tool-owned invocation that the caller may not read, or whose tool, owner or invocation
/// does not exist, answers as the invocation that the request names being unknown. The answer
/// then tells a caller neither which tool names exist nor which commands a tool has.
fn unknown_tool_invocation(
    id: &OwnedInvocationId,
    error: WorkerServiceError,
) -> WorkerServiceError {
    match (id.owner(), error) {
        (
            InvocationOwner::Tool(_),
            WorkerServiceError::AgentAccessDenied { .. }
            | WorkerServiceError::AgentNotFound(_)
            | WorkerServiceError::InvocationNotFound(_),
        ) => WorkerServiceError::InvocationNotFound(id.to_string()),
        (_, error) => error,
    }
}

/// The filters and page of an invocation listing.
#[derive(Debug, Clone, Default)]
pub struct InvocationListQuery {
    pub operation: Option<String>,
    pub states: Vec<InvocationState>,
    pub kind: Option<InvocationKind>,
    pub since: Option<Timestamp>,
    pub until: Option<Timestamp>,
    pub page_size: Option<u32>,
    pub cursor: Option<String>,
}

impl WorkerService {
    pub async fn get_invocation(
        &self,
        environment_id: EnvironmentId,
        invocation_id: &OwnedInvocationId,
        claims: ClaimVisibility,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<Invocation> {
        self.read_invocation(
            environment_id,
            invocation_id,
            Some(claims),
            auth_ctx,
            surface,
        )
        .await
    }

    /// The invocation, with its caller unless `caller_claims` is `None`.
    async fn read_invocation(
        &self,
        environment_id: EnvironmentId,
        invocation_id: &OwnedInvocationId,
        caller_claims: Option<ClaimVisibility>,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<Invocation> {
        let read = AgentAccess::on_named_invocation(
            CatalogOperation::ReadInvocation,
            invocation_id,
            AgentPermission::Agent(AgentVerb::View, AgentResourcePattern::Any),
        );
        let (agent_id, agent) = async {
            let agent_id = self
                .invocation_address(environment_id, invocation_id, &auth_ctx)
                .await?;
            let agent = self
                .agent_for_invocation_read(environment_id, &agent_id, &auth_ctx, &read, surface)
                .await?;
            Ok((agent_id, agent))
        }
        .await
        .map_err(|error| unknown_tool_invocation(invocation_id, error))?;
        let mut details = self
            .worker_client
            .get_invocation(
                &agent_id,
                &invocation_id.id(),
                environment_id,
                // A shown-claims read takes its caller from the authorized reads below.
                match caller_claims {
                    Some(ClaimVisibility::Hidden) => InvocationCallerRead::Hidden,
                    Some(ClaimVisibility::Shown) | None => InvocationCallerRead::Skip,
                },
                auth_ctx.clone(),
            )
            .await?;
        // A pending invocation's request entry changes when it starts. A shown-claims read of a
        // changed entry gets no caller, so the new entry is authorized and read again.
        let mut authorized = Vec::new();
        while caller_claims.is_some_and(|claims| claims.is_shown())
            && let Some(index) = details.request_index
            && !authorized.contains(&index)
        {
            if agent.component.is_none() {
                // No card allows a read of the request entry of a standalone tool invocation, so
                // only the system reads its claims.
                let InvocationOwner::Tool(tool_name) = invocation_id.owner() else {
                    return Err(read.denied(agent_id));
                };
                let oplog_read = AgentAccess::new(
                    CatalogOperation::ReadToolInvocationOplog,
                    Resource::None,
                    Vec::new(),
                );
                let tool = ToolTarget {
                    environment_id,
                    tool_name: tool_name.clone(),
                };
                let (operation, checks) = oplog_read
                    .tool_invocation_decision(tool, invocation_id.id(), false)
                    .map_err(|error| WorkerServiceError::Internal(error.to_string()))?;
                self.decide(&auth_ctx, &oplog_read, operation, checks, surface)
                    .await
                    .map_err(|error| error.hide_denial(|| read.denied(agent_id)))?;
            }
            if authorized.len() == MAX_CLAIMS_READS {
                return Err(WorkerServiceError::Internal(format!(
                    "the request entry of invocation {invocation_id} kept changing"
                )));
            }
            if agent.component.is_some() {
                self.managed_agent(
                    &agent.agent_id,
                    Some(agent.metadata.fingerprint),
                    &auth_ctx,
                    &AgentAccess::new(
                        CatalogOperation::ReadAgentOplog,
                        Resource::None,
                        [AgentPermission::Oplog(OplogResourcePattern::range(
                            Some(index),
                            Some(index),
                        ))],
                    ),
                    surface,
                )
                .await
                // The oplog read is decided on the agent, but the request names the invocation, so a
                // denial answers as an unknown invocation, as a denial of the read itself does.
                .map_err(|error| match error {
                    WorkerServiceError::AgentAccessDenied { agent_id, .. } => read.denied(agent_id),
                    error => error,
                })?;
            }
            authorized.push(index);
            details = self
                .worker_client
                .get_invocation(
                    &agent_id,
                    &invocation_id.id(),
                    environment_id,
                    InvocationCallerRead::Shown {
                        request_index: index,
                    },
                    auth_ctx.clone(),
                )
                .await?;
        }
        let proto_summary = details
            .invocation
            .ok_or_else(|| WorkerServiceError::InvocationNotFound(invocation_id.to_string()))?;
        let caller = details
            .caller
            .map(PublicCaller::try_from)
            .transpose()
            .map_err(WorkerServiceError::Internal)?;
        let mut summary = summary_from_proto(&agent_id, environment_id, proto_summary)?;
        summary.invocation_id = invocation_id.to_string();
        let result = match summary.state {
            InvocationState::Completed
            | InvocationState::BackgroundFailed
            | InvocationState::Failed => {
                self.invocation_outcome(&agent, invocation_id, &summary, auth_ctx, surface)
                    .await?
            }
            _ => None,
        };
        Ok(Invocation {
            summary,
            result,
            caller,
        })
    }

    pub async fn list_invocations(
        &self,
        environment_id: EnvironmentId,
        agent_id: &AgentId,
        query: InvocationListQuery,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<InvocationPage> {
        self.require_agent_address(
            &OwnedAgentId::new(environment_id, agent_id),
            &auth_ctx,
            AgentVerb::View,
            AgentResourcePattern::Any,
            surface,
        )
        .await?;
        self.agent_for_invocation_read(
            environment_id,
            agent_id,
            &auth_ctx,
            &AgentAccess::new(
                CatalogOperation::ListInvocations,
                Resource::None,
                [AgentPermission::Agent(
                    AgentVerb::View,
                    AgentResourcePattern::Any,
                )],
            ),
            surface,
        )
        .await?;
        let request = executor::ListInvocationsRequest {
            operation: query.operation,
            states: query
                .states
                .into_iter()
                .map(|state| executor::InvocationLifecycleState::from(state) as i32)
                .collect(),
            kind: query
                .kind
                .map(|kind| executor::InvocationKind::from(kind) as i32),
            since: query.since.map(|since| prost_types::Timestamp {
                seconds: since.as_nanosecond().div_euclid(1_000_000_000) as i64,
                nanos: since.as_nanosecond().rem_euclid(1_000_000_000) as i32,
            }),
            until: query.until.map(|until| prost_types::Timestamp {
                seconds: until.as_nanosecond().div_euclid(1_000_000_000) as i64,
                nanos: until.as_nanosecond().rem_euclid(1_000_000_000) as i32,
            }),
            page_size: query.page_size.unwrap_or(0),
            cursor: query.cursor.map(|value| Cursor { value }),
            ..Default::default()
        };
        let page = self
            .worker_client
            .list_invocations(agent_id, request, environment_id, auth_ctx)
            .await?;
        Ok(InvocationPage {
            invocations: page
                .invocations
                .into_iter()
                .map(|summary| summary_from_proto(agent_id, environment_id, summary))
                .collect::<WorkerResult<_>>()?,
            next_cursor: page.next_cursor.map(|cursor| cursor.value),
        })
    }

    /// Every invocation that the caller started on the agent with `idempotency_key`. None is
    /// not found.
    pub async fn lookup_invocations(
        &self,
        environment_id: EnvironmentId,
        agent_id: Option<&AgentId>,
        idempotency_key: &IdempotencyKey,
        operation: Option<String>,
        tool_name: Option<&ToolName>,
        command: Option<&str>,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<Vec<InvocationSummary>> {
        if let Some(tool_name) = tool_name {
            if let Some(agent_id) = agent_id {
                self.require_agent_address(
                    &OwnedAgentId::new(environment_id, agent_id),
                    &auth_ctx,
                    AgentVerb::View,
                    AgentResourcePattern::Any,
                    surface,
                )
                .await?;
            }
            if operation.is_some() {
                return Err(WorkerServiceError::TypeChecker(
                    "operation and tool are mutually exclusive".into(),
                ));
            }
            self.agent_types
                .tool_type_id(environment_id, tool_name)
                .await?
                .ok_or_else(|| {
                    WorkerServiceError::InvocationNotFound(format!(
                        "no invocation of {tool_name} has this idempotency key"
                    ))
                })?;
            let mut paths = if let Some(command) = command {
                std::collections::BTreeSet::from([command
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()])
            } else {
                std::collections::BTreeSet::new()
            };
            let state = self.agent_types.tool_deployment(environment_id).await?;
            let activation = state
                .as_ref()
                .map(|state| {
                    state.declaration_activation(tool_name, &ToolBindingOwner::Declaration)
                })
                .transpose()
                .map_err(WorkerServiceError::TypeChecker)?
                .flatten();
            if let Some(activation) = activation {
                match tool_command_paths(Self::tool_definition(&activation), command) {
                    Ok(candidates) => paths.extend(candidates),
                    Err(WorkerServiceError::TypeChecker(_)) => {}
                    Err(error) => return Err(error),
                }
            } else if command.is_none() {
                // Without an authorized agent, a removed tool answers as an unknown one, so the
                // answer does not tell which tool names were deployed before.
                return Err(match agent_id {
                    Some(_) => WorkerServiceError::TypeChecker(format!(
                        "tool {tool_name} is no longer deployed; specify --command for invocation lookup"
                    )),
                    None => WorkerServiceError::InvocationNotFound(format!(
                        "no invocation of {tool_name} has this idempotency key"
                    )),
                });
            }
            let mut matches = Vec::new();
            for path in paths {
                if let Some(agent_id) = agent_id {
                    let operation =
                        golem_common::model::InvocationOperation::tool_operation(tool_name, &path);
                    match self
                        .lookup_agent_invocations(
                            environment_id,
                            agent_id,
                            idempotency_key,
                            Some(operation),
                            auth_ctx.clone(),
                            surface,
                        )
                        .await
                    {
                        Ok(found) => matches.extend(found),
                        Err(WorkerServiceError::InvocationNotFound(_)) => {}
                        Err(error) => return Err(error),
                    }
                } else {
                    let Some(scope) = self.rest_idempotency_scope(&auth_ctx) else {
                        continue;
                    };
                    let unique = StandaloneToolInvocation::unique_part(
                        environment_id,
                        tool_name,
                        Some(scope),
                        &path.join(" "),
                        Some(idempotency_key),
                    );
                    let id =
                        OwnedInvocationId::new(InvocationOwner::Tool(tool_name.clone()), unique);
                    match self
                        .read_invocation(environment_id, &id, None, auth_ctx.clone(), surface)
                        .await
                    {
                        Ok(found) => matches.push(found.summary),
                        Err(
                            WorkerServiceError::InvocationNotFound(_)
                            | WorkerServiceError::AgentNotFound(_),
                        ) => {}
                        Err(error) => return Err(error),
                    }
                }
            }
            if matches.is_empty() {
                return Err(WorkerServiceError::InvocationNotFound(format!(
                    "no invocation of {tool_name} has this idempotency key"
                )));
            }
            return Ok(matches);
        }
        if command.is_some() {
            return Err(WorkerServiceError::TypeChecker(
                "command requires tool".into(),
            ));
        }
        let agent_id = agent_id
            .ok_or_else(|| WorkerServiceError::TypeChecker("agent or tool is required".into()))?;
        self.lookup_agent_invocations(
            environment_id,
            agent_id,
            idempotency_key,
            operation,
            auth_ctx,
            surface,
        )
        .await
    }

    async fn lookup_agent_invocations(
        &self,
        environment_id: EnvironmentId,
        agent_id: &AgentId,
        idempotency_key: &IdempotencyKey,
        operation: Option<String>,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<Vec<InvocationSummary>> {
        self.require_agent_address(
            &OwnedAgentId::new(environment_id, agent_id),
            &auth_ctx,
            AgentVerb::View,
            AgentResourcePattern::Any,
            surface,
        )
        .await?;
        self.agent_for_invocation_read(
            environment_id,
            agent_id,
            &auth_ctx,
            &AgentAccess::new(
                CatalogOperation::ListInvocations,
                Resource::None,
                [AgentPermission::Agent(
                    AgentVerb::View,
                    AgentResourcePattern::Any,
                )],
            ),
            surface,
        )
        .await?;
        // A caller without a scope never started an invocation with a key.
        let invocations = match self.rest_idempotency_scope(&auth_ctx) {
            Some(scope) => {
                self.worker_client
                    .lookup_invocations(
                        agent_id,
                        &scope,
                        idempotency_key,
                        operation,
                        environment_id,
                        auth_ctx,
                    )
                    .await?
            }
            None => Vec::new(),
        };
        if invocations.is_empty() {
            return Err(WorkerServiceError::InvocationNotFound(format!(
                "no invocation of {agent_id} has this idempotency key"
            )));
        }
        invocations
            .into_iter()
            .map(|summary| summary_from_proto(agent_id, environment_id, summary))
            .collect()
    }

    /// Cancels a pending or scheduled invocation, or records the cancel request of a running one,
    /// and answers the invocation's state after the request.
    pub async fn cancel_invocation_by_id(
        &self,
        environment_id: EnvironmentId,
        invocation_id: &OwnedInvocationId,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<InvocationCancellation> {
        let (agent_id, agent) = async {
            let agent_id = self
                .invocation_address(environment_id, invocation_id, &auth_ctx)
                .await?;
            if agent_id.type_tag() == RESERVED_TYPE_TAG {
                return Err(WorkerServiceError::InvocationNotFound(
                    invocation_id.to_string(),
                ));
            }
            let agent = self
                .agent_for_invocation_read(
                    environment_id,
                    &agent_id,
                    &auth_ctx,
                    &AgentAccess::on_named_invocation(
                        CatalogOperation::CancelInvocation,
                        invocation_id,
                        AgentPermission::Agent(
                            AgentVerb::CancelInvocation,
                            AgentResourcePattern::InvocationId(AgentInvocationIdPattern::Uuid(
                                invocation_id.uuid(),
                            )),
                        ),
                    ),
                    surface,
                )
                .await?;
            Ok((agent_id, agent))
        }
        .await
        .map_err(|error| unknown_tool_invocation(invocation_id, error))?;
        // The executor rejects an unknown ID as an invalid request, so the ID is resolved first.
        // A terminal invocation is still asked: a request after its result reaches the
        // background work that runs until it settles.
        self.invocation_summary(environment_id, &agent_id, invocation_id, auth_ctx.clone())
            .await?;
        let accepted = self
            .worker_client
            .cancel_invocation(
                &agent_id,
                &invocation_id.id(),
                environment_id,
                Some(agent.requester),
                auth_ctx.clone(),
                Some(agent.metadata.fingerprint),
            )
            .await?;
        let summary = self
            .invocation_summary(environment_id, &agent_id, invocation_id, auth_ctx)
            .await?;
        // The executor accepts a cancel when it withdraws a pending invocation, which is then
        // `cancelled`, or when it records a request for code that still runs, also background
        // work after a recorded result. An invocation that is not terminal is still running.
        let requested = (accepted && summary.state != InvocationState::Cancelled)
            || !summary.state.is_terminal();
        Ok(InvocationCancellation { summary, requested })
    }

    pub async fn interrupt_tool_invocation(
        &self,
        environment_id: EnvironmentId,
        id: &OwnedInvocationId,
        auth: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<()> {
        let (agent_id, existing) = self
            .standalone_invocation_for_management(
                environment_id,
                id,
                &ToolInvocationAccess::Interrupt,
                &auth,
                surface,
            )
            .await?;
        self.worker_client
            .interrupt(
                &agent_id,
                environment_id,
                existing.metadata.fingerprint,
                auth,
            )
            .await
    }

    pub async fn resume_tool_invocation(
        &self,
        environment_id: EnvironmentId,
        id: &OwnedInvocationId,
        auth: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<()> {
        let (agent_id, existing) = self
            .standalone_invocation_for_management(
                environment_id,
                id,
                &ToolInvocationAccess::Resume,
                &auth,
                surface,
            )
            .await?;
        self.worker_client
            .resume(
                &agent_id,
                false,
                false,
                environment_id,
                existing.metadata.fingerprint,
                self.rest_caller(&auth),
                auth,
            )
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn get_tool_invocation_oplog(
        &self,
        environment_id: EnvironmentId,
        id: &OwnedInvocationId,
        from: Option<OplogIndex>,
        cursor: Option<OplogCursor>,
        count: u64,
        claims: ClaimVisibility,
        auth: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<GetOplogResponse> {
        let start = cursor
            .as_ref()
            .map(|cursor| cursor.next_oplog_index)
            .or(from.map(|index| index.as_u64()));
        let (agent_id, existing) = self
            .standalone_invocation_for_management(
                environment_id,
                id,
                &ToolInvocationAccess::Oplog { start, count },
                &auth,
                surface,
            )
            .await?;
        self.worker_client
            .get_oplog(
                &agent_id,
                if start.is_none() {
                    existing.retained_start
                } else {
                    from
                },
                cursor,
                count,
                None,
                claims,
                environment_id,
                existing.metadata.fingerprint,
                auth,
            )
            .await
    }

    async fn standalone_invocation_for_management(
        &self,
        environment_id: EnvironmentId,
        id: &OwnedInvocationId,
        access: &ToolInvocationAccess,
        auth: &AuthCtx,
        surface: Surface,
    ) -> WorkerResult<(AgentId, ExistingAgent)> {
        let InvocationOwner::Tool(name) = id.owner() else {
            let InvocationOwner::Agent(agent_id) = id.owner() else {
                unreachable!()
            };
            let read = AgentAccess::on_named_invocation(
                CatalogOperation::ReadInvocation,
                id,
                AgentPermission::Agent(AgentVerb::View, AgentResourcePattern::Any),
            );
            self.agent_for_invocation_read(environment_id, agent_id, auth, &read, surface)
                .await?;
            self.invocation_summary(environment_id, agent_id, id, auth.clone())
                .await?;
            return Err(WorkerServiceError::StandaloneInvocationRequired(
                id.to_string(),
            ));
        };
        let include_retained_start =
            matches!(access, ToolInvocationAccess::Oplog { start: None, .. });
        let resolved = async {
            let agent_id = self.invocation_address(environment_id, id, auth).await?;
            let existing = self
                .worker_client
                .get_metadata(
                    &agent_id,
                    environment_id,
                    include_retained_start,
                    auth.clone(),
                )
                .await?;
            let pin = existing
                .standalone_tool
                .as_ref()
                .ok_or_else(|| WorkerServiceError::InvocationNotFound(id.to_string()))?;
            if pin.invocation_id != id.id()
                || pin.tool_name != *name
                || pin.consumer.environment_id != environment_id
                || existing.metadata.agent_id != agent_id
                || existing.metadata.environment_id != environment_id
                || existing.metadata.owner_kind
                    != golem_common::model::agent::OwnerKind::StandaloneTool
            {
                return Err(WorkerServiceError::InvocationNotFound(id.to_string()));
            }
            pin.validate_owner(agent_id, environment_id, existing.component_id)
                .map_err(WorkerServiceError::Internal)?;
            Ok((agent_id, existing))
        }
        .await;
        let (agent_id, existing) = match resolved {
            Ok(resolved) => resolved,
            Err(error) => {
                let identity = self
                    .agent_types
                    .environment_identity(environment_id)
                    .await?;
                self.authorize_tool_invocation_management(
                    &identity,
                    name,
                    id,
                    access,
                    None,
                    auth,
                    &self.audit.denials_only(),
                    surface,
                )
                .await?;
                return Err(unknown_tool_invocation(id, error));
            }
        };
        let pin = existing.standalone_tool.as_ref().unwrap();
        self.authorize_tool_invocation_management(
            &pin.consumer,
            &pin.tool_name,
            id,
            access,
            existing.retained_start,
            auth,
            &self.audit,
            surface,
        )
        .await?;
        if include_retained_start
            && !existing
                .retained_start
                .is_some_and(|start| start >= OplogIndex::INITIAL)
        {
            return Err(WorkerServiceError::Internal(
                "Missing or invalid retained start in tool metadata".into(),
            ));
        }
        let summary = self
            .invocation_summary(environment_id, &agent_id, id, auth.clone())
            .await?;
        if summary.kind != Some(InvocationKind::Tool) {
            return Err(WorkerServiceError::Internal(
                "Standalone tool invocation has a non-tool summary".into(),
            ));
        }
        Ok((agent_id, existing))
    }

    #[allow(clippy::too_many_arguments)]
    async fn authorize_tool_invocation_management(
        &self,
        identity: &EnvironmentIdentity,
        name: &ToolName,
        id: &OwnedInvocationId,
        access: &ToolInvocationAccess,
        retained_start: Option<OplogIndex>,
        auth: &AuthCtx,
        audit: &golem_service_base::model::auth::audit::DecisionAudit,
        surface: Surface,
    ) -> WorkerResult<()> {
        let owner = ToolOwnerPattern::Tool {
            account: identity.account_email.clone(),
            application: identity.application_name.clone(),
            environment: identity.environment_name.clone(),
            tool: name.to_string(),
        };
        let (operation, check) = match access {
            ToolInvocationAccess::Interrupt | ToolInvocationAccess::Resume => {
                let (operation, verb) = match access {
                    ToolInvocationAccess::Interrupt => (
                        CatalogOperation::InterruptToolInvocation,
                        ToolVerb::Interrupt,
                    ),
                    _ => (CatalogOperation::ResumeToolInvocation, ToolVerb::Resume),
                };
                (
                    operation,
                    PermissionTarget::Tool(ClassPermissionTarget {
                        owner,
                        verb: Some(verb),
                        resource: ToolResourcePattern::AnyInvocation,
                    }),
                )
            }
            ToolInvocationAccess::Oplog { start, count } => (
                CatalogOperation::ReadToolInvocationOplog,
                PermissionTarget::Oplog(ClassPermissionTarget {
                    owner: owner.into(),
                    verb: Some(OplogVerb::Read),
                    resource: super::oplog_page_window(
                        start
                            .or(retained_start.map(|index| index.as_u64()))
                            .unwrap_or(1)
                            .max(1),
                        *count,
                        None,
                    ),
                }),
            ),
        };
        let operation = Operation::single(
            operation,
            Resource::None,
            Target::Invocation(InvocationTarget {
                invocation_id: id.id(),
                owner: DecisionInvocationOwner::Tool(ToolTarget {
                    environment_id: identity.environment_id,
                    tool_name: name.clone(),
                }),
            }),
        )
        .map_err(|error| WorkerServiceError::Internal(error.to_string()))?;
        self.decide_with(
            audit,
            auth,
            self.entry_request(auth, operation),
            vec![vec![check].into()],
            surface,
        )
        .await
        .map_err(|error| {
            error.hide_denial(|| WorkerServiceError::InvocationNotFound(id.to_string()))
        })?;
        Ok(())
    }

    async fn invocation_address(
        &self,
        environment_id: EnvironmentId,
        id: &OwnedInvocationId,
        _auth_ctx: &AuthCtx,
    ) -> WorkerResult<AgentId> {
        match id.owner() {
            InvocationOwner::Agent(agent_id) => Ok(*agent_id),
            InvocationOwner::Tool(name) => {
                let type_id = self
                    .agent_types
                    .tool_type_id(environment_id, name)
                    .await?
                    .ok_or_else(|| WorkerServiceError::InvocationNotFound(id.to_string()))?;
                Ok(AgentId::standalone_tool_invocation(
                    environment_id,
                    type_id,
                    id.id(),
                ))
            }
        }
    }

    /// The invocation owner after the caller is authorized for `access`. For the owner of a
    /// standalone tool invocation, `access` must name that invocation, and the decision is on the
    /// invocation that the tool owns: its starter may read or cancel it, and no card lets another
    /// caller do so.
    pub(super) async fn agent_for_invocation_read(
        &self,
        environment_id: EnvironmentId,
        agent_id: &AgentId,
        auth_ctx: &AuthCtx,
        access: &AgentAccess,
        surface: Surface,
    ) -> WorkerResult<InvocationAgent> {
        let owned = OwnedAgentId::new(environment_id, agent_id);
        let existing = match self
            .worker_client
            .get_metadata(agent_id, environment_id, false, auth_ctx.clone())
            .await
        {
            Ok(existing) => existing,
            Err(error) if super::is_agent_not_found(&error) => {
                self.authorize_missing(&owned, auth_ctx, access, surface)
                    .await?;
                return Err(WorkerServiceError::AgentNotFound(*agent_id));
            }
            Err(error) => return Err(error),
        };
        if let Some(pin) = &existing.standalone_tool {
            pin.validate_owner(*agent_id, environment_id, existing.component_id)
                .map_err(WorkerServiceError::Internal)?;
            let super::AccessTarget::Invocation { id, owner } = &access.other else {
                return Err(access.denied(*agent_id));
            };
            if *id != pin.invocation_id
                || owner.as_ref().is_some_and(
                    |owner| !matches!(owner, InvocationOwner::Tool(name) if *name == pin.tool_name),
                )
            {
                return Err(access.denied(*agent_id));
            }
            let starter =
                auth_ctx.is_system() || pin.caller.is_same_starter(&self.rest_caller(auth_ctx));
            let tool = ToolTarget {
                environment_id,
                tool_name: pin.tool_name.clone(),
            };
            let (operation, checks) = access
                .tool_invocation_decision(tool, pin.invocation_id, starter)
                .map_err(|error| WorkerServiceError::Internal(error.to_string()))?;
            self.decide(auth_ctx, access, operation, checks, surface)
                .await
                .map_err(|error| error.hide_denial(|| access.denied(*agent_id)))?;
            return Ok(InvocationAgent {
                agent_id: OwnedAgentId::new(environment_id, agent_id),
                metadata: existing.metadata,
                component: None,
                account_id: pin.consumer.account_id,
                requester: access.requester(auth_ctx, &self.golem_issuer.to_string()),
            });
        }
        let component = self
            .component_service
            .get_revision(
                existing.agent_component_id()?,
                existing.metadata.component_revision,
            )
            .await?;
        let agent = super::ManagedAgent {
            agent_id: owned,
            component,
            metadata: existing.metadata,
            state_oplog_index: existing.state_oplog_index,
            requester: access.requester(auth_ctx, &self.golem_issuer.to_string()),
        };
        self.authorize_managed(&agent, auth_ctx, access, surface)
            .await?;
        Ok(InvocationAgent {
            agent_id: agent.agent_id,
            metadata: agent.metadata,
            account_id: agent.component.account_id,
            component: Some(agent.component),
            requester: agent.requester,
        })
    }

    async fn invocation_summary(
        &self,
        environment_id: EnvironmentId,
        agent_id: &AgentId,
        invocation_id: &OwnedInvocationId,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<InvocationSummary> {
        let summary = self
            .worker_client
            .get_invocation(
                agent_id,
                &invocation_id.id(),
                environment_id,
                InvocationCallerRead::Skip,
                auth_ctx,
            )
            .await?
            .invocation
            .ok_or_else(|| WorkerServiceError::InvocationNotFound(invocation_id.to_string()))?;
        let mut summary = summary_from_proto(agent_id, environment_id, summary)?;
        summary.invocation_id = invocation_id.to_string();
        Ok(summary)
    }

    /// The result of a terminal invocation, read through the existing result lookup.
    async fn invocation_outcome(
        &self,
        agent: &InvocationAgent,
        invocation_id: &OwnedInvocationId,
        summary: &InvocationSummary,
        auth_ctx: AuthCtx,
        surface: Surface,
    ) -> WorkerResult<Option<InvocationOutcome>> {
        let agent_id = &agent.agent_id.agent_id;
        let start = InvocationStart {
            target: Some(golem_api_grpc::proto::golem::worker::AgentTarget {
                target: Some(
                    golem_api_grpc::proto::golem::worker::agent_target::Target::Id(
                        (*agent_id).into(),
                    ),
                ),
            }),
            environment_id: Some(agent.agent_id.environment_id.into()),
            idempotency_key: Some(IdempotencyKey::new(invocation_id.uuid().to_string()).into()),
            caller: Some(Caller::anonymous().into()),
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            ..Default::default()
        };
        let output = match self.lookup_agent_invocation(start, auth_ctx, surface).await {
            Ok(output) => output,
            Err(error) => {
                if summary.state == InvocationState::Failed
                    && let Some(failure) = recorded_failure(&error)
                {
                    return Ok(Some(InvocationOutcome::Failure(failure)));
                }
                warn!(
                    invocation_id = %invocation_id,
                    error = error.to_safe_string(),
                    "Failed to read the result of a terminal invocation"
                );
                return Ok(None);
            }
        };
        let background_failure = output.background_failure.map(background_failure);
        let decoded = match output.result {
            AgentInvocationResult::AgentMethod { output: value } => {
                let method_name = summary.operation.as_deref().ok_or_else(|| {
                    WorkerServiceError::Internal(format!(
                        "the method of invocation {invocation_id} is not known"
                    ))
                });
                match method_name.and_then(|method_name| {
                    agent
                        .metadata
                        .agent_type_name
                        .as_ref()
                        .ok_or_else(|| {
                            WorkerServiceError::Internal(format!(
                                "the agent type of invocation {invocation_id} is not known"
                            ))
                        })
                        .map(|agent_type_name| (method_name, agent_type_name))
                }) {
                    Ok((method_name, agent_type_name)) => {
                        let component = agent.component.as_ref().ok_or_else(|| {
                            WorkerServiceError::Internal(
                                "standalone tool invocation returned an agent method result".into(),
                            )
                        })?;
                        self.agent_method_output_to_external(
                            component.id,
                            output.component_revision.unwrap_or(component.revision),
                            agent_type_name,
                            method_name,
                            value,
                        )
                        .await
                        .map(|value| {
                            Some(InvocationOutcome::Method(InvocationMethodResult { value }))
                        })
                    }
                    Err(error) => Err(error),
                }
            }
            AgentInvocationResult::ExternalTool { result } => native_tool_result(result)
                .map(|result| Some(InvocationOutcome::Tool(InvocationToolResult { result }))),
            _ => Ok(None),
        };
        let decoded = decoded.unwrap_or_else(|error| {
            warn!(
                invocation_id = %invocation_id,
                error = error.to_safe_string(),
                "Failed to decode the result of a completed invocation"
            );
            None
        });
        Ok(match background_failure {
            Some(InvocationFailure { error }) => Some(InvocationOutcome::BackgroundFailure(
                InvocationBackgroundFailure {
                    value: match decoded {
                        Some(InvocationOutcome::Method(InvocationMethodResult { value })) => {
                            Some(value)
                        }
                        _ => None,
                    },
                    error,
                },
            )),
            None => decoded,
        })
    }
}

fn tool_command_paths(
    tool: &golem_common::schema::tool::Tool,
    command: Option<&str>,
) -> WorkerResult<Vec<Vec<String>>> {
    let invalid = || WorkerServiceError::Internal("malformed tool command tree".into());
    let mut paths = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let mut pending = vec![(0usize, Vec::new())];
    while let Some((index, path)) = pending.pop() {
        if !visited.insert(index) {
            return Err(invalid());
        }
        let node = tool.commands.nodes.get(index).ok_or_else(invalid)?;
        if node.body.is_some() {
            paths.push(path.clone());
        }
        for child in node.subcommands.iter().rev() {
            let index = child.as_usize().ok_or_else(invalid)?;
            let child = tool.commands.nodes.get(index).ok_or_else(invalid)?;
            let mut path = path.clone();
            path.push(child.name.clone());
            pending.push((index, path));
        }
    }
    if let Some(command) = command {
        let path = command
            .split_whitespace()
            .map(str::to_string)
            .collect::<Vec<_>>();
        return tool
            .canonical_command_path(&path)
            .map(|path| vec![path])
            .ok_or_else(|| {
                WorkerServiceError::TypeChecker(format!("unknown tool command {command}"))
            });
    }
    Ok(paths)
}

/// The failure of the agent during the background work of an invocation that recorded its
/// result, shown as the error that a fresh invocation of the failed agent gets.
pub(super) fn background_failure(failure: BackgroundFailure) -> InvocationFailure {
    InvocationFailure {
        error: WorkerServiceError::GolemError(WorkerExecutorError::from(failure)).to_safe_string(),
    }
}

/// The recorded failure of an invocation, as the result lookup gives it. Any other error is a
/// failure to read the result, such as an unavailable executor, and is not the outcome.
pub(crate) fn recorded_failure(error: &WorkerServiceError) -> Option<InvocationFailure> {
    match error {
        WorkerServiceError::AcceptedInvocation { source, .. } => recorded_failure(source),
        WorkerServiceError::GolemError(
            WorkerExecutorError::InvocationFailed { .. }
            | WorkerExecutorError::PreviousInvocationFailed { .. }
            | WorkerExecutorError::FailedToResumeAgent { .. }
            | WorkerExecutorError::PermissionDenied { .. }
            | WorkerExecutorError::InvalidRequest { .. },
        ) => Some(InvocationFailure {
            error: error.to_safe_string(),
        }),
        _ => None,
    }
}

fn summary_from_proto(
    agent_id: &AgentId,
    environment_id: EnvironmentId,
    summary: executor::InvocationSummary,
) -> WorkerResult<InvocationSummary> {
    let invalid = |what: &str| WorkerServiceError::Internal(format!("invalid invocation {what}"));
    let id = summary.invocation_id.ok_or_else(|| invalid("ID"))?;
    let invocation_id =
        OwnedInvocationId::new(*agent_id, golem_common::model::InvocationId(id.into()));
    let state = InvocationState::try_from(summary.state).map_err(|_| invalid("state"))?;
    let kind = InvocationKind::try_from(summary.kind).ok();
    let timestamp = |timestamp: prost_types::Timestamp| {
        SystemTime::try_from(timestamp)
            .map_err(|_| invalid("timestamp"))
            .and_then(|time| Timestamp::try_from(time).map_err(|_| invalid("timestamp")))
    };
    Ok(InvocationSummary {
        invocation_id: invocation_id.to_string(),
        agent_id: *agent_id,
        environment_id,
        state,
        kind,
        operation: summary.operation,
        accepted_at: summary
            .accepted_at
            .map(timestamp)
            .transpose()?
            .map(golem_common::model::poem::datetime::OpenApiTimestamp),
        changed_at: golem_common::model::poem::datetime::OpenApiTimestamp(timestamp(
            summary.changed_at.ok_or_else(|| invalid("change time"))?,
        )?),
        cancel_requested: summary.cancel_requested,
    })
}

impl From<InvocationState> for executor::InvocationLifecycleState {
    fn from(state: InvocationState) -> Self {
        match state {
            InvocationState::Pending => Self::Pending,
            InvocationState::Scheduled => Self::Scheduled,
            InvocationState::Running => Self::Running,
            InvocationState::Waiting => Self::Waiting,
            InvocationState::Retrying => Self::Retrying,
            InvocationState::Interrupted => Self::Interrupted,
            InvocationState::Completed => Self::Completed,
            InvocationState::BackgroundFailed => Self::BackgroundFailed,
            InvocationState::Failed => Self::Failed,
            InvocationState::Cancelled => Self::Cancelled,
        }
    }
}

impl TryFrom<i32> for InvocationState {
    type Error = String;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match executor::InvocationLifecycleState::try_from(value) {
            Ok(executor::InvocationLifecycleState::Pending) => Ok(Self::Pending),
            Ok(executor::InvocationLifecycleState::Scheduled) => Ok(Self::Scheduled),
            Ok(executor::InvocationLifecycleState::Running) => Ok(Self::Running),
            Ok(executor::InvocationLifecycleState::Waiting) => Ok(Self::Waiting),
            Ok(executor::InvocationLifecycleState::Retrying) => Ok(Self::Retrying),
            Ok(executor::InvocationLifecycleState::Interrupted) => Ok(Self::Interrupted),
            Ok(executor::InvocationLifecycleState::Completed) => Ok(Self::Completed),
            Ok(executor::InvocationLifecycleState::BackgroundFailed) => Ok(Self::BackgroundFailed),
            Ok(executor::InvocationLifecycleState::Failed) => Ok(Self::Failed),
            Ok(executor::InvocationLifecycleState::Cancelled) => Ok(Self::Cancelled),
            Ok(executor::InvocationLifecycleState::Unspecified) | Err(_) => {
                Err(format!("invalid invocation state {value}"))
            }
        }
    }
}

impl From<InvocationKind> for executor::InvocationKind {
    fn from(kind: InvocationKind) -> Self {
        match kind {
            InvocationKind::Method => Self::Method,
            InvocationKind::Constructor => Self::Constructor,
            InvocationKind::Tool => Self::Tool,
        }
    }
}

impl TryFrom<i32> for InvocationKind {
    type Error = String;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match executor::InvocationKind::try_from(value) {
            Ok(executor::InvocationKind::Method) => Ok(Self::Method),
            Ok(executor::InvocationKind::Constructor) => Ok(Self::Constructor),
            Ok(executor::InvocationKind::Tool) => Ok(Self::Tool),
            Ok(executor::InvocationKind::Unspecified) | Err(_) => {
                Err(format!("invalid invocation kind {value}"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{WorkerServiceError, recorded_failure, tool_command_paths};
    use golem_common::model::oplog::AgentError;
    use golem_service_base::error::worker_executor::WorkerExecutorError;
    use test_r::test;

    #[test]
    fn lookup_includes_commands_that_also_have_subcommands() {
        use golem_common::schema::tool::{
            CommandBody, CommandIndex, CommandNode, CommandTree, Tool,
        };
        let body = CommandBody {
            prompt_hint: None,
            positionals: Default::default(),
            options: vec![],
            flags: vec![],
            constraints: vec![],
            stdin: None,
            stdout: None,
            stderr: None,
            result: None,
            errors: vec![],
            annotations: None,
        };
        let node = |name: &str, subcommands, body| CommandNode {
            name: name.into(),
            aliases: vec![],
            doc: Default::default(),
            http: None,
            globals: Default::default(),
            subcommands,
            body,
        };
        let tool = Tool {
            version: "1.0.0".into(),
            requires_filesystem: false,
            http_mount: None,
            schema: golem_common::schema::SchemaGraph::empty(),
            commands: CommandTree {
                nodes: vec![
                    node("tool", vec![CommandIndex(1)], None),
                    node("x", vec![CommandIndex(2)], Some(body.clone())),
                    node("y", vec![], Some(body)),
                ],
            },
        };
        assert_eq!(
            tool_command_paths(&tool, None).unwrap(),
            vec![vec!["x"], vec!["x", "y"]]
        );
        assert_eq!(
            tool_command_paths(&tool, Some("x")).unwrap(),
            vec![vec!["x"]]
        );
        assert_eq!(
            tool_command_paths(&tool, Some("x y")).unwrap(),
            vec![vec!["x", "y"]]
        );
        assert!(tool_command_paths(&tool, Some("y")).is_err());
        for children in [
            vec![CommandIndex(-1)],
            vec![CommandIndex(99)],
            vec![CommandIndex(0)],
            vec![CommandIndex(1)],
        ] {
            let mut malformed = tool.clone();
            malformed.commands.nodes[2].subcommands = children;
            for command in [None, Some("x")] {
                assert!(matches!(
                    tool_command_paths(&malformed, command),
                    Err(WorkerServiceError::Internal(_))
                ));
            }
        }
        let mut malformed = tool;
        malformed.commands.nodes.clear();
        assert!(matches!(
            tool_command_paths(&malformed, None),
            Err(WorkerServiceError::Internal(_))
        ));
    }

    #[test]
    fn only_a_recorded_failure_is_the_outcome_of_a_failed_invocation() {
        let failed = WorkerServiceError::GolemError(WorkerExecutorError::InvocationFailed {
            error: AgentError::DeterministicTrap("boom".to_string()),
            stderr: String::new(),
        });
        assert!(recorded_failure(&failed).is_some_and(|failure| failure.error.contains("boom")));
        assert!(
            recorded_failure(&WorkerServiceError::GolemError(
                WorkerExecutorError::permission_denied("denied")
            ))
            .is_some()
        );
        assert!(
            recorded_failure(&WorkerServiceError::GolemError(
                WorkerExecutorError::ShardingNotReady
            ))
            .is_none()
        );
        assert!(
            recorded_failure(&WorkerServiceError::Internal("unreachable".to_string())).is_none()
        );
    }
}

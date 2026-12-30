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

//! The A2A operations of one agent type with an A2A handler (4.3).
//!
//! A context is an agent of the type, and its `contextId` is the agent ID. A task is an
//! invocation of the handler method, and its `taskId` is the invocation ID, which names its
//! agent, so a `taskId` alone resolves its context.
//!
//! Every operation asks [`A2aAuthority::decide`] before it calls the worker service, and then
//! calls the worker service as the system, as the HTTP routes and MCP do. A denial of a request
//! that names a context or a task answers as that ID being unknown.
//!
//! A task is read only through the invocation's folded status, its result lookup and the
//! invocation-keyed read of its stream; no operation reads the oplog. So a task's `history`
//! holds only the handler's progress updates, as agent messages, and never the user message.

use super::denial::{A2aDenials, A2aFailure, UNKNOWN_CONTEXT_MESSAGE};
use super::projection::multimodal_parts;
use super::state::{TaskView, task_view};
use crate::api::agents::CreateAgentRequest;
use crate::api::invocation::{Invocation, InvocationKind, InvocationState, InvocationSummary};
use crate::custom_api::route_authority::CompatibilityRouteAuthorizer;
use crate::service::worker::{
    InvocationListQuery, InvocationStreamSlotRead, WorkerService, WorkerServiceError,
};
use futures::StreamExt;
use golem_a2a::a2a::{
    A2AError, Artifact, CancelTaskRequest, GetTaskRequest, ListTasksRequest, ListTasksResponse,
    Message, Part, Role, SendMessageRequest, SendMessageResponse, Task, TaskState, TaskStatus,
};
use golem_a2a::parts::{a2a_part_from_standard, standard_part_from_a2a};
use golem_api_grpc::proto::golem::worker::{
    AgentInvocationMode, InvocationRejectionReason, InvocationRequest, InvocationStart,
    invocation_response,
};
use golem_api_grpc::proto::golem::workerexecutor::v1::stream_slot_item;
use golem_common::SafeDisplay;
use golem_common::model::agent::{AgentTypeName, RegisteredAgentType};
use golem_common::model::authority::{
    AgentTarget, AuthorizationRequest, CatalogOperation, Decision, Denial, DesignatedKind,
    EntityIdText, EntityTarget, Grantors, InvocationOwner, InvocationTarget, Operation, Owner,
    Resource, Target,
};
use golem_common::model::caller::{Caller, ClaimVisibility};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::{
    AgentId, IdempotencyKey, IdempotencyScope, InvocationId, InvocationRequestKey,
    MAX_DURABLE_STREAM_ITEM_SIZE, OwnedAgentId, OwnedInvocationId,
};
use golem_common::schema::agent::FieldSource;
use golem_common::schema::external::ExternalSchemaValue;
use golem_common::schema::graph::SchemaGraph;
use golem_common::schema::multimodal::{StandardPart, TaskUpdate, standard_multimodal_value};
use golem_common::schema::schema_value::SchemaValue;
use golem_common::schema::validation::a2a_handler::{
    A2aHandler, A2aHandlerOutput, validate_a2a_handler,
};
use golem_schema::proto::golem::schema::SchemaValue as ProtoSchemaValue;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::audit::{AuditContext, AuditUnavailable, DecisionAudit};
use golem_service_base::model::auth::denial::UnknownId;
use golem_service_base::model::auth::surface::Surface;
use golem_service_base::model::auth::{AuthCtx, Authorizer};
use golem_service_base::model::component::Component;
use prost::Message as _;
use std::sync::Arc;
use tracing::{error, warn};

/// The first and the longest pause between two status reads of a blocking send that waits for
/// its task to be terminal.
const SETTLE_FIRST_PAUSE: std::time::Duration = std::time::Duration::from_millis(100);
const SETTLE_LONGEST_PAUSE: std::time::Duration = std::time::Duration::from_secs(2);

/// How a send reached its task.
enum StartedTask {
    /// Started by this call, or by a repeated attempt of it.
    Accepted(OwnedInvocationId),
    /// Admitted under the key of the message before this call.
    Existing(OwnedInvocationId),
}

impl StartedTask {
    fn task(&self) -> &OwnedInvocationId {
        match self {
            Self::Accepted(task) | Self::Existing(task) => task,
        }
    }
}

/// The most items that one read of a task's stream asks for.
pub const STREAM_PAGE_ITEMS: u32 = 256;
/// The most bytes that one read of a task's stream asks for: the largest stream item, because
/// the executor refuses a read whose first item does not fit.
pub const STREAM_PAGE_BYTES: u64 = MAX_DURABLE_STREAM_ITEM_SIZE as u64;
/// The page size of the executor listings that count `totalSize`, the executor's largest. Every
/// executor page reads the agent's whole invocation history, so the count asks for as few
/// pages as it can.
const COUNT_PAGE_SIZE: u32 = 1000;
/// The page size of `ListTasks` when the request gives none.
pub const DEFAULT_PAGE_SIZE: u32 = 50;
/// The largest page size of `ListTasks`.
pub const MAX_PAGE_SIZE: u32 = 100;
/// The slot of the handler's output stream.
const RESULT_SLOT: &str = "$result";
/// The ID of the artifact that holds a multimodal stream of the handler.
pub const OUTPUT_ARTIFACT_ID: &str = "output";
/// The ID of the artifact that holds the multimodal result of the handler.
pub const RESULT_ARTIFACT_ID: &str = "result";

/// The authority of A2A requests, with every decision audited at [`Surface::A2a`].
pub struct A2aAuthority {
    authorizer: Arc<dyn Authorizer>,
    audit: DecisionAudit,
}

/// Why an A2A request may not run.
#[derive(Debug, Clone, PartialEq)]
pub enum A2aDenial {
    /// The authorizer denied the request.
    Denied(Denial),
    /// The authorizer allowed the request, but its audit record could not be written.
    AuditUnavailable(AuditUnavailable),
}

impl A2aAuthority {
    pub fn new(authorizer: Arc<dyn Authorizer>, audit: DecisionAudit) -> Self {
        Self { authorizer, audit }
    }

    /// The production authority until the switch to the 2.0 card model, which allows as the
    /// routes do (A25).
    pub fn compatibility(audit: DecisionAudit) -> Self {
        Self::new(Arc::new(CompatibilityRouteAuthorizer), audit)
    }

    /// Decides `request` and writes its audit record before it answers.
    pub async fn decide(&self, request: &AuthorizationRequest) -> Result<Grantors, A2aDenial> {
        match self
            .audit
            .authorizer(self.authorizer.clone())
            .decide(request, &AuditContext::new(Surface::A2a))
            .await
        {
            Ok(Decision::Allow(grantors)) => Ok(grantors),
            Ok(Decision::Deny(denial)) => Err(A2aDenial::Denied(denial)),
            Err(unavailable) => Err(A2aDenial::AuditUnavailable(unavailable)),
        }
    }

    /// The targets of `targets` that the caller of the listing `request` may see.
    pub async fn visible(
        &self,
        request: &AuthorizationRequest,
        targets: Vec<Target>,
    ) -> Vec<Target> {
        self.audit
            .authorizer(self.authorizer.clone())
            .filter(request, targets)
            .await
    }
}

/// The A2A operations on the worker service.
pub struct A2aOperations {
    worker_service: Arc<WorkerService>,
    authority: Arc<A2aAuthority>,
}

/// The deployed agent type that an A2A export serves, with the component that implements it.
/// The route resolves it once per request, as it does to render the Agent Card, so that every
/// operation decides before it calls the worker service.
pub struct A2aExport {
    registered: Arc<RegisteredAgentType>,
    component: Component,
}

impl A2aExport {
    /// The current deployment of `agent_type` in `environment_id`.
    pub async fn resolve(
        worker_service: &WorkerService,
        environment_id: EnvironmentId,
        agent_type: &AgentTypeName,
    ) -> Result<Self, A2aFailure> {
        let (registered, component) = worker_service
            .deployed_agent_type(environment_id, agent_type, &AuthCtx::System, Surface::A2a)
            .await
            .map_err(|error| {
                service_failure(error, || {
                    A2aFailure::internal("the agent type is not deployed")
                })
            })?;
        Ok(Self {
            registered,
            component,
        })
    }

    fn handler(&self) -> Result<A2aHandler<'_>, A2aFailure> {
        validate_a2a_handler(&self.registered.agent_type)
            .map_err(|error| A2aFailure::internal(format!("the A2A handler is invalid: {error}")))?
            .ok_or_else(|| A2aFailure::internal("the agent type declares no A2A handler"))
    }

    fn agent_target(&self, agent_id: AgentId) -> AgentTarget {
        AgentTarget {
            environment_id: self.component.environment_id,
            agent_type: self.registered.agent_type.type_name.clone(),
            agent_id,
            fingerprint: None,
        }
    }

    fn task_target(&self, task: &OwnedInvocationId, agent_id: AgentId) -> Target {
        Target::Task(EntityTarget {
            id: EntityIdText(task.to_string()),
            owner: Owner::Agent(self.agent_target(agent_id)),
        })
    }

    /// The invocation target of a listed task, which a `ListInvocations` decision filters.
    fn invocation_target(&self, task: &OwnedInvocationId, agent_id: AgentId) -> Target {
        Target::Invocation(InvocationTarget {
            invocation_id: task.id(),
            owner: InvocationOwner::Agent(self.agent_target(agent_id)),
        })
    }

    /// The agent that `context_id` names, when it is an agent of this type.
    fn context(&self, context_id: &str) -> Result<AgentId, A2aFailure> {
        context_id
            .parse::<AgentId>()
            .ok()
            .filter(|agent_id| agent_id.type_id() == Some(self.registered.type_id))
            .ok_or_else(unknown_context)
    }

    /// The invocation that `task_id` names, when its agent is of this type.
    fn task(&self, task_id: &str) -> Result<(OwnedInvocationId, AgentId), A2aFailure> {
        task_id
            .parse::<OwnedInvocationId>()
            .ok()
            .and_then(|task| {
                let agent_id = *task.agent_id()?;
                (agent_id.type_id() == Some(self.registered.type_id)).then_some((task, agent_id))
            })
            .ok_or_else(|| unknown_task(task_id))
    }
}

fn unknown_context() -> A2aFailure {
    A2aFailure::Protocol(A2AError::invalid_params(UNKNOWN_CONTEXT_MESSAGE))
}

fn unknown_task(task_id: &str) -> A2aFailure {
    A2aFailure::Protocol(A2AError::task_not_found(task_id))
}

/// The failure of a worker service call. A missing agent or invocation answers as `unknown`,
/// the same answer as a denial; anything else is an internal error, logged.
fn service_failure(error: WorkerServiceError, unknown: impl FnOnce() -> A2aFailure) -> A2aFailure {
    if error.is_not_found() {
        unknown()
    } else {
        error!(error = error.to_safe_string(), "An A2A operation failed");
        A2aFailure::internal("the operation failed")
    }
}

impl A2aOperations {
    pub fn new(worker_service: Arc<WorkerService>, authority: Arc<A2aAuthority>) -> Self {
        Self {
            worker_service,
            authority,
        }
    }

    /// Decides `operation` on `target` for `caller`. A denial answers as the first of
    /// `designated`, which the request names, or, for a request that names nothing, as
    /// [`A2aDenials`] renders it.
    async fn decide(
        &self,
        caller: &Caller,
        operation: CatalogOperation,
        resource: Resource,
        target: Target,
        designated: &[UnknownId],
    ) -> Result<AuthorizationRequest, A2aFailure> {
        let request = AuthorizationRequest::new(
            caller.clone(),
            Operation::single(operation, resource, target)
                .map_err(|error| A2aFailure::internal(format!("invalid operation: {error:?}")))?,
        );
        match self.authority.decide(&request).await {
            Ok(_) => Ok(request),
            Err(A2aDenial::Denied(denial)) => Err(A2aDenials.render_on_named(&denial, designated)),
            Err(A2aDenial::AuditUnavailable(unavailable)) => Err(A2aFailure::Unavailable {
                retry_after: unavailable.retry_after,
            }),
        }
    }

    /// `SendMessage`. Without a `contextId` the message creates the context, keyed by its
    /// `messageId` under the caller's scope; with one it reaches the existing agent and never
    /// creates it. The handler invocation is keyed by the `messageId` too. The answer is the
    /// task once it ends, or at once with `returnImmediately`.
    pub async fn send_message(
        &self,
        served: &A2aExport,
        caller: &Caller,
        request: SendMessageRequest,
    ) -> Result<SendMessageResponse, A2aFailure> {
        let handler = served.handler()?;
        let message = request.message;
        let history_length = history_length(
            request
                .configuration
                .as_ref()
                .and_then(|configuration| configuration.history_length),
        )?;
        let return_immediately = request
            .configuration
            .as_ref()
            .and_then(|configuration| configuration.return_immediately)
            .unwrap_or(false);
        if message.message_id.is_empty() {
            return Err(A2AError::invalid_params("messageId is required").into());
        }

        if let Some(task_id) = &message.task_id {
            let (task, agent_id) = served.task(task_id)?;
            if message
                .context_id
                .as_ref()
                .is_some_and(|context_id| *context_id != agent_id.to_string())
            {
                return Err(unknown_task(task_id));
            }
            self.decide(
                caller,
                CatalogOperation::ReadTask,
                Resource::None,
                served.task_target(&task, agent_id),
                &[UnknownId::new(DesignatedKind::Task, task_id)],
            )
            .await?;
            self.invocation(served, &task, task_id).await?;
            return Err(A2AError::unsupported_operation(
                "a message to an existing task answers input, which this agent does not support",
            )
            .into());
        }

        let scope = IdempotencyScope::of(caller);
        let key = IdempotencyKey::new(message.message_id.clone());
        let agent_id = match &message.context_id {
            Some(context_id) => {
                let agent_id = served.context(context_id)?;
                self.decide(
                    caller,
                    CatalogOperation::InvokeAgent,
                    Resource::Method(handler.method.name.clone()),
                    Target::Agent(served.agent_target(agent_id)),
                    &[UnknownId::new(DesignatedKind::Agent, context_id)],
                )
                .await?;
                agent_id
            }
            None => {
                self.create_context(served, &handler, caller, scope.clone(), &key)
                    .await?
            }
        };

        let existing = match &scope {
            Some(scope) => {
                let task = self
                    .keyed_task(served, &handler, agent_id, scope, &key)
                    .await?;
                match self.invocation(served, &task, &task.to_string()).await {
                    Ok(_) => Some(task),
                    Err(A2aFailure::Protocol(error))
                        if error.code == A2AError::task_not_found("").code =>
                    {
                        None
                    }
                    Err(failure) => return Err(failure),
                }
            }
            None => None,
        };
        let started = match existing {
            Some(task) => StartedTask::Existing(task),
            None => {
                self.start_task(
                    served,
                    &handler,
                    caller,
                    agent_id,
                    scope,
                    &key,
                    &message.parts,
                    return_immediately,
                )
                .await?
            }
        };
        let task = started.task().clone();
        if let StartedTask::Existing(task) = &started {
            // The answer shows work that this request did not start, so it needs the same
            // decision as a `GetTask` of it. The request named the context, or created it.
            self.decide(
                caller,
                CatalogOperation::ReadTask,
                Resource::None,
                served.task_target(task, agent_id),
                &[UnknownId::new(DesignatedKind::Agent, agent_id.to_string())],
            )
            .await?;
        }
        // The request named no task, and the task that it started or retried exists.
        let invocation = if return_immediately {
            self.invocation(served, &task, &task.to_string()).await
        } else {
            self.settled(served, &task).await
        }
        .map_err(|failure| match failure {
            A2aFailure::Protocol(error) if error.code == A2AError::task_not_found("").code => {
                error!(%task, "The task of an A2A message is not found");
                A2aFailure::internal("the task of the message is not found")
            }
            failure => failure,
        })?;
        Ok(SendMessageResponse::Task(
            self.task_of(served, &handler, &task, &invocation, history_length, true)
                .await?,
        ))
    }

    /// Creates the agent of a first message. A type whose constructor takes parameters cannot
    /// be created from a message, which carries none, so nothing is created.
    async fn create_context(
        &self,
        served: &A2aExport,
        handler: &A2aHandler<'_>,
        caller: &Caller,
        scope: Option<IdempotencyScope>,
        key: &IdempotencyKey,
    ) -> Result<AgentId, A2aFailure> {
        let agent_type = &served.registered.agent_type;
        let derived = match &scope {
            Some(scope) => AgentId::idempotent_create(
                served.component.environment_id,
                served.registered.type_id,
                scope,
                key,
            ),
            None => AgentId::random(served.registered.type_id),
        };
        self.decide(
            caller,
            CatalogOperation::CreateAgent,
            Resource::None,
            Target::Agent(served.agent_target(derived)),
            &[],
        )
        .await?;
        self.decide(
            caller,
            CatalogOperation::InvokeAgent,
            Resource::Method(handler.method.name.clone()),
            Target::Agent(served.agent_target(derived)),
            &[],
        )
        .await?;
        if agent_type
            .constructor
            .input_schema
            .fields()
            .iter()
            .any(|field| matches!(field.source, FieldSource::UserSupplied))
        {
            return Err(A2AError::invalid_params(
                "this agent needs constructor parameters, so a message without a contextId cannot create its context",
            )
            .into());
        }
        let parameters = ExternalSchemaValue::try_from(SchemaValue::Record { fields: Vec::new() })
            .map_err(A2aFailure::internal)?;
        let created = self
            .worker_service
            .create_mounted_agent(
                served.component.id,
                served.component.environment_id,
                &agent_type.type_name,
                CreateAgentRequest {
                    parameters,
                    config: Vec::new(),
                    env: Default::default(),
                    keyed: false,
                },
                Some(key.clone()),
                Some(derived),
                caller.clone(),
                Surface::A2a,
            )
            .await
            .map_err(|error| service_failure(error, unknown_context))?;
        if created.agent_id != derived {
            error!(created = %created.agent_id, %derived, "An A2A create made another agent than the one it decided on");
            return Err(A2aFailure::internal(
                "the created agent is not the decided agent",
            ));
        }
        Ok(derived)
    }

    /// Starts the handler with `parts` as its one standard multimodal parameter through the
    /// invocation-session path, so that its stream output is readable by the invocation. A
    /// `return_immediately` call ends at acceptance; a blocking call ends when its session
    /// finishes or ends after acceptance, and its caller then waits until the task is terminal.
    /// Losing the session never cancels the invocation.
    ///
    /// The request stream stays open until this call returns, because the executor ends a
    /// session whose request stream ends. Each call is a new attempt. A caller with a scope keys
    /// the invocation by its `messageId`. When two first sends of that key race, the executor
    /// refuses the attempt of the later one, and the call answers the task of the key. The
    /// executor does not say whether a refused attempt carried the same message, so another
    /// message under the same `messageId` also answers the first task.
    #[allow(clippy::too_many_arguments)]
    async fn start_task(
        &self,
        served: &A2aExport,
        handler: &A2aHandler<'_>,
        caller: &Caller,
        agent_id: AgentId,
        scope: Option<IdempotencyScope>,
        key: &IdempotencyKey,
        parts: &[Part],
        return_immediately: bool,
    ) -> Result<StartedTask, A2aFailure> {
        let parts = parts.iter().map(standard_part_from_a2a).collect::<Vec<_>>();
        let input = ProtoSchemaValue::try_from(SchemaValue::Record {
            fields: vec![standard_multimodal_value(&parts)],
        })
        .map_err(A2aFailure::internal)?;
        let (_open, requests) = tokio::sync::mpsc::channel::<InvocationRequest>(1);
        let start = InvocationStart {
            target: Some(golem_api_grpc::proto::golem::worker::AgentTarget {
                target: Some(
                    golem_api_grpc::proto::golem::worker::agent_target::Target::Id(agent_id.into()),
                ),
            }),
            method_name: Some(handler.method.name.clone()),
            input: Some(input),
            idempotency_key: Some(key.clone().into()),
            request_key: Some(InvocationRequestKey::external(scope.clone(), Some(key)).into()),
            auth_ctx: Some(AuthCtx::System.into()),
            caller: Some(caller.clone().into()),
            environment_id: Some(served.component.environment_id.into()),
            component_id: Some(served.component.id.into()),
            mode: AgentInvocationMode::Await as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            allow_streams: true,
            ..Default::default()
        };
        let mut responses = self
            .worker_service
            .invoke_agent_session(
                start,
                Box::pin(tokio_stream::wrappers::ReceiverStream::new(requests)),
                false,
                AuthCtx::System,
                Surface::A2a,
            )
            .await
            .map_err(|error| service_failure(error, unknown_context))?;
        let mut task = None;
        while let Some(response) = responses.next().await {
            let response = match (response, &task) {
                (Ok(response), _) => response,
                (Err(status), None) => {
                    error!(%status, "The session of an A2A task start failed");
                    return Err(A2aFailure::internal("the task could not start"));
                }
                // The invocation is accepted, so only this session is lost.
                (Err(status), Some(task)) => {
                    warn!(%status, %task, "The session of an accepted A2A task failed");
                    break;
                }
            };
            match response.response {
                Some(invocation_response::Response::Accepted(accepted)) => {
                    let id = accepted
                        .idempotency_key
                        .ok_or_else(|| A2aFailure::internal("an accepted invocation has no ID"))?;
                    let accepted =
                        OwnedInvocationId::new(agent_id, InvocationId(uuid::Uuid::from(id)));
                    if return_immediately {
                        return Ok(StartedTask::Accepted(accepted));
                    }
                    task = Some(accepted);
                }
                Some(invocation_response::Response::Rejected(rejected)) => {
                    let Some(scope) = scope.as_ref().filter(|_| {
                        rejected.reason() == InvocationRejectionReason::AttemptConflict
                    }) else {
                        return Err(rejection(rejected));
                    };
                    // An earlier attempt admitted the key, so its invocation is the task.
                    return Ok(StartedTask::Existing(
                        self.keyed_task(served, handler, agent_id, scope, key)
                            .await?,
                    ));
                }
                // The end of the session is not the end of the task: a failed session, as after
                // an interrupt, can finish while the invocation still runs or resumes.
                Some(invocation_response::Response::Finished(_)) => {
                    return task.map(StartedTask::Accepted).ok_or_else(|| {
                        A2aFailure::internal("the invocation finished before it was accepted")
                    });
                }
                _ => {}
            }
        }
        // A repeated attempt whose earlier session detached is accepted on the first
        // invocation, and its own attachment is revoked; a lost session also ends here. The task
        // is known by its ID.
        task.map(StartedTask::Accepted)
            .ok_or_else(|| A2aFailure::internal("the invocation ended before it was accepted"))
    }

    /// The invocation of `task` once it is terminal, which every blocking send answers. A
    /// session can finish before its task, and the executor answers an invocation handle only
    /// for an agent or a tool, so this reads the folded status of `task` until it is terminal;
    /// a task that is already terminal takes one read. The wait has no deadline of its own, as
    /// an A2A exchange has none; it ends with the call.
    async fn settled(
        &self,
        served: &A2aExport,
        task: &OwnedInvocationId,
    ) -> Result<Invocation, A2aFailure> {
        let mut pause = SETTLE_FIRST_PAUSE;
        loop {
            let invocation = self.invocation(served, task, &task.to_string()).await?;
            if invocation.summary.state.is_terminal() {
                return Ok(invocation);
            }
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(SETTLE_LONGEST_PAUSE);
        }
    }

    /// The invocation of the handler that `key` names under `scope` on `agent_id`.
    async fn keyed_task(
        &self,
        served: &A2aExport,
        handler: &A2aHandler<'_>,
        agent_id: AgentId,
        scope: &IdempotencyScope,
        key: &IdempotencyKey,
    ) -> Result<OwnedInvocationId, A2aFailure> {
        let metadata = self
            .worker_service
            .get_metadata(
                &OwnedAgentId::new(served.component.environment_id, &agent_id),
                None,
                AuthCtx::System,
                Surface::A2a,
            )
            .await
            .map_err(|error| service_failure(error, unknown_context))?;
        Ok(OwnedInvocationId::external(
            agent_id,
            metadata.fingerprint,
            &handler.method.name,
            Some(scope.clone()),
            Some(key),
        ))
    }

    /// `GetTask`.
    pub async fn get_task(
        &self,
        served: &A2aExport,
        caller: &Caller,
        request: GetTaskRequest,
    ) -> Result<Task, A2aFailure> {
        let handler = served.handler()?;
        let history_length = history_length(request.history_length)?;
        let (task, agent_id) = served.task(&request.id)?;
        self.decide(
            caller,
            CatalogOperation::ReadTask,
            Resource::None,
            served.task_target(&task, agent_id),
            &[UnknownId::new(DesignatedKind::Task, &request.id)],
        )
        .await?;
        let invocation = self.invocation(served, &task, &request.id).await?;
        self.task_of(served, &handler, &task, &invocation, history_length, true)
            .await
    }

    /// `ListTasks` of one context, newest status change first. A short page that the
    /// authorizer's filter left is refilled from the next executor pages, and `totalSize`
    /// counts only the tasks that the caller may see.
    pub async fn list_tasks(
        &self,
        served: &A2aExport,
        caller: &Caller,
        request: ListTasksRequest,
    ) -> Result<ListTasksResponse, A2aFailure> {
        let handler = served.handler()?;
        let context_id = request.context_id.as_deref().ok_or_else(|| {
            A2aFailure::Protocol(A2AError::unsupported_operation(
                "ListTasks needs a contextId",
            ))
        })?;
        let history_length = history_length(request.history_length)?;
        let page_size = match request.page_size {
            None | Some(0) => DEFAULT_PAGE_SIZE,
            Some(size) if size < 0 => {
                return Err(A2AError::invalid_params("pageSize must not be negative").into());
            }
            Some(size) => (size as u32).min(MAX_PAGE_SIZE),
        };
        // The page token is the executor's cursor. It is already URL-safe, and the executor
        // refuses one that it did not issue for this agent.
        let mut cursor = request.page_token.clone().filter(|token| !token.is_empty());
        let agent_id = served.context(context_id)?;
        let listing = self
            .decide(
                caller,
                CatalogOperation::ListInvocations,
                Resource::None,
                Target::Agent(served.agent_target(agent_id)),
                &[UnknownId::new(DesignatedKind::Agent, context_id)],
            )
            .await?;
        let wanted = request
            .status
            .clone()
            .filter(|state| *state != TaskState::Unspecified);
        // No task of this agent waits for input or for authorization, so these states list
        // nothing.
        if matches!(
            wanted,
            Some(TaskState::InputRequired | TaskState::AuthRequired)
        ) {
            return Ok(ListTasksResponse {
                tasks: Vec::new(),
                next_page_token: String::new(),
                page_size: page_size as i32,
                total_size: 0,
            });
        }
        // The invocation state decides every task state but the finished ones, which also
        // depend on the invocation's result.
        let by_result = matches!(
            wanted,
            Some(TaskState::Completed | TaskState::Failed | TaskState::Rejected)
        );
        let query = |page_size, cursor| InvocationListQuery {
            operation: Some(handler.method.name.clone()),
            states: wanted.as_ref().map(invocation_states).unwrap_or_default(),
            kind: Some(InvocationKind::Method),
            since: request.status_timestamp_after.map(timestamp),
            until: None,
            page_size: Some(page_size),
            cursor,
        };
        let include_artifacts = request.include_artifacts.unwrap_or(false);

        let mut tasks = Vec::new();
        let mut next_cursor = None;
        while (tasks.len() as u32) < page_size {
            let page = self
                .list_page(
                    served,
                    agent_id,
                    query(page_size - tasks.len() as u32, cursor),
                )
                .await?;
            for summary in self.visible(served, &listing, agent_id, page.0).await {
                let task: OwnedInvocationId = summary
                    .invocation_id
                    .parse()
                    .map_err(A2aFailure::internal)?;
                let Some((invocation, view_state)) = self.listed(served, &handler, &task).await?
                else {
                    continue;
                };
                if wanted.as_ref().is_some_and(|wanted| *wanted != view_state) {
                    continue;
                }
                let mut listed = self
                    .task_of(
                        served,
                        &handler,
                        &task,
                        &invocation,
                        history_length,
                        include_artifacts || history_length != Some(0),
                    )
                    .await?;
                if !include_artifacts {
                    listed.artifacts = None;
                }
                tasks.push(listed);
            }
            next_cursor = page.1;
            match &next_cursor {
                Some(next) => cursor = Some(next.clone()),
                None => break,
            }
        }

        let mut total_size = 0usize;
        let mut cursor = None;
        loop {
            let page = self
                .list_page(served, agent_id, query(COUNT_PAGE_SIZE, cursor))
                .await?;
            for summary in self.visible(served, &listing, agent_id, page.0).await {
                if !by_result {
                    total_size += 1;
                    continue;
                }
                let task: OwnedInvocationId = summary
                    .invocation_id
                    .parse()
                    .map_err(A2aFailure::internal)?;
                if let Some((_, state)) = self.listed(served, &handler, &task).await?
                    && wanted.as_ref().is_none_or(|wanted| *wanted == state)
                {
                    total_size += 1;
                }
            }
            match page.1 {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }

        Ok(ListTasksResponse {
            page_size: page_size as i32,
            tasks,
            next_page_token: next_cursor.unwrap_or_default(),
            total_size: total_size as i32,
        })
    }

    async fn list_page(
        &self,
        served: &A2aExport,
        agent_id: AgentId,
        query: InvocationListQuery,
    ) -> Result<(Vec<InvocationSummary>, Option<String>), A2aFailure> {
        let from_token = query.cursor.is_some();
        let page =
            self.worker_service
                .list_invocations(
                    served.component.environment_id,
                    &agent_id,
                    query,
                    AuthCtx::System,
                    Surface::A2a,
                )
                .await
                .map_err(|error| match error {
                    // The executor refuses a cursor that it did not issue.
                    WorkerServiceError::GolemError(WorkerExecutorError::InvalidRequest {
                        ..
                    }) if from_token => A2AError::invalid_params("invalid pageToken").into(),
                    error => service_failure(error, unknown_context),
                })?;
        Ok((page.invocations, page.next_cursor))
    }

    /// The summaries of `summaries` whose tasks the caller of `listing` may see, in order.
    async fn visible(
        &self,
        served: &A2aExport,
        listing: &AuthorizationRequest,
        agent_id: AgentId,
        summaries: Vec<InvocationSummary>,
    ) -> Vec<InvocationSummary> {
        let targets = summaries
            .iter()
            .filter_map(|summary| summary.invocation_id.parse::<OwnedInvocationId>().ok())
            .map(|task| served.invocation_target(&task, agent_id))
            .collect::<Vec<_>>();
        let visible = self.authority.visible(listing, targets).await;
        summaries
            .into_iter()
            .filter(|summary| {
                summary
                    .invocation_id
                    .parse::<OwnedInvocationId>()
                    .is_ok_and(|task| visible.contains(&served.invocation_target(&task, agent_id)))
            })
            .collect()
    }

    /// The invocation of a listed task and its task state. A task that ended since it was
    /// listed and is now gone is left out.
    async fn listed(
        &self,
        served: &A2aExport,
        handler: &A2aHandler<'_>,
        task: &OwnedInvocationId,
    ) -> Result<Option<(Invocation, TaskState)>, A2aFailure> {
        let invocation = match self.invocation(served, task, &task.to_string()).await {
            Ok(invocation) => invocation,
            Err(A2aFailure::Protocol(error)) if error.code == A2AError::task_not_found("").code => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let state = view(handler, &invocation)?.state;
        Ok(Some((invocation, state)))
    }

    /// `CancelTask`. A pending task is withdrawn and becomes CANCELED; a running one gets a
    /// cooperative cancel request and stays WORKING until its code returns. A repeated cancel
    /// asks nothing more and answers the task's current state.
    pub async fn cancel_task(
        &self,
        served: &A2aExport,
        caller: &Caller,
        request: CancelTaskRequest,
    ) -> Result<Task, A2aFailure> {
        let handler = served.handler()?;
        let (task, agent_id) = served.task(&request.id)?;
        self.decide(
            caller,
            CatalogOperation::CancelTask,
            Resource::None,
            served.task_target(&task, agent_id),
            &[UnknownId::new(DesignatedKind::Task, &request.id)],
        )
        .await?;
        let invocation = self.invocation(served, &task, &request.id).await?;
        if invocation.summary.state.is_terminal() {
            return Err(A2AError::task_not_cancelable(&request.id).into());
        }
        let invocation = if invocation.summary.cancel_requested {
            invocation
        } else {
            self.worker_service
                .cancel_invocation_by_id(
                    served.component.environment_id,
                    &task,
                    AuthCtx::System,
                    Surface::A2a,
                )
                .await
                .map_err(|error| service_failure(error, || unknown_task(&request.id)))?;
            self.invocation(served, &task, &request.id).await?
        };
        self.task_of(served, &handler, &task, &invocation, None, true)
            .await
    }

    /// The invocation of `task`, with hidden claims, when it is an invocation of the handler.
    /// A missing one answers as the task ID that the request names, `named`, as a denial does.
    async fn invocation(
        &self,
        served: &A2aExport,
        task: &OwnedInvocationId,
        named: &str,
    ) -> Result<Invocation, A2aFailure> {
        let unknown = || unknown_task(named);
        let handler = served.handler()?;
        let invocation = self
            .worker_service
            .get_invocation(
                served.component.environment_id,
                task,
                ClaimVisibility::Hidden,
                AuthCtx::System,
                Surface::A2a,
            )
            .await
            .map_err(|error| service_failure(error, unknown))?;
        if invocation.summary.kind != Some(InvocationKind::Method)
            || invocation.summary.operation.as_deref() != Some(handler.method.name.as_str())
        {
            return Err(unknown());
        }
        Ok(invocation)
    }

    /// The A2A task of `invocation`. With `read_stream`, the task's committed stream items are
    /// read to the current head and give its artifacts and progress history; `history_length`
    /// keeps only that many of the newest history messages.
    async fn task_of(
        &self,
        served: &A2aExport,
        handler: &A2aHandler<'_>,
        task: &OwnedInvocationId,
        invocation: &Invocation,
        history_length: Option<usize>,
        read_stream: bool,
    ) -> Result<Task, A2aFailure> {
        let view = view(handler, invocation)?;
        let task_id = task.to_string();
        let context_id = task
            .agent_id()
            .ok_or_else(|| A2aFailure::internal("a task's invocation has no agent"))?
            .to_string();
        let mut built = TaskContent::default();
        if let Some(result) = view.result
            && handler.output == A2aHandlerOutput::Multimodal
            && let Some(parts) = multimodal_parts(result.graph, result.ty, result.value)
                .map_err(A2aFailure::internal)?
        {
            built.add_artifact(RESULT_ARTIFACT_ID, parts, false);
        }
        if read_stream
            && matches!(
                handler.output,
                A2aHandlerOutput::MultimodalStream | A2aHandlerOutput::TaskUpdateStream
            )
        {
            self.read_stream(served, handler, task, invocation, &view, &mut built)
                .await?;
        }
        let message = |parts: Vec<StandardPart>, id: String| -> Result<Message, A2aFailure> {
            Ok(Message {
                message_id: id,
                context_id: Some(context_id.clone()),
                task_id: Some(task_id.clone()),
                role: Role::Agent,
                parts: a2a_parts(&parts)?,
                metadata: None,
                extensions: None,
                reference_task_ids: None,
            })
        };
        let mut history = built
            .progress
            .into_iter()
            .enumerate()
            .map(|(index, parts)| message(parts, format!("{task_id}:progress:{index}")))
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(length) = history_length {
            history.drain(..history.len().saturating_sub(length));
        }
        let status_message = view
            .message
            .map(|parts| message(parts, format!("{task_id}:status")))
            .transpose()?;
        Ok(Task {
            id: task_id,
            context_id: context_id.clone(),
            status: TaskStatus {
                state: view.state,
                message: status_message,
                timestamp: chrono::DateTime::from_timestamp(
                    invocation
                        .summary
                        .changed_at
                        .0
                        .as_nanosecond()
                        .div_euclid(1_000_000_000) as i64,
                    invocation
                        .summary
                        .changed_at
                        .0
                        .as_nanosecond()
                        .rem_euclid(1_000_000_000) as u32,
                )
                .ok_or_else(|| A2aFailure::internal("a task's status time is out of range"))?
                .into(),
            },
            artifacts: Some(
                built
                    .artifacts
                    .into_iter()
                    .map(|(id, parts)| {
                        Ok(Artifact {
                            artifact_id: id,
                            name: None,
                            description: None,
                            parts: a2a_parts(&parts)?,
                            metadata: None,
                            extensions: None,
                        })
                    })
                    .collect::<Result<Vec<_>, A2aFailure>>()?,
            ),
            history: Some(history),
            metadata: None,
        })
    }

    /// Reads the committed items of the handler's stream to the current head, without waiting,
    /// page by page. A task whose stream is gone next to a completed outcome is an invariant
    /// violation, never a task with its artifacts left out.
    async fn read_stream(
        &self,
        served: &A2aExport,
        handler: &A2aHandler<'_>,
        task: &OwnedInvocationId,
        invocation: &Invocation,
        view: &TaskView<'_>,
        built: &mut TaskContent,
    ) -> Result<(), A2aFailure> {
        let agent_id = OwnedAgentId::new(
            served.component.environment_id,
            task.agent_id()
                .ok_or_else(|| A2aFailure::internal("a task's invocation has no agent"))?,
        );
        let mut from_offset = Vec::new();
        loop {
            let read = self
                .worker_service
                .read_invocation_stream_slot(
                    &agent_id,
                    task.id(),
                    InvocationStreamSlotRead {
                        method: handler.method.name.clone(),
                        slot: RESULT_SLOT.to_string(),
                        from_offset: from_offset.clone(),
                        max_items: STREAM_PAGE_ITEMS,
                        max_bytes: STREAM_PAGE_BYTES,
                        wait_millis: 0,
                    },
                )
                .await
                .map_err(|error| service_failure(error, || unknown_task(&task.to_string())))?;
            let Some(read) = read else {
                // An `Err` result of a `result<stream, E>` has no stream, and an invocation that
                // ended without a result may never have opened one.
                if view.state == TaskState::Completed {
                    error!(
                        task = %task,
                        state = ?invocation.summary.state,
                        "The stream of a completed A2A task is missing next to its outcome"
                    );
                    return Err(A2aFailure::internal("the task's stream is missing"));
                }
                return Ok(());
            };
            // A queued invocation has not opened its stream, so it has no element schema yet.
            if read.queued {
                return Ok(());
            }
            let graph = read
                .element_schema
                .clone()
                .ok_or_else(|| A2aFailure::internal("a stream read has no element schema"))
                .and_then(|graph| SchemaGraph::try_from(graph).map_err(A2aFailure::internal))?;
            for item in &read.items {
                let Some(stream_slot_item::Content::Value(bytes)) = &item.content else {
                    return Err(A2aFailure::internal("a task stream item has no value"));
                };
                let value = ProtoSchemaValue::decode(bytes.as_slice())
                    .map_err(|error| A2aFailure::internal(error.to_string()))
                    .and_then(|value| SchemaValue::try_from(value).map_err(A2aFailure::internal))?;
                match handler.output {
                    A2aHandlerOutput::MultimodalStream => {
                        let parts = multimodal_parts(&graph, &graph.root, &value)
                            .map_err(A2aFailure::internal)?
                            .ok_or_else(|| {
                                A2aFailure::internal("a stream item is not a multimodal value")
                            })?;
                        built.add_artifact(OUTPUT_ARTIFACT_ID, parts, true);
                    }
                    _ => {
                        match TaskUpdate::from_schema_value(&value).map_err(A2aFailure::internal)? {
                            TaskUpdate::Progress(parts) => built.progress.push(parts),
                            TaskUpdate::Artifact {
                                id, parts, append, ..
                            } => built.add_artifact(&id, parts, append),
                        }
                    }
                }
            }
            // A closed stream can still have committed items past this page.
            if read.up_to_date {
                return Ok(());
            }
            if read.items.is_empty() {
                return Err(A2aFailure::internal(
                    "a task stream read made no progress before its head",
                ));
            }
            from_offset = read.next_offset;
        }
    }

    /// The answer of every push notification config method: inbound push is not in 2.0.
    pub fn push_notification_config() -> A2aFailure {
        A2AError::push_notification_not_supported().into()
    }
}

/// The artifacts and progress of a task, in the order of their first update.
#[derive(Default)]
struct TaskContent {
    artifacts: Vec<(String, Vec<StandardPart>)>,
    progress: Vec<Vec<StandardPart>>,
}

impl TaskContent {
    /// Adds `parts` to the artifact `id`: appended to it with `append`, else replacing it.
    fn add_artifact(&mut self, id: &str, parts: Vec<StandardPart>, append: bool) {
        match self
            .artifacts
            .iter_mut()
            .find(|(existing, _)| existing == id)
        {
            Some((_, existing)) if append => existing.extend(parts),
            Some((_, existing)) => *existing = parts,
            None => self.artifacts.push((id.to_string(), parts)),
        }
    }
}

/// The task view of `invocation`. The recorded result of a stream output holds the stream,
/// which no result read outside the invocation's session decodes, so a finished invocation of
/// a handler with a stream output has no result. Such an invocation completed with its stream:
/// an `Err` of a `result<stream, E>` holds no stream, so its result is always read.
fn view<'a>(
    handler: &A2aHandler<'_>,
    invocation: &'a Invocation,
) -> Result<TaskView<'a>, A2aFailure> {
    if invocation.result.is_none()
        && matches!(
            invocation.summary.state,
            InvocationState::Completed | InvocationState::BackgroundFailed
        )
        && matches!(
            handler.output,
            A2aHandlerOutput::MultimodalStream | A2aHandlerOutput::TaskUpdateStream
        )
    {
        return Ok(TaskView {
            state: TaskState::Completed,
            message: None,
            result: None,
        });
    }
    task_view(
        invocation.summary.state,
        invocation.result.as_ref(),
        handler.has_declared_error,
        handler.rejected_case,
    )
    .map_err(|message| {
        error!(
            invocation = %invocation.summary.invocation_id,
            message, "An A2A task has an impossible outcome"
        );
        A2aFailure::internal("the task has an impossible outcome")
    })
}

fn a2a_parts(parts: &[StandardPart]) -> Result<Vec<Part>, A2aFailure> {
    parts
        .iter()
        .map(|part| {
            a2a_part_from_standard(part).map_err(|error| A2aFailure::internal(error.to_string()))
        })
        .collect()
}

fn history_length(length: Option<i32>) -> Result<Option<usize>, A2aFailure> {
    match length {
        None => Ok(None),
        Some(length) if length < 0 => {
            Err(A2AError::invalid_params("historyLength must not be negative").into())
        }
        Some(length) => Ok(Some(length as usize)),
    }
}

/// The invocation states whose tasks may have `state`. A finished invocation's task state also
/// depends on its result, so the finished states are checked again after the listing.
fn invocation_states(state: &TaskState) -> Vec<InvocationState> {
    match state {
        TaskState::Submitted => vec![InvocationState::Pending, InvocationState::Scheduled],
        TaskState::Working => vec![
            InvocationState::Running,
            InvocationState::Waiting,
            InvocationState::Retrying,
            InvocationState::Interrupted,
        ],
        TaskState::Canceled => vec![InvocationState::Cancelled],
        TaskState::Completed | TaskState::Failed | TaskState::Rejected => vec![
            InvocationState::Completed,
            InvocationState::BackgroundFailed,
            InvocationState::Failed,
        ],
        TaskState::InputRequired | TaskState::AuthRequired | TaskState::Unspecified => vec![],
    }
}

/// The listing bound of a `statusTimestampAfter`. No invocation changed before the Unix epoch,
/// so an earlier bound is the epoch, and a bound past the last representable time is that time.
fn timestamp(time: chrono::DateTime<chrono::Utc>) -> jiff::Timestamp {
    if time < chrono::DateTime::UNIX_EPOCH {
        return jiff::Timestamp::UNIX_EPOCH;
    }
    jiff::Timestamp::new(time.timestamp(), time.timestamp_subsec_nanos() as i32)
        .unwrap_or(jiff::Timestamp::MAX)
}

/// The A2A failure of a rejected invocation start.
fn rejection(rejected: golem_api_grpc::proto::golem::worker::InvocationRejected) -> A2aFailure {
    match rejected.reason() {
        InvocationRejectionReason::NotFound => unknown_context(),
        InvocationRejectionReason::Validation => A2AError::invalid_params(rejected.error).into(),
        // The key of a scoped caller is its `messageId`, and the executor refuses it with
        // another request: another message, or the same message from another sign-in.
        InvocationRejectionReason::IdempotencyConflict => {
            A2AError::invalid_params("the messageId was already used by another request").into()
        }
        reason => {
            error!(
                ?reason,
                error = rejected.error,
                "An A2A task start was rejected"
            );
            A2aFailure::internal("the task could not start")
        }
    }
}

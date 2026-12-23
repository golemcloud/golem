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

use crate::durable_host::DurabilityHost;
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::InternalRetryResult;
use crate::durable_host::attribution::with_import_access;
use crate::durable_host::authorization::targets::agent_worker_target;
use crate::durable_host::concurrent::AccessClaimOptions;
use crate::durable_host::concurrent::AccessPermissionCheck;
use crate::durable_host::concurrent::CompletionDelivery;
use crate::durable_host::concurrent::DeferredCallReplayOutcome;
use crate::durable_host::concurrent::DurableCallSession;
use crate::durable_host::concurrent::DurableContext;
use crate::durable_host::concurrent::NotCancellable;
use crate::durable_host::concurrent::PermissionDecision;
use crate::durable_host::concurrent::PermissionTargets;
use crate::durable_host::concurrent::access_invocation_id;
use crate::durable_host::durability::HostFailureKind;
use crate::preview2::golem_api_1_x;
use crate::preview2::golem_api_1_x::host::ForkDetails;
use crate::preview2::golem_api_1_x::host::ForkResult;
use crate::preview2::golem_api_1_x::host::Host;
use crate::services::HasWorker;
use crate::services::agent_types::AgentTypesService;
use crate::services::component::ComponentService;
use crate::services::golem_config::GolemConfig;
use crate::services::oplog::CommitLevel;
use crate::services::oplog::OplogService;
use crate::services::worker::WorkerService;
use crate::services::worker_enumeration::WorkerEnumerationService;
use crate::services::worker_fork::ForkCallOwner;
use crate::services::worker_proxy::WorkerProxyError;
use crate::services::{HasComponentService, HasConfig, HasOplogService, HasWorkerService};
use crate::worker::Worker;
use crate::worker::status::calculate_last_known_status_with_checkpoint;
use crate::workerctx::InvocationContextManagement;
use crate::workerctx::StatusManagement;
use crate::workerctx::WorkerCtx;
use anyhow::anyhow;
use futures::future::BoxFuture;
use golem_common::model::AgentId;
use golem_common::model::InterruptKind;
use golem_common::model::OplogIndex;
use golem_common::model::OwnedAgentId;
use golem_common::model::RetryContext;
use golem_common::model::agent::{AgentTypeName, RegisteredAgentType};
use golem_common::model::card::AgentResourcePattern;
use golem_common::model::card::AgentVerb;
use golem_common::model::card::PermissionTarget;
use golem_common::model::card::owner::AgentOwnerLeafPattern;
use golem_common::model::card::owner::AgentOwnerPattern;
use golem_common::model::component::ComponentId;
use golem_common::model::component::ComponentRevision;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::DeniablePair;
use golem_common::model::oplog::DurableFunctionType;
use golem_common::model::oplog::HostRequestGolemApiAgentId;
use golem_common::model::oplog::HostRequestGolemApiComponentSlug;
use golem_common::model::oplog::HostRequestGolemApiForkAgent;
use golem_common::model::oplog::HostRequestGolemApiRevertAgent;
use golem_common::model::oplog::HostRequestGolemApiUpdateAgent;
use golem_common::model::oplog::HostRequestNoInput;
use golem_common::model::oplog::HostResponseGolemApiAgentMetadata;
use golem_common::model::oplog::HostResponseGolemApiComponentId;
use golem_common::model::oplog::HostResponseGolemApiFork;
use golem_common::model::oplog::HostResponseGolemApiIdempotencyKey;
use golem_common::model::oplog::HostResponseGolemApiSelfAgentMetadata;
use golem_common::model::oplog::HostResponseGolemApiUnit;
use golem_common::model::oplog::OplogEntry;
use golem_common::model::oplog::host_functions::GolemApiFork;
use golem_common::model::oplog::host_functions::GolemApiForkWorker;
use golem_common::model::oplog::host_functions::GolemApiGenerateIdempotencyKey;
use golem_common::model::oplog::host_functions::GolemApiGetAgentMetadata;
use golem_common::model::oplog::host_functions::GolemApiGetSelfMetadata;
use golem_common::model::oplog::host_functions::GolemApiResolveComponentId;
use golem_common::model::oplog::host_functions::GolemApiRevertWorker;
use golem_common::model::oplog::host_functions::GolemApiUpdateWorker;
use golem_common::model::oplog::payload::HostPayloadPair;
use golem_common::model::oplog::types::AgentMetadataForGuests;
use golem_common::model::oplog::{CreateRequest, CreateRequestKind};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tracing::debug;
use uuid::Uuid;
use wasmtime::component::Accessor;
use wasmtime::component::HasSelf;
use wasmtime::component::Resource;

fn classify_worker_proxy_error(err: &WorkerProxyError) -> HostFailureKind {
    match err {
        WorkerProxyError::BadRequest(_)
        | WorkerProxyError::Unauthorized(_)
        | WorkerProxyError::LimitExceeded(_)
        | WorkerProxyError::NotFound(_)
        | WorkerProxyError::AlreadyExists(_) => HostFailureKind::Permanent,
        // The worker service forwards the refusal of a never-live target inside the internal
        // error; retrying it cannot succeed.
        WorkerProxyError::InternalError(WorkerExecutorError::AgentNeverLive { .. }) => {
            HostFailureKind::Permanent
        }
        WorkerProxyError::InternalError(_) => HostFailureKind::Transient,
    }
}

const AGENT_OPERATION_PERMISSION_DENIED: &str = "agent operation permission denied";

fn agent_operation_denial(denied: bool) -> Option<String> {
    denied.then(|| AGENT_OPERATION_PERMISSION_DENIED.to_string())
}

fn agent_operation_error(error: String) -> golem_api_1_x::host::AgentOperationError {
    if error == AGENT_OPERATION_PERMISSION_DENIED {
        golem_api_1_x::host::AgentOperationError::PermissionDenied
    } else {
        golem_api_1_x::host::AgentOperationError::BackendError(error)
    }
}

fn classify_worker_executor_error(err: &WorkerExecutorError) -> HostFailureKind {
    match err {
        WorkerExecutorError::InvalidRequest { .. }
        | WorkerExecutorError::AgentAlreadyExists { .. }
        | WorkerExecutorError::CreateIdempotencyKeyConflict { .. }
        | WorkerExecutorError::AgentNotFound { .. }
        | WorkerExecutorError::AgentNeverLive { .. }
        | WorkerExecutorError::NeverLiveEffectRefused { .. }
        | WorkerExecutorError::PromiseNotFound { .. }
        | WorkerExecutorError::PromiseDropped { .. }
        | WorkerExecutorError::PromiseAlreadyCompleted { .. }
        | WorkerExecutorError::ParamTypeMismatch { .. }
        | WorkerExecutorError::NoValueInMessage
        | WorkerExecutorError::ValueMismatch { .. }
        | WorkerExecutorError::UnexpectedOplogEntry { .. }
        | WorkerExecutorError::InvalidAccount
        | WorkerExecutorError::PreviousInvocationFailed { .. }
        | WorkerExecutorError::PreviousInvocationExited
        | WorkerExecutorError::ComponentNotFound { .. } => HostFailureKind::Permanent,
        _ => HostFailureKind::Transient,
    }
}

/// The owner pattern of the agent with this ID in the caller's environment, from the component
/// and agent type of its Create entry. For an agent that does not exist, it is the deployed
/// agent type that the ID's tag names, so a caller without permission cannot tell whether the
/// agent exists. `None` when the agent does not exist and its tag names no deployed agent type.
pub(crate) async fn resolve_agent_owner<Ctx: WorkerCtx>(
    ctx: &mut (impl DurableContext<Ctx> + Send),
    agent_id: &AgentId,
) -> Result<Option<AgentOwnerPattern>, WorkerExecutorError> {
    ctx.with_ctx(|ctx| AgentOwnerResolver::capture(ctx))
        .agent_owner(agent_id)
        .await
}

/// Waits until the oplog reaches `replicas` replicas. The wait runs outside the Store, so sibling
/// guest tasks progress meanwhile, and races the agent's interrupt signal, so the agent remains
/// interruptible. It records nothing, so a dropped call only drops the wait.
pub(crate) async fn oplog_commit_access<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    replicas: u8,
) -> anyhow::Result<()> {
    let wait = with_import_access(accessor, |mut access| {
        let ctx = access.get();
        ctx.observe_function_call("golem::api", "oplog_commit");
        ctx.state
            .is_live()
            .then(|| (ctx.state.oplog.clone(), ctx.create_interrupt_signal()))
    });
    let Some((oplog, mut interrupt)) = wait else {
        return Ok(());
    };
    let timeout = Duration::from_secs(1);
    debug!("Worker committing oplog to {replicas} replicas");
    loop {
        // A refusal means the shard has a new owner, so nothing was committed and nothing can be.
        // It surfaces as `ShardLost`, which gives the agent up without writing, instead of
        // acknowledging a commit that did not happen or retrying one that never will.
        let committed = tokio::select! {
            kind = &mut interrupt => return Err(kind.into()),
            committed = oplog.wait_for_replicas(replicas, timeout) => {
                committed.map_err(|error| anyhow!(WorkerExecutorError::from(error)))?
            }
        };
        if committed {
            debug!("Worker committed oplog to {replicas} replicas");
            return Ok(());
        }
        debug!("Worker failed to commit oplog to {replicas} replicas, retrying");
        // Owner failures and entity cancellation interrupt without a signal broadcast.
        if let Some(kind) =
            with_import_access(accessor, |mut access| access.get().check_interrupt())
        {
            return Err(kind.into());
        }
    }
}

/// Resolves a component reference in the caller's environment. The durable call runs in an
/// attributed Store task, so sibling guest tasks progress while the component service answers;
/// the import's accessor delivers the result.
pub(crate) async fn resolve_component_id_access<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    component_slug: String,
) -> anyhow::Result<Option<golem_api_1_x::host::ComponentId>> {
    let invocation_id = access_invocation_id(accessor, accessor.getter())?;
    let (components, environment_id, application_id, account_id, captured, activity, interrupt) =
        with_import_access(accessor, |mut access| {
            let ctx = access.get();
            let owner = ctx.owner_environment_identity();
            (
                ctx.component_service().clone(),
                owner.environment_id,
                owner.application_id,
                owner.account_id,
                ctx.attribution.capture(),
                ctx.tail_work_tracker().activity(),
                ctx.create_interrupt_signal(),
            )
        });
    let (send, receive) = tokio::sync::oneshot::channel();
    accessor.spawn(async move |accessor| {
        captured
            .run(async move {
                let _activity = activity;
                let result = async {
                    let mut handle = DurableCallSession::<
                        GolemApiResolveComponentId,
                        NotCancellable,
                    >::start_access_with_options(
                        accessor,
                        accessor.getter(),
                        DurableFunctionType::WriteRemote,
                        AccessClaimOptions {
                            invocation_id,
                            ..Default::default()
                        },
                        HostRequestGolemApiComponentSlug {
                            component_slug: component_slug.clone(),
                        },
                    )
                    .await?;
                    if !handle.is_live() {
                        match handle
                            .replay_access_deferred(accessor, accessor.getter())
                            .await?
                        {
                            DeferredCallReplayOutcome::Replayed(response, delivery) => {
                                return Ok((response, delivery));
                            }
                            DeferredCallReplayOutcome::Incomplete(live) => handle = live,
                        }
                    }
                    let retry_properties = RetryContext::golem_api("resolve-component-id");
                    let mut interrupt = interrupt;
                    let result = loop {
                        let result = tokio::select! {
                            kind = &mut interrupt => {
                                return Err(handle.trap(anyhow::Error::from(kind)));
                            }
                            result = components.resolve_component(
                                component_slug.clone(),
                                environment_id,
                                application_id,
                                account_id,
                            ) => result,
                        };
                        match handle
                            .try_trigger_retry_or_loop_context(
                                accessor,
                                accessor.getter(),
                                &result,
                                classify_worker_executor_error,
                                retry_properties.clone(),
                            )
                            .await?
                        {
                            InternalRetryResult::Persist => break result,
                            InternalRetryResult::RetryInternally => continue,
                        }
                    };
                    let result = result.map_err(|err| err.to_string());
                    Ok(handle
                        .complete_access_deferred(
                            accessor,
                            accessor.getter(),
                            HostResponseGolemApiComponentId { result },
                        )
                        .await?)
                }
                .await;
                match send.send(result) {
                    Ok(()) | Err(Ok(_)) => Ok(()),
                    Err(Err(error)) => Err(wasmtime::Error::from_anyhow(error)),
                }
            })
            .await
    })?;
    let (response, delivery) = receive.await.map_err(|_| {
        WorkerExecutorError::runtime("component resolution continuation ended without a result")
    })??;
    let result = response
        .result
        .map(|opt| opt.map(golem_component_host::agent::encode_component_id))
        .map_err(|err| anyhow!(err))?;
    delivery.deliver_at_accessor_terminal(accessor).await?;
    Ok(result)
}

/// The services an agent operation's Store task uses outside the Store.
#[derive(Clone)]
pub(crate) struct AgentOperationDeps {
    worker_service: Arc<dyn WorkerService>,
    oplog_service: Arc<dyn OplogService>,
    component_service: Arc<dyn ComponentService>,
    agent_types_service: Arc<dyn AgentTypesService>,
    worker_enumeration_service: Arc<dyn WorkerEnumerationService>,
    config: Arc<GolemConfig>,
}

impl HasWorkerService for AgentOperationDeps {
    fn worker_service(&self) -> Arc<dyn WorkerService> {
        self.worker_service.clone()
    }
}

impl HasOplogService for AgentOperationDeps {
    fn oplog_service(&self) -> Arc<dyn OplogService> {
        self.oplog_service.clone()
    }
}

impl HasComponentService for AgentOperationDeps {
    fn component_service(&self) -> Arc<dyn ComponentService> {
        self.component_service.clone()
    }
}

impl HasConfig for AgentOperationDeps {
    fn config(&self) -> Arc<GolemConfig> {
        self.config.clone()
    }
}

/// Resolves owner patterns in the caller's environment from values taken from the Store, so a
/// permission check can resolve them while the guest keeps running.
#[derive(Clone)]
pub(crate) struct AgentOwnerResolver {
    environment_id: EnvironmentId,
    self_id: AgentId,
    self_type: Option<AgentTypeName>,
    owner_component: Option<golem_service_base::model::component::Component>,
    deps: AgentOperationDeps,
}

impl AgentOwnerResolver {
    pub(crate) fn capture<Ctx: WorkerCtx>(ctx: &DurableWorkerCtx<Ctx>) -> Self {
        Self {
            environment_id: ctx.owned_agent_id.environment_id,
            self_id: *ctx.agent_id(),
            self_type: ctx
                .public_state
                .worker()
                .get_initial_worker_metadata()
                .agent_type_name,
            owner_component: ctx.owner_component_metadata().cloned(),
            deps: AgentOperationDeps {
                worker_service: ctx.state.worker_service.clone(),
                oplog_service: ctx.state.oplog_service.clone(),
                component_service: ctx.state.component_service.clone(),
                agent_types_service: ctx.state.agent_types_service.clone(),
                worker_enumeration_service: ctx.state.worker_enumeration_service.clone(),
                config: ctx.state.config.clone(),
            },
        }
    }

    /// The targets of an operation on the calling agent itself. An owner without a component
    /// is denied.
    fn self_targets(&self, verb: AgentVerb) -> Result<Vec<PermissionTarget>, String> {
        let Some(component) = &self.owner_component else {
            return Err(AGENT_OPERATION_PERMISSION_DENIED.to_string());
        };
        let owner = AgentOwnerPattern::Agent {
            account: component.account_email.clone(),
            application: component.application_name.clone(),
            environment: component.environment_name.clone(),
            component: component.component_name.clone(),
            agent: AgentOwnerLeafPattern::agent(self.self_id, self.self_type.clone()),
        };
        Ok(vec![agent_worker_target(
            owner,
            verb,
            AgentResourcePattern::Empty,
        )])
    }

    /// See [`resolve_agent_owner`].
    async fn agent_owner(
        &self,
        agent_id: &AgentId,
    ) -> Result<Option<AgentOwnerPattern>, WorkerExecutorError> {
        let (component_id, agent_type) = if agent_id == &self.self_id {
            (
                self.owner_component.as_ref().map(|component| component.id),
                self.self_type.clone(),
            )
        } else {
            let owned_agent_id = OwnedAgentId::new(self.environment_id, agent_id);
            match self.deps.worker_service.get(&owned_agent_id).await? {
                Some(metadata) => (
                    metadata.initial_worker_metadata.component_id,
                    metadata.initial_worker_metadata.agent_type_name,
                ),
                None => {
                    let registered = match agent_id.type_id() {
                        Some(type_id) => {
                            self.deps
                                .agent_types_service
                                .get_by_type_id(self.environment_id, type_id)
                                .await?
                        }
                        None => None,
                    };
                    let Some(registered) = registered else {
                        return Ok(None);
                    };
                    (
                        Some(registered.implemented_by.component_id),
                        Some(registered.agent_type.type_name),
                    )
                }
            }
        };
        let Some(component_id) = component_id else {
            return Ok(None);
        };
        let component = self.component(component_id).await?;
        Ok(Some(AgentOwnerPattern::Agent {
            account: component.account_email,
            application: component.application_name,
            environment: component.environment_name,
            component: component.component_name,
            agent: AgentOwnerLeafPattern::agent(*agent_id, agent_type),
        }))
    }

    /// The metadata of a component of the caller's environment.
    async fn component(
        &self,
        component_id: ComponentId,
    ) -> Result<golem_service_base::model::component::Component, WorkerExecutorError> {
        let component = if let Some(component) = self
            .owner_component
            .as_ref()
            .filter(|component| component.id == component_id)
        {
            component.clone()
        } else {
            self.deps
                .component_service
                .get_metadata(component_id, None)
                .await?
        };
        if component.environment_id != self.environment_id {
            return Err(WorkerExecutorError::invalid_request(
                "The component does not belong to the caller's environment",
            ));
        }
        Ok(component)
    }

    /// The deployed agent type of the name in the caller's environment, with the target that
    /// viewing its agents requires.
    pub(crate) async fn agent_type_view(
        &self,
        agent_type_name: &AgentTypeName,
    ) -> Result<Option<(RegisteredAgentType, PermissionTarget)>, WorkerExecutorError> {
        let owner = self.owner_component.as_ref().ok_or_else(|| {
            WorkerExecutorError::invalid_request("operation requires a component owner")
        })?;
        let Some(registered) = self
            .deps
            .agent_types_service
            .get(
                self.environment_id,
                owner.id,
                owner.revision,
                agent_type_name,
            )
            .await?
        else {
            return Ok(None);
        };
        let component = self
            .component(registered.implemented_by.component_id)
            .await?;
        let owner = AgentOwnerPattern::Agent {
            account: component.account_email,
            application: component.application_name,
            environment: component.environment_name,
            component: component.component_name,
            agent: AgentOwnerLeafPattern::AgentTypeWildcard(
                registered.agent_type.type_name.clone(),
            ),
        };
        let target = agent_worker_target(owner, AgentVerb::View, AgentResourcePattern::Empty);
        Ok(Some((registered, target)))
    }

    /// The targets of an operation on an agent, resolved only when the call starts live work.
    /// An agent without an owner gets the canonical denial, so the caller cannot tell whether it
    /// exists. The lookup races the agent's interrupt signal.
    fn operation_targets(
        self,
        agent_id: AgentId,
        verb: AgentVerb,
        resource: AgentResourcePattern,
        interrupt: InterruptSignal,
    ) -> PermissionTargets {
        PermissionTargets::deferred(async move {
            let owner = tokio::select! {
                kind = interrupt => return Err(WorkerExecutorError::from(kind)),
                owner = self.agent_owner(&agent_id) => owner?,
            };
            Ok(match owner {
                Some(owner) => Ok(vec![agent_worker_target(owner, verb, resource)]),
                None => Err(AGENT_OPERATION_PERMISSION_DENIED.to_string()),
            })
        })
    }
}

type InterruptSignal = std::pin::Pin<Box<dyn Future<Output = InterruptKind> + Send>>;

/// A permission check whose failed authorization records the canonical agent-operation denial.
fn agent_operation_check(
    targets: PermissionTargets,
) -> (AccessPermissionCheck, PermissionDecision) {
    let (check, decision) = AccessPermissionCheck::with_targets(targets);
    (
        check.map_denial(|_| AGENT_OPERATION_PERMISSION_DENIED.to_string()),
        decision,
    )
}

/// The denial that a call's start decided, or `None` when the call is allowed or claimed a
/// recorded `Start`, which keeps its recorded decision.
async fn live_denial(decision: PermissionDecision) -> Result<Option<String>, WorkerExecutorError> {
    Ok(decision
        .await
        .map_err(|_| {
            WorkerExecutorError::runtime("durable call start lost its authorization decision")
        })?
        .and_then(Result::err))
}

/// Runs `task` in a Store task with the import's attribution and tail-work activity, and returns
/// its result. The task does not belong to the import's future: a guest that drops the import
/// leaves the task running to its terminal.
pub(crate) async fn retained_access<U, Ctx, R>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    what: &'static str,
    task: impl for<'a> FnOnce(
        &'a Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    ) -> BoxFuture<'a, anyhow::Result<R>>
    + Send
    + 'static,
) -> anyhow::Result<R>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    R: Send + 'static,
{
    let (captured, activity) = with_import_access(accessor, |mut access| {
        let ctx = access.get();
        (
            ctx.attribution.capture(),
            ctx.tail_work_tracker().activity(),
        )
    });
    let (send, receive) = tokio::sync::oneshot::channel();
    accessor.spawn(async move |accessor| {
        captured
            .run(async move {
                let _activity = activity;
                let result = task(accessor).await;
                match send.send(result) {
                    Ok(()) | Err(Ok(_)) => Ok(()),
                    Err(Err(error)) => Err(wasmtime::Error::from_anyhow(error)),
                }
            })
            .await
    })?;
    receive.await.map_err(|_| {
        WorkerExecutorError::runtime(format!("{what} continuation ended without a result"))
    })?
}

/// Reads the calling agent's own metadata. The permission check needs no lookup; the read runs
/// in a Store task, so sibling guest tasks progress while the worker answers.
pub(crate) async fn get_self_metadata_access<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
) -> anyhow::Result<
    Result<golem_api_1_x::host::AgentMetadata, golem_api_1_x::host::AgentOperationError>,
> {
    let invocation_id = access_invocation_id(accessor, accessor.getter())?;
    let (targets, worker) = with_import_access(accessor, |mut access| {
        let ctx = access.get();
        (
            AgentOwnerResolver::capture(ctx).self_targets(AgentVerb::View),
            ctx.public_state.worker(),
        )
    });
    let (response, delivery) = retained_access(accessor, "self metadata read", move |accessor| {
        Box::pin(async move {
            let (check, decision) =
                agent_operation_check(PermissionTargets::Ready(targets));
            let mut handle = DurableCallSession::<GolemApiGetSelfMetadata, NotCancellable>::start_access_with_options(
                accessor,
                accessor.getter(),
                DurableFunctionType::ReadLocal,
                AccessClaimOptions {
                    invocation_id,
                    permission_check: Some(check),
                    ..Default::default()
                },
                HostRequestNoInput {},
            )
            .await?;
            let denial = live_denial(decision).await?;
            if !handle.is_live() {
                match handle
                    .replay_access_deferred(accessor, accessor.getter())
                    .await?
                {
                    DeferredCallReplayOutcome::Replayed(response, delivery) => {
                        return Ok((response, delivery));
                    }
                    DeferredCallReplayOutcome::Incomplete(live) => handle = live,
                }
            }
            let response = match denial {
                Some(denial) => GolemApiGetSelfMetadata::denied(&HostRequestNoInput {}, &denial),
                None => HostResponseGolemApiSelfAgentMetadata {
                    result: Ok(worker.get_latest_worker_metadata().await.into()),
                },
            };
            Ok(handle
                .complete_access_deferred(accessor, accessor.getter(), response)
                .await?)
        })
    })
    .await?;
    delivery.deliver_at_accessor_terminal(accessor).await?;
    Ok(response
        .result
        .map(Into::into)
        .map_err(agent_operation_error))
}

/// Reads another agent's metadata. The owner lookup of the permission check and the metadata
/// read run in a Store task and race the interrupt signal. A denied read reports no agent.
pub(crate) async fn get_agent_metadata_access<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    agent_id: AgentId,
) -> anyhow::Result<Option<golem_api_1_x::host::AgentMetadata>> {
    let invocation_id = access_invocation_id(accessor, accessor.getter())?;
    let (resolver, lookup_interrupt, interrupt) = with_import_access(accessor, |mut access| {
        let ctx = access.get();
        (
            AgentOwnerResolver::capture(ctx),
            ctx.create_interrupt_signal(),
            ctx.create_interrupt_signal(),
        )
    });
    let (response, delivery) = retained_access(accessor, "agent metadata read", move |accessor| {
        Box::pin(async move {
            let deps = resolver.deps.clone();
            let environment_id = resolver.environment_id;
            let (check, decision) = agent_operation_check(resolver.operation_targets(
                agent_id,
                AgentVerb::View,
                AgentResourcePattern::Empty,
                lookup_interrupt,
            ));
            let request = HostRequestGolemApiAgentId { agent_id };
            let mut handle = DurableCallSession::<GolemApiGetAgentMetadata, NotCancellable>::start_access_with_options(
                accessor,
                accessor.getter(),
                DurableFunctionType::ReadRemote,
                AccessClaimOptions {
                    invocation_id,
                    permission_check: Some(check),
                    ..Default::default()
                },
                request.clone(),
            )
            .await?;
            let denial = live_denial(decision).await?;
            if !handle.is_live() {
                match handle
                    .replay_access_deferred(accessor, accessor.getter())
                    .await?
                {
                    DeferredCallReplayOutcome::Replayed(response, delivery) => {
                        return Ok((response, delivery));
                    }
                    DeferredCallReplayOutcome::Incomplete(live) => handle = live,
                }
            }
            let response = match denial {
                Some(denial) => GolemApiGetAgentMetadata::denied(&request, &denial),
                None => {
                    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
                    let metadata = tokio::select! {
                        kind = interrupt => {
                            return Err(handle.trap(anyhow::Error::from(kind)));
                        }
                        metadata = agent_metadata_for_guests(&deps, &owned_agent_id) => metadata,
                    };
                    match metadata {
                        Ok(metadata) => HostResponseGolemApiAgentMetadata {
                            result: Ok(metadata),
                        },
                        Err(error) => return Err(handle.trap(error)),
                    }
                }
            };
            Ok(handle
                .complete_access_deferred(accessor, accessor.getter(), response)
                .await?)
        })
    })
    .await?;
    let result = response
        .result
        .map(|metadata| metadata.map(Into::into))
        .map_err(|error| anyhow!(error))?;
    delivery.deliver_at_accessor_terminal(accessor).await?;
    Ok(result)
}

/// The metadata of an agent of the caller's environment with its status reconstructed from the
/// latest checkpoint, or `None` when the agent does not exist.
async fn agent_metadata_for_guests(
    deps: &AgentOperationDeps,
    owned_agent_id: &OwnedAgentId,
) -> anyhow::Result<Option<AgentMetadataForGuests>> {
    let Some(result) = deps.worker_service.get(owned_agent_id).await? else {
        return Ok(None);
    };
    let mut metadata = result.initial_worker_metadata;
    if let Some(last_known_status) = &result.last_known_status {
        metadata.last_known_status = last_known_status.clone();
    }
    let agent_mode = metadata.agent_mode;
    if let Some(status) = calculate_last_known_status_with_checkpoint(
        deps,
        owned_agent_id,
        metadata.fingerprint,
        agent_mode,
        result.last_known_status,
    )
    .await
    .map_err(|error| anyhow::Error::from(WorkerExecutorError::from(error)))?
    {
        metadata.last_known_status = status;
    }
    Ok(Some(metadata.into()))
}

/// Replays a claimed call or returns the live session. A call whose `Start` is recorded without
/// a terminal continues live.
async fn replay_or_live<U, Ctx, Pair>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    handle: DurableCallSession<Pair, NotCancellable>,
) -> anyhow::Result<
    Result<DurableCallSession<Pair, NotCancellable>, (Pair::Resp, CompletionDelivery)>,
>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    Pair: HostPayloadPair + Sync,
{
    if handle.is_live() {
        return Ok(Ok(handle));
    }
    Ok(
        match handle
            .replay_access_deferred(accessor, accessor.getter())
            .await?
        {
            DeferredCallReplayOutcome::Replayed(response, delivery) => Err((response, delivery)),
            DeferredCallReplayOutcome::Incomplete(live) => Ok(live),
        },
    )
}

/// Requests a revision update of an agent through the worker service. The owner lookup of the
/// permission check and the request run in a Store task that races the interrupt signal.
pub(crate) async fn update_agent_access<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    agent_id: AgentId,
    target_revision: ComponentRevision,
    mode: golem_api_grpc::proto::golem::worker::UpdateMode,
) -> anyhow::Result<Result<(), golem_api_1_x::host::AgentOperationError>> {
    let invocation_id = access_invocation_id(accessor, accessor.getter())?;
    let (resolver, caller, worker_proxy, lookup_interrupt, interrupt) =
        with_import_access(accessor, |mut access| {
            let ctx = access.get();
            (
                AgentOwnerResolver::capture(ctx),
                ctx.outgoing_caller(),
                ctx.state.worker_proxy.clone(),
                ctx.create_interrupt_signal(),
                ctx.create_interrupt_signal(),
            )
        });
    let (response, delivery) = retained_access(accessor, "agent update", move |accessor| {
        Box::pin(async move {
            let owned_agent_id = OwnedAgentId::new(resolver.environment_id, &agent_id);
            let (check, decision) = agent_operation_check(resolver.operation_targets(
                agent_id,
                AgentVerb::UpdateRevision,
                AgentResourcePattern::Empty,
                lookup_interrupt,
            ));
            let request = HostRequestGolemApiUpdateAgent {
                agent_id,
                target_revision,
                mode,
            };
            let start_request = request.clone();
            let handle = DurableCallSession::<GolemApiUpdateWorker, NotCancellable>::start_access_with_agent_authority_and_indexed_request(
                accessor,
                accessor.getter(),
                DurableFunctionType::WriteRemote,
                AccessClaimOptions {
                    invocation_id,
                    permission_check: Some(check),
                    ..Default::default()
                },
                move |_, _| Ok((start_request, None)),
            )
            .await?;
            let denial = live_denial(decision).await?;
            let mut handle = match replay_or_live(accessor, handle).await? {
                Ok(handle) => handle,
                Err(replayed) => return Ok(replayed),
            };
            let response = match denial {
                Some(denial) => GolemApiUpdateWorker::denied(&request, &denial),
                None => {
                    let retry_properties = RetryContext::golem_api("update-agent");
                    let caller = caller.map_err(|error| handle.trap(error))?;
                    let mut interrupt = interrupt;
                    let result = loop {
                        let auth_ctx = handle.agent_auth_ctx().clone();
                        let result = tokio::select! {
                            kind = &mut interrupt => {
                                return Err(handle.trap(anyhow::Error::from(kind)));
                            }
                            // The requester is the caller of every call that this code makes:
                            // the original caller of the chain, and this code as the immediate one.
                            result = worker_proxy.update(
                                &owned_agent_id,
                                target_revision,
                                mode,
                                false,
                                caller.clone(),
                                &auth_ctx,
                            ) => result,
                        };
                        match handle
                            .try_trigger_retry_or_loop_context(
                                accessor,
                                accessor.getter(),
                                &result,
                                classify_worker_proxy_error,
                                retry_properties.clone(),
                            )
                            .await?
                        {
                            InternalRetryResult::Persist => break result,
                            InternalRetryResult::RetryInternally => continue,
                        }
                    };
                    HostResponseGolemApiUnit {
                        result: result.map_err(|err| err.to_string()),
                    }
                }
            };
            Ok(handle
                .complete_access_deferred(accessor, accessor.getter(), response)
                .await?)
        })
    })
    .await?;
    delivery.deliver_at_accessor_terminal(accessor).await?;
    Ok(response.result.map_err(agent_operation_error))
}

/// Forks another agent through the worker service. The fork target derives from the call's
/// `Start` index, so a replay, and a repair of an incomplete call, reach the agent that the first
/// attempt created.
pub(crate) async fn fork_agent_access<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    source_agent_id: AgentId,
    oplog_index_cut_off: OplogIndex,
) -> anyhow::Result<Result<golem_api_1_x::host::AgentId, golem_api_1_x::host::AgentOperationError>>
{
    let invocation_id = access_invocation_id(accessor, accessor.getter())?;
    let (
        resolver,
        key_position,
        caller_fingerprint,
        caller,
        worker_proxy,
        lookup_interrupt,
        interrupt,
    ) = with_import_access(accessor, |mut access| {
        let ctx = access.get();
        let logical = ctx.state.take_logical_key_position();
        (
            AgentOwnerResolver::capture(ctx),
            ctx.idempotency_key_position(logical),
            ctx.public_state
                .worker()
                .get_initial_worker_metadata()
                .fingerprint,
            ctx.outgoing_caller(),
            ctx.state.worker_proxy.clone(),
            ctx.create_interrupt_signal(),
            ctx.create_interrupt_signal(),
        )
    });
    let (target_agent_id, response, delivery) =
        retained_access(accessor, "agent fork", move |accessor| {
            Box::pin(async move {
                let environment_id = resolver.environment_id;
                let caller_agent_id = resolver.self_id;
                let (check, decision) = agent_operation_check(resolver.operation_targets(
                    source_agent_id,
                    AgentVerb::Fork,
                    AgentResourcePattern::Empty,
                    lookup_interrupt,
                ));
                let mut handle = DurableCallSession::<GolemApiForkWorker, NotCancellable>::start_access_with_agent_authority_and_indexed_request(
                    accessor,
                    accessor.getter(),
                    DurableFunctionType::WriteRemote,
                    AccessClaimOptions {
                        invocation_id,
                        permission_check: Some(check),
                        ..Default::default()
                    },
                    move |start_index, _| {
                        Ok((
                            HostRequestGolemApiForkAgent {
                                source_agent_id,
                                target_agent_id: AgentId::allocated(
                                    environment_id,
                                    source_agent_id.type_tag(),
                                    caller_agent_id,
                                    caller_fingerprint,
                                    &key_position.derive(start_index),
                                ),
                                oplog_index_cut_off,
                            },
                            None,
                        ))
                    },
                )
                .await?;
                let denial = live_denial(decision).await?;
                let request = match handle
                    .recorded_request_access(accessor, accessor.getter())
                    .await
                {
                    Ok(request) => request,
                    Err(error) => return Err(handle.trap(error)),
                };
                let target_agent_id = request.target_agent_id;
                let mut handle = match replay_or_live(accessor, handle).await? {
                    Ok(handle) => handle,
                    Err((response, delivery)) => {
                        return Ok((target_agent_id, response, delivery));
                    }
                };
                let response = match denial {
                    Some(denial) => GolemApiForkWorker::denied(&request, &denial),
                    None => {
                        let owned_source_agent_id =
                            OwnedAgentId::new(environment_id, &source_agent_id);
                        let retry_properties = RetryContext::golem_api("fork-agent");
                        let caller = caller.map_err(|error| handle.trap(error))?;
                        let mut interrupt = interrupt;
                        let result = loop {
                            let auth_ctx = handle.agent_auth_ctx().clone();
                            let result = tokio::select! {
                                kind = &mut interrupt => {
                                    return Err(handle.trap(anyhow::Error::from(kind)));
                                }
                                result = worker_proxy.fork_worker(
                                    &owned_source_agent_id,
                                    &target_agent_id,
                                    &oplog_index_cut_off,
                                    caller.clone(),
                                    &auth_ctx,
                                ) => result,
                            };
                            match handle
                                .try_trigger_retry_or_loop_context(
                                    accessor,
                                    accessor.getter(),
                                    &result,
                                    classify_worker_proxy_error,
                                    retry_properties.clone(),
                                )
                                .await?
                            {
                                InternalRetryResult::Persist => break result,
                                InternalRetryResult::RetryInternally => continue,
                            }
                        };
                        HostResponseGolemApiUnit {
                            result: result.map_err(|err| err.to_string()),
                        }
                    }
                };
                let (response, delivery) = handle
                    .complete_access_deferred(accessor, accessor.getter(), response)
                    .await?;
                Ok((target_agent_id, response, delivery))
            })
        })
        .await?;
    delivery.deliver_at_accessor_terminal(accessor).await?;
    Ok(response
        .result
        .map(|()| golem_component_host::agent::encode_agent_id(target_agent_id))
        .map_err(agent_operation_error))
}

/// Reverts another agent through the worker service. A revert of the last invocations resolves
/// its cut point before the `Start`, and an admitted `Start` records it, so a repair of an
/// incomplete call never resolves it against newer history. A resolution failure denies every
/// caller. The agent cannot revert itself; that call records no permission decision.
pub(crate) async fn revert_agent_access<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    agent_id: AgentId,
    target: golem_common::model::agent::RevertWorkerTarget,
) -> anyhow::Result<Result<(), golem_api_1_x::host::AgentOperationError>> {
    let invocation_id = access_invocation_id(accessor, accessor.getter())?;
    let (resolver, caller, worker_proxy, lookup_interrupt, interrupt) =
        with_import_access(accessor, |mut access| {
            let ctx = access.get();
            (
                AgentOwnerResolver::capture(ctx),
                ctx.outgoing_caller(),
                ctx.state.worker_proxy.clone(),
                ctx.create_interrupt_signal(),
                ctx.create_interrupt_signal(),
            )
        });
    let (response, delivery) = retained_access(accessor, "agent revert", move |accessor| {
        Box::pin(async move {
            let is_self = agent_id == resolver.self_id;
            let owned_agent_id = OwnedAgentId::new(resolver.environment_id, &agent_id);
            let resolved_at_start = Arc::new(std::sync::Mutex::new(None));
            let permission_check = (!is_self).then(|| {
                let deps = resolver.deps.clone();
                let target = target.clone();
                let owned_agent_id = owned_agent_id.clone();
                let resolved_at_start = resolved_at_start.clone();
                let resolver = resolver.clone();
                let targets = async move {
                    let resolved = match &target {
                        golem_common::model::agent::RevertWorkerTarget::RevertLastInvocations(
                            count,
                        ) => match Worker::<Ctx>::resolve_revert_last_invocations(
                            &deps,
                            &owned_agent_id,
                            count.number_of_invocations,
                        )
                        .await
                        {
                            Ok(resolved) => Some(resolved),
                            // The failure describes the target's history, and the owner of a
                            // missing target comes from the current implementer of its type, not
                            // from the component that created an existing agent of that type.
                            // So every caller gets the denial that the permission check gives.
                            // A transient backend failure gets the same recorded denial.
                            Err(error) => {
                                debug!(
                                    agent_id = %owned_agent_id,
                                    error = %error,
                                    "Refused a guest revert after a failed count resolution"
                                );
                                return Ok(Err(AGENT_OPERATION_PERMISSION_DENIED.to_string()));
                            }
                        },
                        golem_common::model::agent::RevertWorkerTarget::RevertToOplogIndex(_) => {
                            None
                        }
                    };
                    let resource = match (&target, &resolved) {
                        (
                            golem_common::model::agent::RevertWorkerTarget::RevertToOplogIndex(
                                index,
                            ),
                            _,
                        ) => AgentResourcePattern::OplogIndex(index.last_oplog_index.into()),
                        (_, Some(resolved)) => {
                            AgentResourcePattern::OplogIndex(resolved.last_oplog_index.into())
                        }
                        (_, None) => AgentResourcePattern::Empty,
                    };
                    *resolved_at_start.lock().unwrap() = resolved;
                    Ok(match resolver.agent_owner(&agent_id).await? {
                        Some(owner) => Ok(vec![agent_worker_target(
                            owner,
                            AgentVerb::Revert,
                            resource,
                        )]),
                        None => Err(AGENT_OPERATION_PERMISSION_DENIED.to_string()),
                    })
                };
                PermissionTargets::deferred(async move {
                    tokio::select! {
                        kind = lookup_interrupt => Err(WorkerExecutorError::from(kind)),
                        targets = targets => targets,
                    }
                })
            });
            let (check, decision) = match permission_check {
                Some(targets) => {
                    let (check, decision) = agent_operation_check(targets);
                    (Some(check), Some(decision))
                }
                None => (None, None),
            };
            let start_target = target.clone();
            let start_resolved = resolved_at_start.clone();
            let mut handle = DurableCallSession::<GolemApiRevertWorker, NotCancellable>::start_access_with_agent_authority_and_indexed_request(
                accessor,
                accessor.getter(),
                DurableFunctionType::WriteRemote,
                AccessClaimOptions {
                    invocation_id,
                    permission_check: check,
                    ..Default::default()
                },
                move |_, denied| {
                    Ok((
                        HostRequestGolemApiRevertAgent {
                            agent_id,
                            target: start_target,
                            // The cut describes the target's history, so a denied request omits it.
                            resolved_revert: if denied {
                                None
                            } else {
                                start_resolved.lock().unwrap().clone()
                            },
                        },
                        None,
                    ))
                },
            )
            .await?;
            let denial = match decision {
                Some(decision) => live_denial(decision).await?,
                None => None,
            };
            let request = match handle
                .recorded_request_access(accessor, accessor.getter())
                .await
            {
                Ok(request) => request,
                Err(error) => return Err(handle.trap(error)),
            };
            let mut handle = match replay_or_live(accessor, handle).await? {
                Ok(handle) => handle,
                Err(replayed) => return Ok(replayed),
            };
            let response = if let Some(denial) = denial {
                GolemApiRevertWorker::denied(&request, &denial)
            } else if is_self {
                HostResponseGolemApiUnit {
                    result: Err(
                        "Self-revert is not supported; revert this agent through the external API or CLI"
                            .to_string(),
                    ),
                }
            } else {
                let retry_properties = RetryContext::golem_api("revert-agent");
                let caller = caller.map_err(|error| handle.trap(error))?;
                let mut interrupt = interrupt;
                let result = loop {
                    let auth_ctx = handle.agent_auth_ctx().clone();
                    let result = tokio::select! {
                        kind = &mut interrupt => {
                            return Err(handle.trap(anyhow::Error::from(kind)));
                        }
                        result = worker_proxy.revert(
                            &owned_agent_id,
                            request.target.clone(),
                            request.resolved_revert.clone(),
                            // The requester is the caller of every call that this code makes:
                            // the original caller of the chain, and this code as the immediate one.
                            caller.clone(),
                            &auth_ctx,
                        ) => result,
                    };
                    match handle
                        .try_trigger_retry_or_loop_context(
                            accessor,
                            accessor.getter(),
                            &result,
                            classify_worker_proxy_error,
                            retry_properties.clone(),
                        )
                        .await?
                    {
                        InternalRetryResult::Persist => break result,
                        InternalRetryResult::RetryInternally => continue,
                    }
                };
                HostResponseGolemApiUnit {
                    result: result.map_err(|err| err.to_string()),
                }
            };
            Ok(handle
                .complete_access_deferred(accessor, accessor.getter(), response)
                .await?)
        })
    })
    .await?;
    delivery.deliver_at_accessor_terminal(accessor).await?;
    Ok(response.result.map_err(agent_operation_error))
}

/// Forks the calling agent. The fork copies the oplog up to the entry before the call's `Start`
/// and writes the copy's own `Forked` result, so the copy continues from this call; the caller
/// gets `Original`. The target derives from the `Start` index.
pub(crate) async fn fork_access<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
) -> anyhow::Result<Result<ForkResult, golem_api_1_x::host::AgentOperationError>> {
    let invocation_id = access_invocation_id(accessor, accessor.getter())?;
    let (
        targets,
        key_position,
        fingerprint,
        owned_agent_id,
        created_by,
        fork_request,
        oplog,
        worker,
        worker_fork,
        interrupt,
    ) = with_import_access(accessor, |mut access| {
        let ctx = access.get();
        let logical = ctx.state.take_logical_key_position();
        (
            AgentOwnerResolver::capture(ctx).self_targets(AgentVerb::Fork),
            ctx.idempotency_key_position(logical),
            ctx.public_state
                .worker()
                .get_initial_worker_metadata()
                .fingerprint,
            ctx.owned_agent_id.clone(),
            ctx.created_by(),
            ctx.outgoing_caller().map(|caller| {
                CreateRequest::new(
                    CreateRequestKind::Fork,
                    None,
                    caller,
                    &ctx.clone_as_inherited_stack(&ctx.state.invocation_state().current_span_id),
                )
            }),
            ctx.state.oplog.clone(),
            ctx.public_state.worker(),
            ctx.state.worker_fork.clone(),
            ctx.create_interrupt_signal(),
        )
    });
    let (response, delivery) = retained_access(accessor, "fork", move |accessor| {
        Box::pin(async move {
            let (check, decision) =
                agent_operation_check(PermissionTargets::Ready(targets));
            let handle = DurableCallSession::<GolemApiFork, NotCancellable>::start_access_with_agent_authority_and_indexed_request(
                accessor,
                accessor.getter(),
                DurableFunctionType::WriteRemote,
                AccessClaimOptions {
                    invocation_id,
                    permission_check: Some(check),
                    ..Default::default()
                },
                move |_, _| Ok((HostRequestNoInput {}, None)),
            )
            .await?;
            let denial = live_denial(decision).await?;
            let target_agent_id = AgentId::allocated(
                owned_agent_id.environment_id,
                owned_agent_id.agent_id.type_tag(),
                owned_agent_id.agent_id,
                fingerprint,
                &key_position.derive(handle.start_index()),
            );
            let mut handle = match replay_or_live(accessor, handle).await? {
                Ok(handle) => handle,
                Err(replayed) => return Ok(replayed),
            };
            let response = match denial {
                Some(denial) => GolemApiFork::denied(&HostRequestNoInput {}, &denial),
                None => {
                    // The forked agent inherits the source state from this call's durable replay
                    // point. Force a commit so the eager `Start` is durable for the source's
                    // crash recovery.
                    let owner = match oplog.read(handle.start_index()).await {
                        Ok(OplogEntry::Start {
                            parent_start_index,
                            invocation_id,
                            observational_owner,
                            ..
                        }) => ForkCallOwner {
                            parent_start_index,
                            invocation_id,
                            observational_owner,
                        },
                        Ok(other) => {
                            return Err(handle.trap(anyhow!(
                                "the fork call's Start at {} is {other:?}",
                                handle.start_index()
                            )));
                        }
                        Err(error) => return Err(handle.trap(anyhow!(error))),
                    };
                    let oplog_index_cut_off = handle.start_index().previous();
                    worker
                        .commit_oplog_and_update_state(CommitLevel::Always)
                        .await
                        .map_err(|error| handle.trap(error))?;
                    let retry_properties = RetryContext::golem_api("fork");
                    let fork_request = fork_request.map_err(|error| handle.trap(error))?;
                    let mut interrupt = interrupt;
                    let result = loop {
                        let auth_ctx = handle.agent_auth_ctx().clone();
                        let result = tokio::select! {
                            kind = &mut interrupt => {
                                return Err(handle.trap(anyhow::Error::from(kind)));
                            }
                            result = worker_fork.fork_and_write_fork_result(
                                created_by,
                                &owned_agent_id,
                                &target_agent_id,
                                oplog_index_cut_off,
                                owner,
                                &auth_ctx,
                                fork_request.clone(),
                            ) => result,
                        };
                        match handle
                            .try_trigger_retry_or_loop_context(
                                accessor,
                                accessor.getter(),
                                &result,
                                classify_worker_executor_error,
                                retry_properties.clone(),
                            )
                            .await?
                        {
                            InternalRetryResult::Persist => break result,
                            InternalRetryResult::RetryInternally => continue,
                        }
                    };
                    HostResponseGolemApiFork {
                        forked_agent_id: Some(target_agent_id),
                        result: result
                            .map(|()| golem_common::model::ForkResult::Original)
                            .map_err(|err| err.to_string()),
                    }
                }
            };
            Ok(handle
                .complete_access_deferred(accessor, accessor.getter(), response)
                .await?)
        })
    })
    .await?;
    delivery.deliver_at_accessor_terminal(accessor).await?;
    match response.result {
        Ok(fork_result) => {
            let forked_agent_id = response
                .forked_agent_id
                .ok_or_else(|| anyhow!("a successful fork recorded no target"))?;
            let details = ForkDetails {
                forked_agent_id: golem_component_host::agent::encode_agent_id(forked_agent_id),
            };
            Ok(Ok(match fork_result {
                golem_common::model::ForkResult::Original => ForkResult::Original(details),
                golem_common::model::ForkResult::Forked => ForkResult::Forked(details),
            }))
        }
        Err(error) => Ok(Err(agent_operation_error(error))),
    }
}

impl<Ctx: WorkerCtx> Host for DurableWorkerCtx<Ctx> {
    async fn get_promise(
        &mut self,
        promise_id: golem_api_1_x::host::PromiseId,
    ) -> anyhow::Result<Resource<GetPromiseResultEntry>> {
        let entry = GetPromiseResultEntry::new(
            self.owned_agent_id().environment_id,
            golem_component_host::agent::decode_promise_id(promise_id),
            self.state.promise_service.clone(),
        );
        Ok(self.table().push(entry)?)
    }

    async fn trap(&mut self, reason: String) -> anyhow::Result<()> {
        self.observe_function_call("golem::api", "trap");
        Err(anyhow::Error::new(wasmtime::Trap::UnreachableCodeReached)
            .context(format!("guest-requested trap: {reason}")))
    }

    async fn generate_idempotency_key(&mut self) -> anyhow::Result<golem_api_1_x::host::Uuid> {
        let handle = DurableCallSession::<GolemApiGenerateIdempotencyKey, NotCancellable>::start(
            self,
            HostRequestNoInput {},
            DurableFunctionType::WriteRemote,
        )
        .await?;

        // Even though `IdempotencyKey::derived` is used, we still need to persist this, because the
        // derived key depends on the oplog index. The key derives from this call's own `Start`
        // index, which an incomplete-replay re-execution reuses.
        let key = handle
            .idempotency_key_position(self)
            .derive(handle.start_index());

        let result = handle
            .run(self, async |_| {
                let uuid = Uuid::parse_str(&key.value.to_string()).unwrap(); // this is guaranteed to be an uuid
                Ok::<_, anyhow::Error>(HostResponseGolemApiIdempotencyKey { uuid })
            })
            .await?;
        Ok(result.uuid.into())
    }
}

mod agents;
mod conversions;
mod oplog;
mod promises;
pub use agents::GetAgentsEntry;
pub use oplog::{GetOplogEntry, GetOplogReader, SearchOplogEntry, SearchOplogReader};
pub use promises::GetPromiseResultEntry;

#[cfg(test)]
mod tests {
    use super::classify_worker_proxy_error;
    use crate::durable_host::durability::HostFailureKind;
    use crate::services::worker_proxy::WorkerProxyError;
    use golem_common::model::AgentId;
    use golem_service_base::error::worker_executor::WorkerExecutorError;
    use test_r::test;

    /// A never-live refusal that the worker service wraps as an internal error fails the host
    /// call at once; other internal errors stay transient.
    #[test]
    fn a_wrapped_never_live_refusal_is_permanent() {
        assert!(matches!(
            classify_worker_proxy_error(&WorkerProxyError::InternalError(
                WorkerExecutorError::AgentNeverLive {
                    agent_id: AgentId::from_parts(7, 1),
                }
            )),
            HostFailureKind::Permanent
        ));
        assert!(matches!(
            classify_worker_proxy_error(&WorkerProxyError::InternalError(
                WorkerExecutorError::unknown("transport")
            )),
            HostFailureKind::Transient
        ));
    }
}

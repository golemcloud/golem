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

use super::{
    Accessor, Arc, CallReplayOutcome, ClassifiedHostError, Context, DiscoveredTool,
    DurableCallSession, DurableFunctionType, DurableWorkerCtx, GolemSpecificWasmTrap,
    GolemToolGetAllTools, GolemToolGetTool, HasSelf, HostFailureKind, HostRequestGolemToolGetTool,
    HostRequestNoInput, HostResponseGolemToolTool, HostResponseGolemToolTools, InternalRetryResult,
    NotCancellable, ResolvedOwnerContext, SerializableToolDiscoverySnapshot, ToolBindingOwner,
    ToolDeploymentState, ToolDiscoveryError, ToolName, WitRegisteredTool, WitTool, WorkerCtx,
    WorkerExecutorError, get_accessible_tool_from_deployment, get_accessible_tools_from_deployment,
};
use crate::durable_host::call_coordinator::{
    capture_live_agent_authority_access, process_pending_replay_events_access,
};
use crate::durable_host::concurrent::{
    AccessClaimOptions, CompletionDelivery, DeferredCallReplayOutcome, access_invocation_id,
};
use crate::durable_host::golem::v1x::retained_access;
use crate::services::HasWorker;
use crate::services::environment_state::EnvironmentStateService;
use golem_common::model::RetryProperties;
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::StandaloneToolInvocation;
use golem_service_base::model::auth::AuthCtx;

impl TryFrom<&DiscoveredTool> for WitRegisteredTool {
    type Error = anyhow::Error;

    fn try_from(value: &DiscoveredTool) -> Result<Self, Self::Error> {
        let name = value.definition.name().unwrap_or("<unnamed tool>");
        let definition = WitTool::try_from(&value.definition).with_context(|| {
            format!(
                "failed to encode discovered tool '{name}' implemented by component {}",
                value.implemented_by
            )
        })?;

        Ok(Self {
            lookup_name: value.lookup_name.clone(),
            definition,
            implemented_by: golem_component_host::agent::encode_component_id(value.implemented_by),
        })
    }
}

pub(super) fn classify_tool_discovery_error(error: &ToolDiscoveryError) -> HostFailureKind {
    match error {
        ToolDiscoveryError::Retrieval(_) => HostFailureKind::Transient,
        ToolDiscoveryError::Mcp(error) => match error {
            golem_service_base::clients::registry::RegistryServiceError::InternalServerError(_)
            | golem_service_base::clients::registry::RegistryServiceError::InternalClientError(_) => {
                HostFailureKind::Transient
            }
            _ => HostFailureKind::Permanent,
        },
        ToolDiscoveryError::AgentContextRequired
        | ToolDiscoveryError::MissingDeploymentRevision { .. }
        | ToolDiscoveryError::InconsistentSnapshot { .. } => HostFailureKind::Permanent,
    }
}

pub(super) fn terminal_tool_discovery_error(message: String) -> anyhow::Error {
    anyhow::Error::new(ClassifiedHostError {
        kind: HostFailureKind::Permanent,
        message,
    })
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    pub(super) fn tool_binding_owner(&self) -> Result<ToolBindingOwner, WorkerExecutorError> {
        match self.owner_context() {
            ResolvedOwnerContext::Agent(agent) => Ok(ToolBindingOwner::AgentType {
                agent_type_name: agent.agent_type.clone(),
            }),
            ResolvedOwnerContext::StandaloneTool(_) => Ok(ToolBindingOwner::Declaration),
            ResolvedOwnerContext::OplogProcessor => Ok(ToolBindingOwner::ComponentBaseline {
                component_id: self.require_owner_component_metadata()?.id,
            }),
        }
    }

    pub(super) fn standalone_tool_pin(
        &self,
    ) -> Option<Box<golem_common::model::oplog::StandaloneToolInvocation>> {
        self.public_state
            .worker()
            .get_initial_worker_metadata()
            .standalone_tool
    }
}

/// The inputs of a live tool discovery, read from the Store before the discovery awaits.
pub(super) struct ToolDiscoveryProbe {
    service: Arc<dyn EnvironmentStateService>,
    environment_id: EnvironmentId,
    owner_component: Result<(ComponentId, ComponentRevision), WorkerExecutorError>,
    standalone_tool: Option<Box<StandaloneToolInvocation>>,
    binding_owner: ToolBindingOwner,
}

impl ToolDiscoveryProbe {
    pub(super) fn capture<Ctx: WorkerCtx>(
        ctx: &DurableWorkerCtx<Ctx>,
    ) -> Result<Self, WorkerExecutorError> {
        Ok(Self {
            service: ctx.state.environment_state_service.clone(),
            environment_id: ctx.state.owned_agent_id.environment_id,
            owner_component: ctx
                .require_owner_component_metadata()
                .map(|component| (component.id, component.revision)),
            standalone_tool: ctx.standalone_tool_pin(),
            binding_owner: ctx.tool_binding_owner()?,
        })
    }

    /// A standalone tool reads the environment's current deployment; any other owner reads the
    /// deployment that runs its component revision.
    async fn deployment(&self) -> Result<Option<Arc<ToolDeploymentState>>, ToolDiscoveryError> {
        if self.standalone_tool.is_some() {
            self.service
                .get_current_tool_deployment_state(self.environment_id)
                .await
        } else {
            let (component_id, component_revision) = self.owner_component.clone()?;
            self.service
                .get_live_tool_deployment_state(
                    self.environment_id,
                    component_id,
                    component_revision,
                )
                .await
        }
    }

    /// The tools of `deployment` that this owner can see. A standalone tool sees the tools its
    /// pin declares; any other owner also sees the recorded MCP tools of `snapshot`.
    fn discovered_tools(
        &self,
        deployment: Option<&ToolDeploymentState>,
        selected_name: Option<&ToolName>,
        snapshot: SerializableToolDiscoverySnapshot,
    ) -> Result<Vec<Arc<DiscoveredTool>>, ToolDiscoveryError> {
        let owner = &self.binding_owner;
        let Some(pin) = &self.standalone_tool else {
            return merge_discovered_tools(deployment, owner, selected_name, snapshot);
        };
        let Some(deployment) = deployment else {
            return Err(ToolDiscoveryError::InconsistentSnapshot {
                details: "standalone tool has no current consumer deployment".into(),
            });
        };
        pin.activation
            .registered_tool
            .configuration
            .tools
            .iter()
            .filter(|name| selected_name.is_none_or(|selected| *name == selected))
            .map(|name| {
                let activation = deployment
                    .declaration_activation(name, owner)
                    .map_err(|details| ToolDiscoveryError::InconsistentSnapshot { details })?
                    .ok_or_else(|| ToolDiscoveryError::dangling_binding(owner, name))?;
                let mut tool = DiscoveredTool::new(
                    activation.effective_definition().clone(),
                    activation.registered_tool.source.clone(),
                );
                tool.lookup_name = name.to_string();
                Ok(Arc::new(tool))
            })
            .collect()
    }

    /// Observes the owner's deployment and, unless the owner is a standalone tool or `name`
    /// selects a native tool, the deployment's MCP imports. `auth` runs only when an MCP import
    /// must be observed, so an owner without MCP imports never waits for its agent authority.
    async fn observe(
        &self,
        name: Option<&ToolName>,
        auth: impl AsyncFnOnce() -> Result<Option<AuthCtx>, WorkerExecutorError>,
    ) -> Result<
        (
            SerializableToolDiscoverySnapshot,
            Option<Arc<ToolDeploymentState>>,
        ),
        ToolDiscoveryError,
    > {
        use golem_common::model::mcp_import::{McpImportSource, mcp_import_bridge_source};
        use golem_common::model::oplog::payload::types::{
            SerializableDiscoveredTools, SerializableMcpImportDiscovery,
        };

        let deployment = self.deployment().await?;
        self.discovered_tools(
            deployment.as_deref(),
            name,
            SerializableToolDiscoverySnapshot {
                deployment_revision: deployment
                    .as_ref()
                    .map(|state| state.deployment_revision.get()),
                dynamic_tools: Vec::new(),
            },
        )?;
        let mut dynamic_tools = Vec::new();
        if let Some(state) = deployment.as_deref()
            && self.standalone_tool.is_none()
            && !state.mcp_imports.is_empty()
            && !name.is_some_and(|name| state.registered_tools.contains_key(name))
        {
            let auth = auth()
                .await?
                .ok_or(ToolDiscoveryError::AgentContextRequired)?;
            for index in 0..state.mcp_imports.len() {
                let source = McpImportSource {
                    environment_id: self.environment_id,
                    deployment_revision: state.deployment_revision,
                    import_index: index.try_into().map_err(|_| {
                        ToolDiscoveryError::InconsistentSnapshot {
                            details: "too many MCP imports".into(),
                        }
                    })?,
                    upstream_tool_name: String::new(),
                };
                let observation = self
                    .service
                    .resolve_mcp_import(&source, &auth, false)
                    .await
                    .map_err(ToolDiscoveryError::Mcp)?;
                let found = name.is_some_and(|name| {
                    observation
                        .tools
                        .iter()
                        .any(|tool| tool.definition.name() == Some(name.as_str()))
                });
                dynamic_tools.push(SerializableMcpImportDiscovery {
                    import_index: source.import_index,
                    tools: SerializableDiscoveredTools(
                        observation
                            .tools
                            .into_iter()
                            .map(|tool| {
                                DiscoveredTool::new(tool.definition, mcp_import_bridge_source())
                            })
                            .collect(),
                    ),
                    exclusions: observation
                        .diagnostics
                        .into_iter()
                        .map(|diagnostic| (diagnostic.upstream_name, diagnostic.reason))
                        .collect(),
                });
                if found {
                    break;
                }
            }
        }
        let deployment_revision = deployment
            .as_ref()
            .map(|deployment| deployment.deployment_revision.get());
        Ok((
            SerializableToolDiscoverySnapshot {
                deployment_revision,
                dynamic_tools,
            },
            deployment,
        ))
    }

    /// The recorded snapshot, or the terminal error that a recorded discovery failure raises.
    fn snapshot(
        &self,
        tool_name: Option<&str>,
        response: Result<SerializableToolDiscoverySnapshot, String>,
    ) -> anyhow::Result<SerializableToolDiscoverySnapshot> {
        response.map_err(|error| {
            terminal_tool_discovery_error(match tool_name {
                Some(tool_name) => format!(
                    "failed to discover tool '{tool_name}' for owner '{:?}' in environment '{}': {error}",
                    self.binding_owner, self.environment_id
                ),
                None => format!(
                    "failed to discover tools for owner '{:?}' in environment '{}': {error}",
                    self.binding_owner, self.environment_id
                ),
            })
        })
    }

    /// Merges a recorded snapshot with the deployment it names. `live` is the deployment that
    /// this run observed, which avoids a second fetch of the same revision.
    async fn merge(
        &self,
        name: Option<&ToolName>,
        snapshot: SerializableToolDiscoverySnapshot,
        live: Option<Arc<ToolDeploymentState>>,
    ) -> anyhow::Result<Vec<Arc<DiscoveredTool>>> {
        let deployment = self.rehydrate(snapshot.deployment_revision, live).await?;
        self.discovered_tools(deployment.as_deref(), name, snapshot)
            .map_err(|error| terminal_tool_discovery_error(error.to_string()))
    }

    async fn rehydrate(
        &self,
        revision: Option<u64>,
        live: Option<Arc<ToolDeploymentState>>,
    ) -> anyhow::Result<Option<Arc<ToolDeploymentState>>> {
        let Some(revision) = revision else {
            return Ok(None);
        };
        let revision = revision.try_into().map_err(|error| {
            terminal_tool_discovery_error(format!(
                "recorded invalid tool deployment revision {revision}: {error}"
            ))
        })?;
        if let Some(deployment) = live.filter(|state| state.deployment_revision == revision) {
            return Ok(Some(deployment));
        }
        self.service
            .get_tool_deployment_state_at_revision(self.environment_id, revision)
            .await
            .map(Some)
            .map_err(|error| {
                anyhow::Error::new(ClassifiedHostError {
                    kind: classify_tool_discovery_error(&error),
                    message: format!(
                        "failed to rehydrate recorded tool deployment revision {revision}: {error}"
                    ),
                })
            })
    }
}

fn is_mcp_limit_exceeded<T>(result: &Result<T, ToolDiscoveryError>) -> bool {
    matches!(
        result,
        Err(ToolDiscoveryError::Mcp(
            golem_service_base::clients::registry::RegistryServiceError::LimitExceeded(_)
        ))
    )
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    /// Discovers one tool from a synchronous host operation; the `get-tool` import uses
    /// [`get_tool_access`] and records the same payloads.
    pub(crate) async fn get_tool_model(
        &mut self,
        tool_name: String,
    ) -> anyhow::Result<Option<Arc<DiscoveredTool>>> {
        self.process_pending_replay_events().await?;
        let valid_tool_name = ToolName::try_from(tool_name.as_str()).ok();
        let probe = ToolDiscoveryProbe::capture(self)?;

        let mut handle = DurableCallSession::<GolemToolGetTool, NotCancellable>::start(
            self,
            HostRequestGolemToolGetTool {
                name: tool_name.clone(),
            },
            DurableFunctionType::ReadRemote,
        )
        .await?;
        let mut live_deployment = None;

        let response = 'result: {
            if !handle.is_live() {
                match handle.replay(self).await? {
                    CallReplayOutcome::Replayed(replayed) => break 'result replayed,
                    CallReplayOutcome::Incomplete(live) => handle = live,
                }
            }

            let result = match &valid_tool_name {
                None => Ok((
                    SerializableToolDiscoverySnapshot {
                        deployment_revision: None,
                        dynamic_tools: Vec::new(),
                    },
                    None,
                )),
                Some(valid_tool_name) => loop {
                    let result = probe
                        .observe(Some(valid_tool_name), async || {
                            self.capture_agent_auth_ctx_at_boundary().await
                        })
                        .await;
                    if is_mcp_limit_exceeded(&result) {
                        return Err(handle
                            .trap(GolemSpecificWasmTrap::WorkerMonthlyHttpCallBudgetExhausted));
                    }
                    match handle
                        .try_trigger_retry_or_loop(self, &result, classify_tool_discovery_error)
                        .await?
                    {
                        InternalRetryResult::Persist => break result,
                        InternalRetryResult::RetryInternally => continue,
                    }
                },
            };
            let result = result.map(|(snapshot, deployment)| {
                live_deployment = deployment;
                snapshot
            });

            handle
                .complete(
                    self,
                    HostResponseGolemToolTool {
                        result: result.map_err(|error| error.to_string()),
                    },
                )
                .await?
        };

        let snapshot = probe.snapshot(Some(&tool_name), response.result)?;
        let Some(valid_tool_name) = valid_tool_name else {
            return Ok(None);
        };
        Ok(probe
            .merge(Some(&valid_tool_name), snapshot, live_deployment)
            .await?
            .into_iter()
            .find(|tool| tool.lookup_name == valid_tool_name.as_str()))
    }
}

/// Runs a discovery Start, probe and End in a retained Store task, then merges the recorded
/// snapshot. A guest that drops the import leaves the task running to its End.
async fn discover_tools_access<U, Ctx, Pair>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    request: Pair::Req,
    tool_name: Option<String>,
    response: fn(Result<SerializableToolDiscoverySnapshot, String>) -> Pair::Resp,
    recorded: fn(Pair::Resp) -> Result<SerializableToolDiscoverySnapshot, String>,
) -> anyhow::Result<(Vec<Arc<DiscoveredTool>>, CompletionDelivery)>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    Pair: golem_common::model::oplog::payload::HostPayloadPair + Sync,
{
    let invocation_id = access_invocation_id(accessor, accessor.getter())?;
    // `None` discovers every tool; `Some(None)` is an invalid name, which records an empty
    // snapshot without a probe.
    let selected = tool_name
        .as_deref()
        .map(|name| ToolName::try_from(name).ok());
    let skip_probe = matches!(selected, Some(None));
    let name = selected.flatten();
    let probe_name = name.clone();
    let (probe, result, live, delivery) =
        retained_access(accessor, "tool discovery", move |accessor| {
            Box::pin(async move {
                process_pending_replay_events_access(accessor, accessor.getter()).await?;
                let probe =
                    accessor.with(|mut access| ToolDiscoveryProbe::capture(access.get()))?;
                let mut handle =
                    DurableCallSession::<Pair, NotCancellable>::start_access_with_options(
                        accessor,
                        accessor.getter(),
                        DurableFunctionType::ReadRemote,
                        AccessClaimOptions {
                            invocation_id,
                            ..Default::default()
                        },
                        request,
                    )
                    .await?;
                if !handle.is_live() {
                    match handle
                        .replay_access_deferred(accessor, accessor.getter())
                        .await?
                    {
                        DeferredCallReplayOutcome::Replayed(response, delivery) => {
                            return Ok((probe, recorded(response), None, delivery));
                        }
                        DeferredCallReplayOutcome::Incomplete(live) => handle = live,
                    }
                }
                let result = if skip_probe {
                    Ok((
                        SerializableToolDiscoverySnapshot {
                            deployment_revision: None,
                            dynamic_tools: Vec::new(),
                        },
                        None,
                    ))
                } else {
                    loop {
                        let result = probe
                            .observe(probe_name.as_ref(), async || {
                                capture_live_agent_authority_access(
                                    accessor,
                                    accessor.getter(),
                                    |ctx| ctx.agent_auth_ctx(),
                                )
                                .await
                            })
                            .await;
                        if is_mcp_limit_exceeded(&result) {
                            return Err(handle.trap(
                                GolemSpecificWasmTrap::WorkerMonthlyHttpCallBudgetExhausted,
                            ));
                        }
                        match handle
                            .try_trigger_retry_or_loop_context(
                                accessor,
                                accessor.getter(),
                                &result,
                                classify_tool_discovery_error,
                                RetryProperties::new(),
                            )
                            .await?
                        {
                            InternalRetryResult::Persist => break result,
                            InternalRetryResult::RetryInternally => continue,
                        }
                    }
                };
                let (result, live) = match result {
                    Ok((snapshot, live)) => (Ok(snapshot), live),
                    Err(error) => (Err(error.to_string()), None),
                };
                let (response, delivery) = handle
                    .complete_access_deferred(accessor, accessor.getter(), response(result))
                    .await?;
                Ok((probe, recorded(response), live, delivery))
            })
        })
        .await?;
    delivery
        .continue_with(async {
            let snapshot = probe.snapshot(tool_name.as_deref(), result)?;
            if skip_probe {
                Ok(Vec::new())
            } else {
                probe.merge(name.as_ref(), snapshot, live).await
            }
        })
        .await
}

/// The `get-all-tools` import.
pub(super) async fn get_all_tools_access<U, Ctx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
) -> anyhow::Result<Vec<WitRegisteredTool>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
{
    let (tools, delivery) = discover_tools_access::<_, _, GolemToolGetAllTools>(
        accessor,
        HostRequestNoInput {},
        None,
        |result| HostResponseGolemToolTools { result },
        |response| response.result,
    )
    .await?;
    let tools = delivery
        .continue_with(async {
            tools
                .iter()
                .map(|tool| WitRegisteredTool::try_from(tool.as_ref()))
                .collect::<anyhow::Result<Vec<_>>>()
        })
        .await;
    let (tools, delivery) = tools?;
    delivery.deliver_at_accessor_terminal(accessor).await?;
    Ok(tools)
}

/// The `get-tool` import. An invalid name records an empty snapshot and returns `none`.
pub(super) async fn get_tool_access<U, Ctx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    tool_name: String,
) -> anyhow::Result<Option<WitRegisteredTool>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
{
    let (tools, delivery) = discover_tools_access::<_, _, GolemToolGetTool>(
        accessor,
        HostRequestGolemToolGetTool {
            name: tool_name.clone(),
        },
        Some(tool_name.clone()),
        |result| HostResponseGolemToolTool { result },
        |response| response.result,
    )
    .await?;
    let tool = delivery
        .continue_with(async {
            tools
                .into_iter()
                .find(|tool| tool.lookup_name == tool_name)
                .map(|tool| WitRegisteredTool::try_from(tool.as_ref()))
                .transpose()
        })
        .await;
    let (tool, delivery) = tool?;
    delivery.deliver_at_accessor_terminal(accessor).await?;
    Ok(tool)
}

pub(super) fn merge_discovered_tools(
    deployment: Option<&ToolDeploymentState>,
    owner: &ToolBindingOwner,
    selected_name: Option<&ToolName>,
    snapshot: SerializableToolDiscoverySnapshot,
) -> Result<Vec<Arc<DiscoveredTool>>, ToolDiscoveryError> {
    let mut tools = match selected_name {
        Some(name) => get_accessible_tool_from_deployment(deployment, owner, name)?
            .into_iter()
            .collect(),
        None => get_accessible_tools_from_deployment(deployment, owner)?,
    };
    // A native name remains reserved even when it is not bound to this agent.
    let mut names = deployment
        .into_iter()
        .flat_map(|state| state.registered_tools.keys())
        .map(|name| name.as_str().to_owned())
        .collect::<std::collections::BTreeSet<_>>();
    for observation in snapshot.dynamic_tools {
        for mut tool in observation.tools.0 {
            if let Some(name) = tool.definition.name()
                && selected_name.is_none_or(|selected| selected.as_str() == name)
                && names.insert(name.to_owned())
            {
                let tool_name = ToolName::try_from(name)
                    .map_err(|details| ToolDiscoveryError::InconsistentSnapshot { details })?;
                if let Some(deployment) = deployment {
                    let configuration = &deployment.tool_middleware_configuration;
                    let environment_binding = configuration.environment_bindings.get(&tool_name);
                    let (config, readable, revealable) =
                        crate::services::environment_state::mcp_binding_scopes(environment_binding);
                    let compiled = golem_common::model::tool_middleware::compile::compile_discovered_tool_middleware_chain(
                        deployment.deployment_revision,
                        &tool.definition,
                        owner,
                        &tool_name,
                        &config,
                        &readable,
                        &revealable,
                        &deployment.registered_tool_middlewares.values().cloned().collect::<Vec<_>>(),
                        &configuration.universal,
                        environment_binding,
                        None,
                        configuration.compatibility_mode,
                    );
                    if !compiled.errors.is_empty() {
                        return Err(ToolDiscoveryError::InconsistentSnapshot {
                            details: format!(
                                "middleware for dynamic tool '{tool_name}' is incompatible: {}",
                                compiled
                                    .errors
                                    .iter()
                                    .map(|diagnostic| diagnostic.message.as_str())
                                    .collect::<Vec<_>>()
                                    .join("; ")
                            ),
                        });
                    }
                    if let Some(chain) = compiled.chain {
                        tool.definition = chain.effective_definition;
                    }
                }
                tools.push(Arc::new(tool));
            }
        }
    }
    Ok(tools)
}

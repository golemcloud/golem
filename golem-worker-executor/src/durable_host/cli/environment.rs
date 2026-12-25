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

use crate::durable_host::authorization::targets::{agent_owner, env_target};
use crate::durable_host::concurrent::{
    CallReplayOutcome, DurableCallSession, NotCancellable, ResolvedCall, SharedDurableContext,
};
use crate::durable_host::{DurabilityHost, DurableWorkerCtx};
use crate::model::AgentConfig;
use crate::services::HasWorker;
use crate::services::oplog::OplogOps;
use crate::worker::merge_agent_env_with_default_env;
use crate::workerctx::WorkerCtx;
use golem_common::model::card::PermissionTarget;
use golem_common::model::oplog::host_functions::WasiCliEnvironmentGetEnvironment;
use golem_common::model::oplog::{
    DurableFunctionType, HostPayloadPair, HostRequest, HostRequestCliEnvironmentGetEnvironment,
    HostResponseCliEnvironmentGetEnvironment, OplogEntry, OplogIndex,
};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use wasmtime_wasi::cli::WasiCliView as _;
use wasmtime_wasi::p2::bindings::cli::environment::Host;

type FilteredEnvironment = (Vec<(String, String)>, Vec<(PermissionTarget, bool)>);

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    /// Builds the deterministic enriched worker environment: the worker metadata env merged with
    /// the agent type's default env, plus the Golem-provided variables (`GOLEM_AGENT_ID`,
    /// `GOLEM_AGENT_KEY`, `GOLEM_AGENT_TYPE`, ...). Shared by the P2 and P3
    /// `cli::environment` host implementations. This only reconstructs the existing worker
    /// environment; the filtered guest-visible result is recorded separately by the host call.
    fn build_unfiltered_environment(&self) -> wasmtime::Result<Vec<(String, String)>> {
        let default_agent_env = match self.owner_context() {
            golem_common::model::agent::ResolvedOwnerContext::Agent(_) => self
                .agent_type_provision_config()
                .map(|c| c.env.clone())
                .unwrap_or_default(),
            golem_common::model::agent::ResolvedOwnerContext::StandaloneTool(pin) => pin
                .activation
                .registered_tool
                .configuration
                .provision
                .env
                .clone(),
            golem_common::model::agent::ResolvedOwnerContext::OplogProcessor => self
                .require_owner_component_metadata()?
                .metadata
                .component_provision_config()
                .env
                .clone(),
        };

        let worker_metadata = self.public_state.worker().get_initial_worker_metadata();
        let mut env =
            merge_agent_env_with_default_env(Some(worker_metadata.env), default_agent_env);

        AgentConfig::enrich_env(
            &mut env,
            &self.owned_agent_id.agent_id,
            worker_metadata.canonical_key.as_deref(),
            &worker_metadata.agent_type_name,
            self.owner_component_metadata()
                .map(|component| component.revision),
        );

        Ok(env)
    }

    /// The guest-visible environment: the owner's environment and the Golem variables, filtered
    /// by the `env:read` authority, and then the env overlay of the entity invocation that runs
    /// in this Store. The overlay comes from the invocation's starter, not from the owner, so it
    /// is not filtered; it never replaces a Golem variable. The primary Store has no overlay.
    /// Last, a tool gets the variables that name its private directories, whatever the owner's
    /// environment and its `env:read` authority hold.
    fn build_filtered_environment(&self) -> wasmtime::Result<FilteredEnvironment> {
        if matches!(
            self.owner_context(),
            golem_common::model::agent::ResolvedOwnerContext::StandaloneTool(_)
        ) {
            // A standalone declaration has no hosting agent environment to borrow. Its
            // environment is the provisioning pinned when the invocation was accepted.
            let mut environment = self.build_unfiltered_environment()?;
            self.apply_entity_environment(&mut environment);
            return Ok((environment, Vec::new()));
        }
        let owner = agent_owner(self)?;
        let environment = self
            .build_unfiltered_environment()?
            .into_iter()
            .filter_map(|(name, value)| {
                let target = env_target(owner.clone(), &name).ok()?;
                Some((name, value, target))
            })
            .collect::<Vec<_>>();
        let decisions = environment
            .iter()
            .map(|(_, _, target)| {
                let allowed = self.operator_authorizes_current_invocation()
                    || self
                        .state
                        .authority()
                        .effective_surface()
                        .authorize(target)
                        .unwrap_or(false);
                (target.clone(), allowed)
            })
            .collect::<Vec<_>>();
        let mut filtered = environment
            .into_iter()
            .zip(&decisions)
            .filter_map(|((name, value, _), (_, allowed))| allowed.then_some((name, value)))
            .collect();
        self.apply_entity_environment(&mut filtered);
        Ok((filtered, decisions))
    }

    fn apply_entity_environment(&self, environment: &mut Vec<(String, String)>) {
        if let Some(scope) = self.entity_invocation_scope() {
            AgentConfig::apply_env_overlay(environment, scope.env_overlay());
        }
        if let Some(view) = self.filesystem_generation_handle.tool_view() {
            let variables = view.environment();
            environment.retain(|(name, _)| variables.iter().all(|(own, _)| own != name));
            environment.extend(variables.map(|(name, value)| (name.to_string(), value)));
        }
    }

    fn load_recorded_environment_request(
        &self,
        start_index: OplogIndex,
    ) -> impl Future<Output = Result<HostRequestCliEnvironmentGetEnvironment, WorkerExecutorError>>
    + Send
    + 'static
    + use<Ctx> {
        let oplog = self.state.oplog.clone();
        async move {
            let entry = oplog.read(start_index).await?;
            let request = match entry {
                OplogEntry::Start {
                    function_name,
                    request: Some(request),
                    ..
                } if function_name == WasiCliEnvironmentGetEnvironment::HOST_FUNCTION_NAME => {
                    request
                }
                other => {
                    return Err(WorkerExecutorError::unexpected_oplog_entry(
                        start_index,
                        format!("{other:?}"),
                        "cli::environment.get-environment Start with a request",
                    ));
                }
            };
            let request: HostRequest = oplog.download_payload(request).await.map_err(|error| {
                WorkerExecutorError::runtime(format!(
                    "failed to load durable environment request: {error}"
                ))
            })?;
            request.try_into().map_err(|error| {
                WorkerExecutorError::unexpected_oplog_entry(
                    start_index,
                    "cli::environment.get-environment request payload",
                    error,
                )
            })
        }
    }

    pub(crate) async fn get_durable_environment(
        &mut self,
    ) -> wasmtime::Result<Vec<(String, String)>> {
        let (begun, captured) = DurableCallSession::<
            WasiCliEnvironmentGetEnvironment,
            NotCancellable,
        >::begin_with_agent_authority_capture(
            self,
            DurableFunctionType::ReadLocal,
            |ctx| ctx.build_filtered_environment(),
        )
        .await?;
        let (mut call, live_environment) = match begun.resolve(self).await? {
            ResolvedCall::Live(begun) => {
                let (environment, decisions) = match captured {
                    Some(captured) => captured?,
                    None => self.build_filtered_environment()?,
                };
                for (target, allowed) in decisions {
                    crate::durable_host::record_permission_decisions(
                        std::slice::from_ref(&target),
                        allowed,
                    );
                }
                // The request carries the admitted view so an incomplete call can finish after
                // recovery without rebuilding the environment or consulting current authority.
                let call = begun
                    .start_live(
                        self,
                        HostRequestCliEnvironmentGetEnvironment {
                            environment: environment.clone(),
                        },
                    )
                    .await?;
                (call, Some(environment))
            }
            ResolvedCall::Replay(call) => (call, None),
        };
        if !call.is_live() {
            match call.replay(self).await? {
                CallReplayOutcome::Replayed(response) => return Ok(response.environment),
                CallReplayOutcome::Incomplete(live) => call = live,
            }
        }

        let environment = match live_environment {
            Some(environment) => environment,
            None => {
                self.load_recorded_environment_request(call.start_index())
                    .await?
                    .environment
            }
        };
        Ok(call
            .complete(
                self,
                HostResponseCliEnvironmentGetEnvironment { environment },
            )
            .await?
            .environment)
    }
}

impl<Ctx: WorkerCtx> SharedDurableContext<Ctx> {
    pub(crate) async fn get_durable_environment(
        &mut self,
    ) -> anyhow::Result<Vec<(String, String)>> {
        let mut admitted = None;
        let mut call = DurableCallSession::<WasiCliEnvironmentGetEnvironment, NotCancellable>::start_context_with_agent_authority_capture(
            self, |ctx| ctx.durable_ctx_mut(), DurableFunctionType::ReadLocal,
            |ctx| ctx.build_filtered_environment(),
            async |start, captured| {
                let environment = if start.is_live {
                    let (environment, decisions) = captured.expect("live environment authority capture")
                        .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
                    for (target, allowed) in decisions {
                        crate::durable_host::record_permission_decisions(std::slice::from_ref(&target), allowed);
                    }
                    admitted = Some(environment.clone());
                    environment
                } else { Vec::new() };
                Ok(HostRequestCliEnvironmentGetEnvironment { environment })
            },
        ).await?;
        if !call.is_live() {
            match call.replay_context(self).await? {
                CallReplayOutcome::Replayed(response) => return Ok(response.environment),
                CallReplayOutcome::Incomplete(live) => call = live,
            }
        }
        let environment = match admitted {
            Some(environment) => environment,
            None => {
                self.with_ctx(|ctx| ctx.load_recorded_environment_request(call.start_index()))
                    .await?
                    .environment
            }
        };
        Ok(call
            .complete(
                self,
                HostResponseCliEnvironmentGetEnvironment { environment },
            )
            .await?
            .environment)
    }
}

impl<Ctx: WorkerCtx> Host for DurableWorkerCtx<Ctx> {
    async fn get_environment(&mut self) -> wasmtime::Result<Vec<(String, String)>> {
        self.get_durable_environment().await
    }

    async fn get_arguments(&mut self) -> wasmtime::Result<Vec<String>> {
        // NOTE: No need to persist the results of this function as the result values are persisted as part of the initial Create oplog entry
        self.observe_function_call("cli::environment", "get_arguments");
        let mut view = self.as_wasi_view();
        Host::get_arguments(&mut view.cli()).await
    }

    async fn initial_cwd(&mut self) -> wasmtime::Result<Option<String>> {
        // NOTE: No need to persist the results of this function as the result values are persisted as part of the initial Create oplog entry
        self.observe_function_call("cli::environment", "initial_cwd");
        let mut view = self.as_wasi_view();
        Host::initial_cwd(&mut view.cli()).await
    }
}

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
use crate::durable_host::attribution::with_import_access;
use crate::durable_host::concurrent::AccessClaimOptions;
use crate::durable_host::concurrent::CallReplayOutcome;
use crate::durable_host::concurrent::Cancellable;
use crate::durable_host::concurrent::DeferredCallReplayOutcome;
use crate::durable_host::concurrent::DurableCallSession;
use crate::durable_host::concurrent::NotCancellable;
use crate::durable_host::concurrent::access_invocation_id;
use crate::durable_host::concurrent::drain_dropped_call_events_access;
use crate::durable_host::concurrent::reserve_invocation_id_before_await;
use crate::durable_host::suspendable_wait::ParkOutcome;
use crate::durable_host::suspendable_wait::WaitBound;
use crate::durable_host::suspendable_wait::ephemeral_sleep_too_long_error;
use crate::durable_host::suspendable_wait::wait_for_ready;
use crate::preview2::golem_api_1_x;
use crate::preview2::golem_api_1_x::host::HostGetPromiseResult;
use crate::preview2::golem_api_1_x::host::HostGetPromiseResultWithStore;
use crate::preview2::golem_api_1_x::host::HostWithStore;
use crate::services::HasWorker;
use crate::services::promise::PromiseHandle;
use crate::services::promise::PromiseService;
use crate::workerctx::WorkerCtx;
use anyhow::anyhow;
use async_trait::async_trait;
use golem_common::model::PromiseId;
use golem_common::model::agent::AgentMode;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::DurableFunctionType;
use golem_common::model::oplog::HostRequestGolemApiPromiseId;
use golem_common::model::oplog::HostRequestNoInput;
use golem_common::model::oplog::HostResponseGolemApiPromiseCompletion;
use golem_common::model::oplog::HostResponseGolemApiPromiseId;
use golem_common::model::oplog::HostResponseGolemApiPromiseResult;
use golem_common::model::oplog::host_functions::GolemApiCompletePromise;
use golem_common::model::oplog::host_functions::GolemApiCreatePromise;
use golem_common::model::oplog::host_functions::GolemApiGetPromiseResult;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::sync::Arc;
use tokio::sync::OnceCell;
use wasmtime::component::Accessor;
use wasmtime::component::HasSelf;
use wasmtime::component::Resource;

impl<U: Send + 'static, Ctx: WorkerCtx> HostWithStore<U> for HasSelf<DurableWorkerCtx<Ctx>> {
    async fn resolve_component_id(
        accessor: &Accessor<U, Self>,
        component_slug: String,
    ) -> anyhow::Result<Option<golem_api_1_x::host::ComponentId>> {
        super::resolve_component_id_access(accessor, component_slug).await
    }

    async fn oplog_commit(accessor: &Accessor<U, Self>, replicas: u8) -> anyhow::Result<()> {
        super::oplog_commit_access(accessor, replicas).await
    }

    async fn get_self_metadata(
        accessor: &Accessor<U, Self>,
    ) -> anyhow::Result<
        Result<golem_api_1_x::host::AgentMetadata, golem_api_1_x::host::AgentOperationError>,
    > {
        super::get_self_metadata_access(accessor).await
    }

    async fn get_agent_metadata(
        accessor: &Accessor<U, Self>,
        agent_id: golem_api_1_x::host::AgentId,
    ) -> anyhow::Result<Option<golem_api_1_x::host::AgentMetadata>> {
        super::get_agent_metadata_access(
            accessor,
            golem_component_host::agent::decode_agent_id(agent_id),
        )
        .await
    }

    async fn update_agent(
        accessor: &Accessor<U, Self>,
        agent_id: golem_api_1_x::host::AgentId,
        target_version: u64,
        mode: golem_api_1_x::host::UpdateMode,
    ) -> anyhow::Result<Result<(), golem_api_1_x::host::AgentOperationError>> {
        // Mode-changing updates are rejected by the target worker-executor's gRPC
        // `update_worker` handler, and that error reaches the caller as a regular update error.
        let mode = match mode {
            golem_api_1_x::host::UpdateMode::Automatic => {
                golem_api_grpc::proto::golem::worker::UpdateMode::Automatic
            }
            golem_api_1_x::host::UpdateMode::SnapshotBased => {
                golem_api_grpc::proto::golem::worker::UpdateMode::Manual
            }
        };
        let target_revision = target_version.try_into().map_err(|e: String| anyhow!(e))?;
        super::update_agent_access(
            accessor,
            golem_component_host::agent::decode_agent_id(agent_id),
            target_revision,
            mode,
        )
        .await
    }

    async fn fork_agent(
        accessor: &Accessor<U, Self>,
        source_agent_id: golem_api_1_x::host::AgentId,
        oplog_idx_cut_off: golem_api_1_x::host::OplogIndex,
    ) -> anyhow::Result<
        Result<golem_api_1_x::host::AgentId, golem_api_1_x::host::AgentOperationError>,
    > {
        super::fork_agent_access(
            accessor,
            golem_component_host::agent::decode_agent_id(source_agent_id),
            golem_common::model::OplogIndex::from_u64(oplog_idx_cut_off),
        )
        .await
    }

    async fn revert_agent(
        accessor: &Accessor<U, Self>,
        agent_id: golem_api_1_x::host::AgentId,
        revert_target: golem_api_1_x::host::RevertAgentTarget,
    ) -> anyhow::Result<Result<(), golem_api_1_x::host::AgentOperationError>> {
        super::revert_agent_access(
            accessor,
            golem_component_host::agent::decode_agent_id(agent_id),
            revert_target.into(),
        )
        .await
    }

    async fn fork(
        accessor: &Accessor<U, Self>,
    ) -> anyhow::Result<
        Result<golem_api_1_x::host::ForkResult, golem_api_1_x::host::AgentOperationError>,
    > {
        super::fork_access(accessor).await
    }

    async fn create_promise(
        accessor: &Accessor<U, Self>,
    ) -> anyhow::Result<golem_api_1_x::host::PromiseId> {
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (promise_service, owned_agent_id, fingerprint, captured, activity) =
            with_import_access(accessor, |mut access| {
                let ctx = access.get();
                (
                    ctx.public_state.promise_service.clone(),
                    ctx.owned_agent_id().clone(),
                    ctx.public_state
                        .worker()
                        .get_initial_worker_metadata()
                        .fingerprint,
                    ctx.attribution.capture(),
                    ctx.tail_work_tracker().activity(),
                )
            });
        let (send, receive) = tokio::sync::oneshot::channel();
        accessor.spawn(async move |accessor| {
            captured.run(async move {
                let _activity = activity;
                let result = async {
                    let mut handle = DurableCallSession::<GolemApiCreatePromise, NotCancellable>::start_access_with_options_and_builder(
                        accessor,
                        accessor.getter(),
                        DurableFunctionType::WriteLocal,
                        AccessClaimOptions { invocation_id, ..Default::default() },
                        |context, mut access| {
                            Box::pin(async move {
                                if context.is_live {
                                    let _ = crate::durable_host::call_coordinator::capture_live_agent_authority_initiation(
                                        &mut access, |_| (),
                                    ).await?;
                                }
                                Ok(HostRequestNoInput {})
                            })
                        },
                    ).await?;
                    if !handle.is_live() {
                        match handle.replay_access_deferred(accessor, accessor.getter()).await? {
                            DeferredCallReplayOutcome::Replayed(response, delivery) => return Ok((response, delivery)),
                            DeferredCallReplayOutcome::Incomplete(live) => {
                                handle = live;
                                if let Err(error) = crate::durable_host::call_coordinator::synchronize_live_agent_authority_access(
                                    accessor, accessor.getter(),
                                ).await {
                                    return Err(handle.trap(error));
                                }
                            }
                        }
                    }
                    // The Start index remains the promise identity across incomplete replay.
                    let promise_id = match promise_service.create(&owned_agent_id, fingerprint, handle.start_index()).await {
                        Ok(promise_id) => promise_id,
                        Err(error) => return Err(handle.trap(error)),
                    };
                    Ok(handle.complete_access_deferred(
                        accessor, accessor.getter(), HostResponseGolemApiPromiseId { promise_id },
                    ).await?)
                }.await;
                match send.send(result) {
                    Ok(()) | Err(Ok(_)) => Ok(()),
                    Err(Err(error)) => Err(wasmtime::Error::from_anyhow(error)),
                }
            }).await
        })?;
        let (result, delivery) = receive.await.map_err(|_| {
            WorkerExecutorError::runtime("promise creation continuation ended without a result")
        })??;
        delivery.deliver_at_accessor_terminal(accessor).await?;
        Ok(golem_component_host::agent::encode_promise_id(
            result.promise_id,
        ))
    }

    async fn complete_promise(
        accessor: &Accessor<U, Self>,
        promise_id: golem_api_1_x::host::PromiseId,
        data: Vec<u8>,
    ) -> anyhow::Result<bool> {
        let promise_id: PromiseId = golem_component_host::agent::decode_promise_id(promise_id);
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (promise_service, worker_proxy, shard_service, environment_id, captured, activity) =
            with_import_access(accessor, |mut access| {
                let ctx = access.get();
                (
                    ctx.public_state.promise_service.clone(),
                    ctx.state.worker_proxy.clone(),
                    ctx.state.shard_service.clone(),
                    ctx.owned_agent_id().environment_id,
                    ctx.attribution.capture(),
                    ctx.tail_work_tracker().activity(),
                )
            });
        let (send, receive) = tokio::sync::oneshot::channel();
        accessor.spawn(async move |accessor| {
            captured.run(async move {
                let _activity = activity;
                let result = async {
                    let initial_is_local_worker = if with_import_access(accessor, |mut access| access.get().state.is_live()) {
                        Some(match shard_service.check_worker(&promise_id.agent_id) {
                            Ok(()) => true,
                            Err(WorkerExecutorError::InvalidShardId { .. }) => false,
                            Err(error) => return Err(error.into()),
                        })
                    } else {
                        None
                    };
                    let request = HostRequestGolemApiPromiseId { promise_id: promise_id.clone() };
                    let options = AccessClaimOptions { invocation_id, ..Default::default() };
                    let mut handle = if initial_is_local_worker == Some(false) {
                        DurableCallSession::<GolemApiCompletePromise, NotCancellable>::start_access_with_agent_authority_and_indexed_request(
                            accessor,
                            accessor.getter(),
                            DurableFunctionType::WriteLocal,
                            options,
                            move |_, _| Ok((request, None)),
                        ).await?
                    } else {
                        DurableCallSession::<GolemApiCompletePromise, NotCancellable>::start_access_with_options(
                            accessor,
                            accessor.getter(),
                            DurableFunctionType::WriteLocal,
                            options,
                            request,
                        ).await?
                    };
                    if !handle.is_live() {
                        match handle.replay_access_deferred(accessor, accessor.getter()).await? {
                            DeferredCallReplayOutcome::Replayed(response, delivery) => return Ok((response.completed, delivery)),
                            DeferredCallReplayOutcome::Incomplete(live) => handle = live,
                        }
                    }

                    // Incomplete replay resolves the current owner; completed replay does no lookup.
                    let is_local_worker = match initial_is_local_worker {
                        Some(local) => local,
                        None => match shard_service.check_worker(&promise_id.agent_id) {
                            Ok(()) => true,
                            Err(WorkerExecutorError::InvalidShardId { .. }) => false,
                            Err(error) => return Err(handle.trap(error)),
                        },
                    };
                    let completed = if is_local_worker {
                        match promise_service.complete(environment_id, promise_id, data).await {
                            Ok(completed) => completed,
                            Err(error) => return Err(handle.trap(error)),
                        }
                    } else {
                        let newly_captured_auth_ctx = if initial_is_local_worker == Some(false) {
                            None
                        } else {
                            match crate::durable_host::call_coordinator::capture_live_agent_authority_access(
                                accessor, accessor.getter(), |ctx| ctx.agent_auth_ctx(),
                            ).await {
                                Ok(Some(auth_ctx)) => Some(auth_ctx),
                                Ok(None) => return Err(handle.trap(WorkerExecutorError::runtime(
                                    "remote promise completion did not switch to live execution",
                                ))),
                                Err(error) => return Err(handle.trap(error)),
                            }
                        };
                        let auth_ctx = newly_captured_auth_ctx.as_ref().unwrap_or_else(|| handle.agent_auth_ctx());
                        match worker_proxy.complete_promise(environment_id, promise_id, data, auth_ctx).await {
                            Ok(completed) => completed,
                            Err(error) => return Err(handle.trap(error)),
                        }
                    };
                    let (_, delivery) = handle.complete_access_deferred(
                        accessor, accessor.getter(), HostResponseGolemApiPromiseCompletion { completed },
                    ).await?;
                    Ok((completed, delivery))
                }.await;
                match send.send(result) {
                    Ok(()) | Err(Ok(_)) => Ok(()),
                    Err(Err(error)) => Err(wasmtime::Error::from_anyhow(error)),
                }
            }).await
        })?;
        let (completed, delivery) = receive.await.map_err(|_| {
            WorkerExecutorError::runtime("promise completion continuation ended without a result")
        })??;
        delivery.deliver_at_accessor_terminal(accessor).await?;
        Ok(completed)
    }
}

impl<Ctx: WorkerCtx> HostGetPromiseResult for DurableWorkerCtx<Ctx> {
    async fn drop(&mut self, resource: Resource<GetPromiseResultEntry>) -> anyhow::Result<()> {
        self.observe_function_call("golem::api::promise-result", "drop");
        let _ = self.table().delete(resource)?;

        self.state.promise_service.cleanup().await;

        Ok(())
    }
}

impl<U: Send + 'static, Ctx: WorkerCtx> HostGetPromiseResultWithStore<U>
    for HasSelf<DurableWorkerCtx<Ctx>>
{
    async fn get(
        accessor: &Accessor<U, Self>,
        resource: Resource<GetPromiseResultEntry>,
    ) -> anyhow::Result<Vec<u8>> {
        reserve_invocation_id_before_await(accessor, accessor.getter())?;
        let resource_rep = resource.rep();
        let (entry, self_agent_id, self_fingerprint) = accessor.with(|mut access| {
            let ctx = access.get();
            let entry = ctx
                .table()
                .get(&Resource::<GetPromiseResultEntry>::new_borrow(resource_rep))?
                .clone();
            let fingerprint = ctx
                .public_state
                .worker()
                .get_initial_worker_metadata()
                .fingerprint;
            Ok::<_, anyhow::Error>((entry, *ctx.agent_id(), fingerprint))
        })?;

        drain_dropped_call_events_access(accessor, accessor.getter())
            .await
            .map_err(anyhow::Error::from)?;

        let mut handle = DurableCallSession::<GolemApiGetPromiseResult, Cancellable>::start_access(
            accessor,
            accessor.getter(),
            HostRequestNoInput {},
            DurableFunctionType::ReadRemote,
        )
        .await
        .map_err(anyhow::Error::from)?;

        if !handle.is_live() {
            match handle
                .replay_access(accessor, accessor.getter())
                .await
                .map_err(anyhow::Error::from)?
            {
                CallReplayOutcome::Replayed(response) => {
                    return response.result.ok_or_else(|| {
                        anyhow::anyhow!("Promise result was not completed in the oplog")
                    });
                }
                CallReplayOutcome::Incomplete(live) => handle = live,
            }
        }

        // Only the incarnation that originally created the promise is woken up when it is
        // completed.
        if entry.promise_id.agent_id != self_agent_id
            || entry.promise_id.fingerprint != self_fingerprint
        {
            return Err(handle.trap(anyhow!(
                "Tried awaiting a promise not created by the current agent"
            )));
        }

        let promise_handle = match entry.get_handle().await {
            Ok(handle) => handle,
            Err(err) => {
                return Err(handle.trap(err.clone()));
            }
        };
        let (coordinated_wait, mode, max_sleep, interrupt) = accessor
            .with(|mut access| {
                let ctx = access.get();
                let interrupt = ctx.create_interrupt_signal();
                let coordinated_wait = if ctx.agent_mode() == AgentMode::Durable
                    && !ctx.state.durability_is_suppressed()
                {
                    Some(
                        accessor
                            .runtime_activity()
                            .and_then(|activity| {
                                ctx.runtime_suspension
                                    .as_ref()
                                    .and_then(|runtime| runtime.promise(activity))
                            })
                            .ok_or_else(|| anyhow!("promise runtime activity is not registered"))?,
                    )
                } else {
                    None
                };
                Ok::<_, anyhow::Error>((
                    coordinated_wait,
                    ctx.agent_mode(),
                    ctx.state.config.suspend.ephemeral_max_sleep,
                    interrupt,
                ))
            })
            .map_err(|err| handle.trap(err))?;
        let outcome = if let Some(wait) = coordinated_wait {
            match wait
                .wait(
                    {
                        let promise_handle = promise_handle.clone();
                        async move { promise_handle.await_ready().await }
                    },
                    interrupt,
                )
                .await
            {
                Ok(()) => ParkOutcome::Ready,
                Err(kind) => ParkOutcome::Interrupted(kind),
            }
        } else {
            wait_for_ready(
                mode,
                max_sleep,
                WaitBound::Promise(promise_handle),
                interrupt,
                promise_handle.await_ready(),
            )
            .await
        };

        match outcome {
            ParkOutcome::Ready => {}
            ParkOutcome::Interrupted(kind) => {
                // An interrupt is non-error control flow: abandon the durable call without a
                // trap context so the error classifies as `TrapType::Interrupt`.
                handle.abandon_for_trap();
                return Err(anyhow::Error::from(kind));
            }
            ParkOutcome::EphemeralTooLong {
                requested_nanos,
                max_nanos,
            } => {
                return Err(handle.trap(ephemeral_sleep_too_long_error(requested_nanos, max_nanos)));
            }
        }

        let result = match promise_handle.get().await {
            Some(result) => result,
            None => {
                return Err(handle.trap(WorkerExecutorError::runtime(format!(
                    "Promise {} was ready without a completion payload",
                    entry.promise_id
                ))));
            }
        };

        let response = handle
            .complete_access(
                accessor,
                accessor.getter(),
                HostResponseGolemApiPromiseResult {
                    result: Some(result),
                },
            )
            .await
            .map_err(anyhow::Error::from)?;

        response.result.ok_or_else(|| {
            anyhow::Error::from(WorkerExecutorError::runtime(
                "Promise result was not completed after durable persistence",
            ))
        })
    }
}

#[derive(Clone)]
pub struct GetPromiseResultEntry {
    pub(crate) environment_id: EnvironmentId,
    pub(crate) promise_id: PromiseId,
    promise_service: Arc<dyn PromiseService>,
    handle: Arc<OnceCell<PromiseHandle>>,
}

impl GetPromiseResultEntry {
    /// A promise of an agent in `environment_id`, the environment of the agent that polls it.
    pub fn new(
        environment_id: EnvironmentId,
        promise_id: PromiseId,
        promise_service: Arc<dyn PromiseService>,
    ) -> Self {
        Self {
            environment_id,
            promise_id,
            promise_service,
            handle: Arc::new(OnceCell::new()),
        }
    }

    /// Resolves the backing promise handle, memoizing only success.
    ///
    /// A failed `poll` is deliberately not cached. Polling reads the key-value storage, so a
    /// transient storage failure would otherwise poison this pollable for the rest of the
    /// resource's lifetime; every call retries until a handle is resolved.
    pub async fn get_handle(&self) -> Result<&PromiseHandle, WorkerExecutorError> {
        self.handle
            .get_or_try_init(|| {
                self.promise_service
                    .poll(self.environment_id, self.promise_id.clone())
            })
            .await
    }

    /// Returns true if the underlying promise handle is ready, OR if constructing the
    /// handle failed (so that the pollable resolves immediately and the error is
    /// surfaced on the next `get` call, which retries the poll).
    pub async fn is_ready(&self) -> bool {
        match self.get_handle().await {
            Ok(handle) => handle.is_ready().await,
            Err(_) => true,
        }
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl wasmtime_wasi::p2::Pollable for GetPromiseResultEntry {
    async fn ready(&mut self) {
        // A failed poll is treated as immediately ready so that the pollable
        // resolves and the subsequent `get` surfaces the error to the agent.
        if let Ok(handle) = self.get_handle().await {
            handle.await_ready().await;
        }
    }
}

#[cfg(test)]
mod tests;

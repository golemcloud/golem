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
use golem_common::base_model::{InvocationAncestors, ParentInvocation};
use golem_common::model::caller::Caller;

impl<Ctx: WorkerCtx> Clone for DirectWorkerInvocationRpc<Ctx> {
    fn clone(&self) -> Self {
        Self {
            remote_rpc: self.remote_rpc.clone(),
            direct_invocation_auth: self.direct_invocation_auth.clone(),
            active_agents: self.active_agents.clone(),
            engine: self.engine.clone(),
            linker: self.linker.clone(),
            runtime: self.runtime.clone(),
            card_service: self.card_service.clone(),
            component_service: self.component_service.clone(),
            shard_manager_service: self.shard_manager_service.clone(),
            quota_service: self.quota_service.clone(),
            worker_fork: self.worker_fork.clone(),
            worker_service: self.worker_service.clone(),
            worker_enumeration_service: self.worker_enumeration_service.clone(),
            running_worker_enumeration_service: self.running_worker_enumeration_service.clone(),
            promise_service: self.promise_service.clone(),
            golem_config: self.golem_config.clone(),
            shard_service: self.shard_service.clone(),
            key_value_service: self.key_value_service.clone(),
            blob_store_service: self.blob_store_service.clone(),
            rdbms_service: self.rdbms_service.clone(),
            oplog_service: self.oplog_service.clone(),
            scheduler_service: self.scheduler_service.clone(),
            worker_activator: self.worker_activator.clone(),
            events: self.events.clone(),
            file_loader: self.file_loader.clone(),
            oplog_processor_plugin: self.oplog_processor_plugin.clone(),
            resource_limits: self.resource_limits.clone(),
            shutdown_token: self.shutdown_token.clone(),
            environment_state_service: self.environment_state_service.clone(),
            agent_filesystem_snapshots: self.agent_filesystem_snapshots.clone(),
            native_tool_catalog: self.native_tool_catalog.clone(),
            agent_types_service: self.agent_types_service.clone(),
            agent_webhooks_service: self.agent_webhooks_service.clone(),
            external_durable_streams: self.external_durable_streams.clone(),
            http_connection_pool: self.http_connection_pool.clone(),
            websocket_connection_pool: self.websocket_connection_pool.clone(),
            mcp_transport: self.mcp_transport.clone(),
            extra_deps: self.extra_deps.clone(),
            leak_sentinel: self.leak_sentinel.clone(),
        }
    }
}

#[allow(clippy::too_many_arguments)]
impl<Ctx: WorkerCtx> DirectWorkerInvocationRpc<Ctx> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        remote_rpc: Arc<RemoteInvocationRpc>,
        direct_invocation_auth: Arc<dyn DirectInvocationAuthService>,
        active_agents: Arc<active_agents::ActiveAgents<Ctx>>,
        engine: Arc<wasmtime::Engine>,
        linker: Arc<wasmtime::component::Linker<Ctx>>,
        runtime: Handle,
        card_service: Arc<dyn card::CardService>,
        component_service: Arc<dyn component::ComponentService>,
        worker_fork: Arc<dyn worker_fork::WorkerForkService>,
        worker_service: Arc<dyn worker::WorkerService>,
        worker_enumeration_service: Arc<dyn worker_enumeration::WorkerEnumerationService>,
        running_worker_enumeration_service: Arc<
            dyn worker_enumeration::RunningWorkerEnumerationService,
        >,
        promise_service: Arc<dyn promise::PromiseService>,
        golem_config: Arc<golem_config::GolemConfig>,
        shard_service: Arc<dyn ShardService>,
        shard_manager_service: Arc<dyn shard_manager::ShardManagerService>,
        quota_service: Arc<dyn crate::services::quota::QuotaService>,
        key_value_service: Arc<dyn key_value::KeyValueService>,
        blob_store_service: Arc<dyn blob_store::BlobStoreService>,
        rdbms_service: Arc<dyn rdbms::RdbmsService>,
        oplog_service: Arc<dyn oplog::OplogService>,
        scheduler_service: Arc<dyn scheduler::SchedulerService>,
        worker_activator: Arc<dyn worker_activator::WorkerActivator<Ctx>>,
        events: Arc<Events>,
        file_loader: Arc<FileLoader>,
        oplog_processor_plugin: Arc<dyn OplogProcessorPlugin>,
        resource_limits: Arc<dyn ResourceLimits>,
        shutdown_token: tokio_util::sync::CancellationToken,
        environment_state_service: Arc<dyn EnvironmentStateService>,
        agent_filesystem_snapshots: Arc<AgentFilesystemSnapshots>,
        native_tool_catalog: Arc<crate::native_tool::NativeToolCatalog<Ctx>>,
        agent_types_service: Arc<dyn agent_types::AgentTypesService>,
        agent_webhooks_service: Arc<AgentWebhooksService>,
        external_durable_streams: Arc<dyn ExternalDurableStreamService>,
        http_connection_pool: Option<HttpConnectionPool>,
        websocket_connection_pool: WebSocketConnectionPool,
        mcp_transport: Arc<crate::services::mcp::McpTransport>,
        extra_deps: Ctx::ExtraDeps,
        leak_sentinel: Arc<()>,
    ) -> Self {
        Self {
            remote_rpc,
            direct_invocation_auth,
            active_agents,
            engine,
            linker,
            runtime,
            card_service,
            component_service,
            shard_manager_service,
            quota_service,
            worker_fork,
            worker_service,
            worker_enumeration_service,
            running_worker_enumeration_service,
            promise_service,
            golem_config,
            shard_service,
            key_value_service,
            blob_store_service,
            rdbms_service,
            oplog_service,
            scheduler_service,
            worker_activator,
            events,
            file_loader,
            oplog_processor_plugin,
            resource_limits,
            shutdown_token,
            environment_state_service,
            agent_filesystem_snapshots,
            native_tool_catalog,
            agent_types_service,
            agent_webhooks_service,
            external_durable_streams,
            http_connection_pool,
            websocket_connection_pool,
            mcp_transport,
            extra_deps,
            leak_sentinel,
        }
    }
    /// Authorizes a local call to `target` against the component and agent type of the agent's
    /// Create entry, or, when the agent does not exist yet, of the owner the call creates. A call
    /// that neither finds nor creates the agent fails with not found only after it is authorized.
    pub async fn authorize(
        &self,
        caller_account_id: AccountId,
        target: &ResolvedTarget,
        verb: AgentVerb,
        resource: AgentResourcePattern,
        auth_ctx: &AuthCtx,
    ) -> Result<EnvironmentOwnerAccountId, RpcError> {
        let owned_agent_id = &target.owned_agent_id;
        // Every denial carries the same text, so it tells an unauthorized caller nothing about
        // whether the agent exists or which agent types are deployed.
        let denied = || RpcError::Denied {
            details: format!("Not allowed to {verb:?} agent {}", owned_agent_id.agent_id),
        };
        let existing = match self.active_agents().try_get(owned_agent_id).await {
            Some(worker) => Some(worker.get_initial_worker_metadata()),
            None => self
                .worker_service()
                .get(owned_agent_id)
                .await?
                .map(|metadata| metadata.initial_worker_metadata),
        };
        let absent = existing.is_none() && target.new_owner.is_none();
        let standalone = existing
            .as_ref()
            .and_then(|metadata| metadata.standalone_tool.as_deref())
            .or_else(|| {
                target
                    .new_owner
                    .as_ref()
                    .and_then(|owner| owner.standalone_tool.as_deref())
            });
        if let Some(invocation) = standalone {
            // Declaration view and invocation admission confer no management authority over
            // an accepted invocation. Starter access is checked by the invocation handle.
            if !auth_ctx.is_system() {
                return Err(denied());
            }
            return Ok(EnvironmentOwnerAccountId(invocation.consumer.account_id));
        }
        let (component_id, agent_type) = match (existing, &target.new_owner) {
            (Some(metadata), _) => (metadata.component_id, metadata.agent_type_name),
            (None, Some(owner)) => (
                owner.component_id,
                owner
                    .constructor
                    .as_ref()
                    .map(|constructor| constructor.agent_type.clone()),
            ),
            // An absent agent is authorized against the deployed type its ID's tag names, so a
            // caller without permission cannot learn whether the agent exists.
            (None, None) => {
                let registered = match owned_agent_id.agent_id.type_id() {
                    Some(type_id) => {
                        self.agent_types_service
                            .get_by_type_id(owned_agent_id.environment_id, type_id)
                            .await?
                    }
                    None => None,
                };
                let registered = registered.ok_or_else(denied)?;
                (
                    Some(registered.implemented_by.component_id),
                    Some(registered.agent_type.type_name),
                )
            }
        };
        let owner_account_id = self
            .direct_invocation_auth
            .check(
                caller_account_id,
                owned_agent_id,
                component_id.ok_or_else(denied)?,
                agent_type,
                verb,
                resource,
                auth_ctx,
            )
            .await
            .map_err(|error| match error {
                RpcError::Denied { .. } => denied(),
                other => other,
            })?;
        if absent {
            return Err(WorkerExecutorError::worker_not_found(owned_agent_id.agent_id()).into());
        }
        Ok(owner_account_id)
    }

    async fn validate_method_invocation(
        &self,
        target: &ResolvedTarget,
        method_name: &str,
        method_parameters: &SchemaValue,
        freshness_disposition: InvocationFreshnessDisposition,
    ) -> Result<bool, RpcError> {
        let owned_agent_id = &target.owned_agent_id;
        let mut existing_metadata = None;
        let component_revision = method_validation_revision(freshness_disposition, || async {
            existing_metadata = Worker::<Ctx>::get_latest_metadata(self, owned_agent_id).await?;
            Ok(existing_metadata
                .as_ref()
                .map(|metadata| metadata.last_known_status.component_revision))
        })
        .await?;
        let component_id = match (&existing_metadata, &target.new_owner) {
            (Some(metadata), _) => metadata.component_id,
            (None, Some(owner)) => owner.component_id,
            (None, None) => {
                return Err(
                    WorkerExecutorError::worker_not_found(owned_agent_id.agent_id()).into(),
                );
            }
        };
        let component = self
            .component_service()
            .get_metadata(
                component_id.ok_or_else(|| RpcError::ProtocolError {
                    details: "agent methods require a component owner".into(),
                })?,
                component_revision,
            )
            .await?;
        let parsed_agent_id = match (&existing_metadata, &target.new_owner) {
            (Some(metadata), _) => Some(
                metadata
                    .parse_agent_id(&component.metadata)
                    .map_err(|details| RpcError::ProtocolError { details })?,
            ),
            (None, Some(owner)) => owner.constructor.clone(),
            (None, None) => None,
        };
        validate_agent_method_invocation(
            &component.metadata,
            parsed_agent_id.as_ref(),
            method_name,
            method_parameters,
        )
        .map_err(Into::into)
    }

    /// Resolves the target of a scalar call and validates the method against it; a method with
    /// live streams fails with `live_streams_details`. With `expected_fingerprint` only that
    /// existing incarnation is accepted, and a missing or different one fails as not found before
    /// the method is validated against its revision; without one, the method is validated against
    /// the latest metadata and the target is created when it does not exist.
    async fn rpc_target_worker(
        &self,
        target: &ResolvedTarget,
        expected_fingerprint: Option<AgentFingerprint>,
        method_name: &str,
        method_parameters: &SchemaValue,
        request_key: &InvocationRequestKey,
        self_env: &[(String, String)],
        config: Vec<AgentConfigEntryDto>,
        self_agent_id: &AgentId,
        self_stack: &InvocationContextStack,
        caller: Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &ParentInvocation,
        freshness_disposition: InvocationFreshnessDisposition,
        live_streams_details: &str,
    ) -> Result<Arc<Worker<Ctx>>, RpcError> {
        let owned_agent_id = &target.owned_agent_id;
        // The exact-existing lookup also refuses a generation that a deletion retires, before
        // its status is read: once the durable state is removed its state actor is gone.
        let pinned = match expected_fingerprint {
            Some(expected_fingerprint) => {
                let worker = Worker::get_exact_existing_suspended_for_response(
                    self,
                    owned_agent_id,
                    Some(expected_fingerprint),
                )
                .await?
                .0;
                worker.ensure_owns_key(target.new_owner.as_ref())?;
                Some(worker)
            }
            None => None,
        };
        let uses_live_streams = match &pinned {
            Some(worker) => {
                let status = worker.get_pinned_status().await?;
                let component = self
                    .component_service()
                    .get_metadata(
                        worker.require_component_id()?,
                        Some(status.component_revision),
                    )
                    .await?;
                let parsed_agent_id = worker
                    .get_initial_worker_metadata()
                    .parse_agent_id(&component.metadata)
                    .map_err(|details| RpcError::ProtocolError { details })?;
                validate_agent_method_invocation(
                    &component.metadata,
                    Some(&parsed_agent_id),
                    method_name,
                    method_parameters,
                )?
            }
            None => {
                self.validate_method_invocation(
                    target,
                    method_name,
                    method_parameters,
                    freshness_disposition,
                )
                .await?
            }
        };
        if uses_live_streams {
            return Err(RpcError::ProtocolError {
                details: live_streams_details.to_string(),
            });
        }
        Worker::<Ctx>::validate_invocation_freshness(
            self,
            owned_agent_id,
            &request_key.owner_key(method_name),
            freshness_disposition,
            target.new_owner.as_ref(),
        )
        .await?;
        match pinned {
            Some(worker) => Ok(worker),
            None => Ok(Worker::get_or_create_suspended_with_freshness(
                self,
                owned_agent_id,
                Some(self_env.to_vec()),
                config,
                None,
                Some(*self_agent_id),
                self_stack,
                caller,
                freshness_disposition,
                target.invocation_intent(
                    Some(request_key.owner_key(method_name)),
                    Some(crate::worker::invocation::native_invocation_start(
                        method_name,
                        method_parameters,
                        false,
                    )?),
                    ancestors,
                    Some(parent_invocation),
                ),
            )
            .await?),
        }
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl<Ctx: WorkerCtx> Rpc for DirectWorkerInvocationRpc<Ctx> {
    async fn admit_external_tool(
        &self,
        request: InvocationStart,
    ) -> Result<InvocationAccepted, RpcError> {
        use crate::grpc::CanStartWorker;
        let golem_common::model::agent::AgentTarget::Id(target) = request.agent_target()? else {
            return Err(RpcError::ProtocolError {
                details: "tool admission requires an owner ID".into(),
            });
        };
        if self.shard_service().check_worker(&target).is_err() {
            return self.remote_rpc.admit_external_tool(request).await;
        }
        let output = crate::grpc::admit_external_tool(self, &request).await?;
        Ok(InvocationAccepted {
            agent_id: output.agent_id.map(Into::into),
            idempotency_key: output.idempotency_key.map(Into::into),
            environment_id: request.environment_id,
            component_revision: output.component_revision.map(|revision| revision.get()),
            callee_fingerprint: output
                .agent_fingerprint
                .map(|fingerprint| fingerprint.0.into()),
            ..Default::default()
        })
    }

    async fn relay_awaited_rpc(
        &self,
        request: golem_api_grpc::proto::golem::worker::AwaitedRpcRelayRequest,
    ) -> Result<
        golem_api_grpc::proto::golem::worker::awaited_rpc_relay_response::Result,
        WorkerExecutorError,
    > {
        let target = super::awaited_rpc::relay_target(&request)?;
        if self.shard_service().check_worker(&target.agent_id).is_err() {
            self.remote_rpc.relay_awaited_rpc(request).await
        } else {
            super::awaited_rpc::relay(self, request).await
        }
    }

    async fn invocation_handle(
        &self,
        invocation_id: &golem_common::model::OwnedInvocationId,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        operation: InvocationHandleOperation,
        auth: &AuthCtx,
        known_contracts: &[[u8; 32]],
    ) -> Result<InvocationHandleSuccess, WorkerExecutorError> {
        if !matches!(auth, AuthCtx::System | AuthCtx::Agent(_)) {
            return Err(WorkerExecutorError::invalid_request(
                "invocation handles require an authenticated internal caller",
            ));
        }
        if operation == InvocationHandleOperation::Unspecified {
            return Err(WorkerExecutorError::invalid_request(
                "missing handle operation",
            ));
        }
        let environment_id = super::invocation_handle_environment(&caller.immediate)?;
        let owner = super::invocation_handle_owner(
            invocation_id,
            environment_id,
            self.environment_state_service().as_ref(),
        )
        .await?;
        let target = OwnedAgentId::new(environment_id, &owner);
        let result = if self.shard_service().check_worker(&target.agent_id).is_err() {
            self.remote_rpc
                .invocation_handle(
                    invocation_id,
                    caller,
                    ancestors,
                    operation,
                    auth,
                    known_contracts,
                )
                .await
        } else {
            self.local_invocation_handle(
                &target,
                invocation_id,
                caller,
                ancestors,
                operation,
                auth,
                known_contracts,
            )
            .await
        };
        result.map_err(|error| super::tool_handle_error(invocation_id, error))
    }

    async fn wake_waiter(
        &self,
        waiter: &crate::services::rpc_waiters::RpcWaiter,
    ) -> Result<(), WorkerExecutorError> {
        if self
            .shard_service()
            .check_worker(&waiter.owned_agent_id.agent_id)
            .is_err()
        {
            self.remote_rpc.wake_waiter(waiter).await
        } else {
            crate::services::rpc_waiters::wake_locally(self, waiter).await
        }
    }

    async fn schedule_invocation(
        &self,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: AgentFingerprint,
        request_key: InvocationRequestKey,
        invocation: AgentInvocation,
        scheduled_at: jiff::Timestamp,
        self_agent_id: &AgentId,
        auth_ctx: &AuthCtx,
    ) -> Result<(), RpcError> {
        if self
            .shard_service()
            .check_worker(&owned_agent_id.agent_id)
            .is_err()
        {
            return self
                .remote_rpc
                .schedule_invocation(
                    owned_agent_id,
                    expected_fingerprint,
                    request_key,
                    invocation,
                    scheduled_at,
                    self_agent_id,
                    auth_ctx,
                )
                .await;
        }
        let AgentInvocation::AgentMethod {
            idempotency_key,
            method_name,
            ..
        } = &invocation
        else {
            return Err(RpcError::ProtocolError {
                details: "guest scheduling requires an agent method invocation".to_string(),
            });
        };
        self.authorize(
            auth_ctx.actor_account_id(),
            &ResolvedTarget::existing(owned_agent_id.clone()),
            AgentVerb::Invoke,
            AgentResourcePattern::Method(AgentMethodName(method_name.clone())),
            auth_ctx,
        )
        .await?;
        let worker = self
            .active_agents()
            .get_existing_with_fingerprint(self, owned_agent_id, Some(expected_fingerprint))
            .await?;
        let final_id = request_key.finalize(
            worker.get_initial_worker_metadata().agent_id,
            expected_fingerprint,
            method_name,
        );
        if *idempotency_key != final_id.id() {
            return Err(RpcError::ProtocolError {
                details: "scheduled invocation identity does not match its prepared request"
                    .to_string(),
            });
        }
        // This caller holds no task-scope bind, so a deletion may already have stopped the
        // cached generation's state actor.
        let status = worker
            .deleted_incarnation_as_not_found(
                Some(expected_fingerprint),
                worker.try_get_last_known_status().await,
            )
            .await;
        worker.failed_deletion_as_retryable(status).await?;
        let scheduled = worker.schedule_invocation(invocation, scheduled_at).await;
        let scheduled = worker
            .deleted_incarnation_as_not_found(Some(expected_fingerprint), scheduled)
            .await;
        worker.failed_deletion_as_retryable(scheduled).await?;
        Ok(())
    }

    async fn create_and_initialize(
        &self,
        target: ResolvedTarget,
        exclusive: bool,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        idempotency_key: IdempotencyKey,
    ) -> Result<Box<dyn RpcDemand>, WorkerExecutorError> {
        let owned_agent_id = &target.owned_agent_id;
        if self
            .shard_service()
            .check_worker(&owned_agent_id.agent_id)
            .is_err()
        {
            return self
                .remote_rpc
                .create_and_initialize(
                    target.clone(),
                    exclusive,
                    self_created_by,
                    self_agent_id,
                    self_env,
                    self_stack,
                    caller,
                    ancestors,
                    parent_invocation,
                    config,
                    auth_ctx,
                    idempotency_key,
                )
                .await;
        }
        let new_owner = target.new_owner.clone().ok_or_else(|| {
            WorkerExecutorError::invalid_request("An explicit create needs a constructor")
        })?;
        self.authorize(
            self_created_by,
            &target,
            AgentVerb::Invoke,
            AgentResourcePattern::Any,
            auth_ctx,
        )
        .await
        .map_err(|error| match error {
            RpcError::Denied { details } => WorkerExecutorError::permission_denied(details),
            other => WorkerExecutorError::runtime(other.to_string()),
        })?;
        let worker = Worker::get_or_create_suspended_with_freshness(
            self,
            owned_agent_id,
            Some(self_env.to_vec()),
            config,
            None,
            Some(*self_agent_id),
            &self_stack,
            caller.clone(),
            InvocationFreshnessDisposition::MayExist,
            CreateIntent::Create {
                owner: new_owner,
                exclusive,
                idempotency_key: Some(idempotency_key),
                ancestors: ancestors.clone(),
                parent_invocation: Some(parent_invocation.clone()),
            },
        )
        .await?;
        let fingerprint = worker.get_initial_worker_metadata().fingerprint;
        worker.await_initialization().await?;
        Ok(Box::new(LoggingDemand::new(
            owned_agent_id.agent_id(),
            fingerprint,
        )))
    }

    async fn create_demand(
        &self,
        target: ResolvedTarget,
        method_name: &str,
        invocation: Option<golem_api_grpc::proto::golem::worker::InvocationStart>,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
    ) -> Result<Box<dyn RpcDemand>, RpcError> {
        let owned_agent_id = &target.owned_agent_id;

        if invocation
            .as_ref()
            .is_some_and(|start| start.method_name.as_deref() != Some(method_name))
        {
            return Err(RpcError::ProtocolError {
                details: "creation context does not match the prepared method".into(),
            });
        }

        if self
            .shard_service()
            .check_worker(&owned_agent_id.agent_id)
            .is_ok()
        {
            debug!(target_agent_id = %owned_agent_id, "Ensuring local target worker exists");

            self.authorize(
                self_created_by,
                &target,
                AgentVerb::Invoke,
                AgentResourcePattern::Method(AgentMethodName(method_name.to_string())),
                auth_ctx,
            )
            .await?;

            if let Some(key) = &idempotency_key {
                Worker::<Ctx>::validate_invocation_freshness(
                    self,
                    owned_agent_id,
                    &InvocationRequestKey::Internal(key.clone()).owner_key(method_name),
                    freshness_disposition,
                    target.new_owner.as_ref(),
                )
                .await?;
            } else if freshness_disposition == InvocationFreshnessDisposition::KnownFresh {
                return Err(RpcError::ProtocolError {
                    details: "KnownFresh requires an idempotency key".to_string(),
                });
            }

            let worker = Worker::get_or_create_suspended_with_freshness(
                self,
                owned_agent_id,
                Some(self_env.to_vec()),
                config,
                None,
                Some(*self_agent_id),
                &self_stack,
                caller.clone(),
                freshness_disposition,
                target.invocation_intent(
                    idempotency_key.as_ref().map(|key| {
                        InvocationRequestKey::Internal(key.clone()).owner_key(method_name)
                    }),
                    invocation,
                    ancestors,
                    Some(parent_invocation),
                ),
            )
            .await?;

            let fingerprint = worker.get_initial_worker_metadata().fingerprint;
            Ok(Box::new(LoggingDemand::new(
                owned_agent_id.agent_id(),
                fingerprint,
            )))
        } else {
            self.remote_rpc
                .create_demand(
                    target.clone(),
                    method_name,
                    invocation,
                    self_created_by,
                    self_agent_id,
                    self_env,
                    self_stack,
                    caller,
                    ancestors,
                    parent_invocation,
                    config,
                    auth_ctx,
                    idempotency_key,
                    freshness_disposition,
                )
                .await
        }
    }

    async fn invoke_and_await(
        &self,
        target: ResolvedTarget,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<AgentFingerprint>,
        method_name: String,
        method_parameters: SchemaValue,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        scope_card: Option<ScopeCard>,
        awaited_rpc_proof: Option<golem_common::model::oplog::AwaitedRpcProof>,
    ) -> Result<SchemaValue, RpcError> {
        let owned_agent_id = &target.owned_agent_id;

        if freshness_disposition == InvocationFreshnessDisposition::KnownFresh
            && idempotency_key.is_none()
        {
            return Err(RpcError::ProtocolError {
                details: "KnownFresh requires an idempotency key".to_string(),
            });
        }

        if self
            .shard_service()
            .check_worker(&owned_agent_id.agent_id)
            .is_ok()
        {
            debug!(target_agent_id = %owned_agent_id, "Local direct agent invoke_and_await");

            self.authorize(
                self_created_by,
                &target,
                AgentVerb::Invoke,
                AgentResourcePattern::Method(AgentMethodName(method_name.clone())),
                auth_ctx,
            )
            .await?;

            let caller = caller.clone();
            let request_key = idempotency_key
                .map(InvocationRequestKey::Internal)
                .unwrap_or_else(|| InvocationRequestKey::external(None, None));
            let worker = self
                .rpc_target_worker(
                    &target,
                    expected_callee_fingerprint,
                    &method_name,
                    &method_parameters,
                    &request_key,
                    self_env,
                    config,
                    self_agent_id,
                    &self_stack,
                    caller.clone(),
                    ancestors,
                    parent_invocation,
                    freshness_disposition,
                    "live streams require the attached streaming RPC",
                )
                .await?;
            let metadata = worker.get_initial_worker_metadata();
            let idempotency_key = request_key
                .finalize(metadata.agent_id, metadata.fingerprint, &method_name)
                .id();

            let invocation = AgentInvocation::AgentMethod {
                idempotency_key,
                method_name,
                allow_streams: false,
                input: method_parameters
                    .try_into()
                    .map_err(|details| RpcError::ProtocolError { details })?,
                ancestors: ancestors.clone(),
                invocation_context: self_stack,
                caller,
                parent_invocation: Some(parent_invocation.clone()),
                scope_card,
                authority: Some(auth_ctx.request_authority()),
            };

            let admission = worker
                .begin_invocation_admission(&invocation, awaited_rpc_proof.as_ref(), None)
                .await;
            let admission = worker
                .deleted_incarnation_as_not_found(expected_callee_fingerprint, admission)
                .await?;
            let output = worker
                .invoke_and_await_pinned(invocation, expected_callee_fingerprint, admission, || {
                    Ok(())
                })
                .await?;

            match output.result {
                AgentInvocationResult::AgentMethod { output } => Ok(output),
                _ => Err(RpcError::RemoteInternalError {
                    details:
                        "Expected a result from agent invoke_and_await but got a non-method result"
                            .to_string(),
                }),
            }
        } else {
            self.remote_rpc
                .invoke_and_await(
                    target.clone(),
                    Some(idempotency_key.unwrap_or(IdempotencyKey::fresh())),
                    freshness_disposition,
                    expected_callee_fingerprint,
                    method_name,
                    method_parameters,
                    self_created_by,
                    self_agent_id,
                    self_env,
                    self_stack,
                    caller,
                    ancestors,
                    parent_invocation,
                    config,
                    auth_ctx,
                    scope_card,
                    awaited_rpc_proof,
                )
                .await
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn invoke_and_await_streaming(
        &self,
        target: ResolvedTarget,
        idempotency_key: IdempotencyKey,
        method_name: String,
        method_parameters: ProtoSchemaValue,
        input_mappings: Vec<DurableStreamMapping>,
        expected_callee_fingerprint: AgentFingerprint,
        attempt_id: uuid::Uuid,
        origin_invocation: StreamInvocationIdentity,
        accepted_inputs: tokio::sync::oneshot::Sender<InvocationAccepted>,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        scope_card: Option<ScopeCard>,
        awaited_rpc_proof: Option<golem_common::model::oplog::AwaitedRpcProof>,
    ) -> Result<DurableRpcInvocationResult, RpcError> {
        let owned_agent_id = &target.owned_agent_id;
        if self
            .shard_service()
            .check_worker(&owned_agent_id.agent_id)
            .is_err()
        {
            return self
                .remote_rpc
                .invoke_and_await_streaming(
                    target.clone(),
                    idempotency_key,
                    method_name,
                    method_parameters,
                    input_mappings,
                    expected_callee_fingerprint,
                    attempt_id,
                    origin_invocation,
                    accepted_inputs,
                    self_created_by,
                    self_agent_id,
                    self_env,
                    self_stack,
                    caller,
                    ancestors,
                    parent_invocation,
                    config,
                    auth_ctx,
                    scope_card,
                    awaited_rpc_proof,
                )
                .await;
        }

        self.authorize(
            self_created_by,
            &target,
            AgentVerb::Invoke,
            AgentResourcePattern::Method(AgentMethodName(method_name.clone())),
            auth_ctx,
        )
        .await?;

        let request_key = InvocationRequestKey::Internal(idempotency_key.clone());
        Worker::<Ctx>::validate_invocation_freshness(
            self,
            owned_agent_id,
            &request_key.owner_key(&method_name),
            InvocationFreshnessDisposition::MayExist,
            None,
        )
        .await?;
        let caller = caller.clone();
        let (worker, _response_lease) = Worker::get_exact_existing_suspended_for_response(
            self,
            owned_agent_id,
            Some(expected_callee_fingerprint),
        )
        .await?;
        worker.ensure_owns_key(target.new_owner.as_ref())?;

        let start = InvocationStart {
            requires_own_record: false,
            awaited_rpc_proof: awaited_rpc_proof
                .clone()
                .map(golem_common::model::oplog::AwaitedRpcProof::into_dispatch_wire),
            target: Some(golem_api_grpc::proto::golem::worker::AgentTarget {
                target: Some(
                    golem_api_grpc::proto::golem::worker::agent_target::Target::Id(
                        owned_agent_id.agent_id().into(),
                    ),
                ),
            }),
            constructor: None,
            component_id: None,
            method_name: Some(method_name.clone()),
            captured_method_input: None,
            allow_streams: true,
            input: Some(method_parameters),
            idempotency_key: Some(idempotency_key.clone().into()),
            request_key: Some(InvocationRequestKey::Internal(idempotency_key.clone()).into()),
            context: Some(golem_api_grpc::proto::golem::worker::InvocationContext {
                parent: Some((*self_agent_id).into()),
                env: HashMap::from_iter(self_env.to_vec()),
                tracing: Some(self_stack.clone().into()),
            }),
            auth_ctx: Some(auth_ctx.clone().into()),
            caller: Some(caller.clone().into()),
            environment_id: Some(owned_agent_id.environment_id.into()),
            config: config.into_iter().map(Into::into).collect(),
            component_owner_account_id: None,
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            schedule_at: None,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(attempt_id.into()),
            expected_callee_fingerprint: Some(expected_callee_fingerprint.0.into()),
            durable_input_mappings: input_mappings,
            origin_invocation: Some(origin_invocation),
            scope_card: scope_card
                .as_ref()
                .map(golem_api_grpc::proto::golem::worker::EncodedScopeCard::try_from)
                .transpose()
                .map_err(|details| RpcError::ProtocolError { details })?,
            external_tool: None,
            ancestors: Some(ancestors.into()),
            parent_invocation: Some(parent_invocation.into()),
        };
        let idempotency_key = InvocationRequestKey::Internal(idempotency_key)
            .finalize(
                owned_agent_id.agent_id(),
                expected_callee_fingerprint,
                &method_name,
            )
            .id();
        let invocation = AgentInvocation::AgentMethod {
            idempotency_key,
            method_name,
            allow_streams: true,
            input: crate::grpc::capture_method_input(&start)?,
            ancestors: ancestors.clone(),
            invocation_context: self_stack,
            caller,
            parent_invocation: Some(parent_invocation.clone()),
            scope_card,
            authority: Some(auth_ctx.request_authority()),
        };
        let origin = crate::grpc::capture_rpc_origin(&start)?;
        let admission = worker
            .begin_invocation_admission(&invocation, awaited_rpc_proof.as_ref(), origin.as_ref())
            .await;
        let admission = worker
            .deleted_incarnation_as_not_found(Some(expected_callee_fingerprint), admission)
            .await?;
        let (acceptance_committed, accepted) = tokio::sync::oneshot::channel();
        let descriptor = crate::grpc::capture_session_acceptance(
            &start,
            self.config()
                .limits
                .live_stream_event_broadcast_capacity
                .get(),
        )?;
        let acceptance = worker
            .accept_queued_method(
                invocation,
                descriptor,
                golem_common::model::durable_stream::AttemptId(attempt_id),
                acceptance_committed,
                Some(admission),
            )
            .await;
        let (_, replayed) = worker
            .deleted_incarnation_as_not_found(Some(expected_callee_fingerprint), acceptance)
            .await?;
        accepted.await.map_err(|_| RpcError::RemoteInternalError {
            details: "durable streaming acceptance was not committed".to_string(),
        })?;
        let (prepared, streams) = worker
            .clone()
            .wait_method_session_ready(idempotency_key)
            .await?;
        let acceptance = crate::worker::DurableStreamingInvocationAcceptance {
            prepared,
            streams,
            replayed,
            joined_origin_observer: false,
        };
        let input_mappings = worker
            .durable_stream_producer()
            .await?
            .materialize_bindings(&acceptance.prepared.stream_mappings)
            .await
            .map_err(|error| RpcError::RemoteInternalError {
                details: error.to_string(),
            })?;
        let _ = accepted_inputs.send(InvocationAccepted {
            agent_id: Some(owned_agent_id.agent_id().into()),
            idempotency_key: Some(idempotency_key.into()),
            component_revision: Some(
                acceptance
                    .prepared
                    .attempt
                    .invocation
                    .target_component_revision
                    .get(),
            ),
            attachment_id: (!acceptance.joined_origin_observer)
                .then(|| acceptance.prepared.attempt.attachment_id.0.into()),
            attempt_id: (!acceptance.joined_origin_observer)
                .then(|| acceptance.prepared.attempt.attempt_id.0.into()),
            epoch: if acceptance.joined_origin_observer {
                0
            } else {
                acceptance.streams.attachment_epoch()
            },
            stream_mappings: input_mappings
                .iter()
                .map(|mapping| durable_stream_mapping_to_proto(mapping, None))
                .collect(),
            environment_id: Some(
                acceptance
                    .prepared
                    .attempt
                    .session_key
                    .callee_environment_id
                    .into(),
            ),
            callee_fingerprint: Some(
                acceptance
                    .prepared
                    .attempt
                    .expected_callee_fingerprint
                    .0
                    .into(),
            ),
            method_name: start.method_name.clone(),
            joined_origin_observer: acceptance.joined_origin_observer,
            tool_name: None,
            command_path: Vec::new(),
            terminal_cursor_stream_ids: Vec::new(),
            captured_method_input: None,
        });
        acceptance
            .streams
            .recover_nested_input_mappings()
            .await
            .map_err(|error| RpcError::RemoteInternalError {
                details: error.to_string(),
            })?;
        let result = acceptance.streams.wait_persisted_result();
        let completion = async {
            let output = worker
                .clone()
                .await_enqueued_invocation(idempotency_key)
                .await;
            worker
                .deleted_incarnation_as_not_found(Some(expected_callee_fingerprint), output)
                .await
        };
        tokio::pin!(result);
        tokio::pin!(completion);
        let result = tokio::select! {
            result = &mut result => result
                .map_err(|error| RpcError::RemoteInternalError {
                details: error.to_string(),
            })?,
            output = &mut completion => {
                let output = output?;
                if !matches!(output.result, AgentInvocationResult::AgentMethod { .. }) {
                    return Err(RpcError::RemoteInternalError {
                        details: "durable streaming invocation returned a non-method result".to_string(),
                    });
                }
                acceptance
                    .streams
                    .persisted_result()
                    .await
                    .map_err(|error| RpcError::RemoteInternalError {
                details: error.to_string(),
            })?
                    .ok_or_else(|| RpcError::RemoteInternalError {
                        details: "durable streaming invocation completed without a persisted result".to_string(),
                    })?
            }
        };
        Ok(DurableRpcInvocationResult {
            output_mappings: result.proto_mappings(),
            value: result.value,
        })
    }

    async fn control_durable_stream_attachment(
        &self,
        request: StreamAttachmentControlRequest,
        auth_ctx: &AuthCtx,
    ) -> Result<bool, DurableStreamRemoteError<RpcError>> {
        let key = request.operation.key();
        let target = if request.operation.targets_consumer() {
            OwnedAgentId::new(key.consumer_environment_id, &key.consumer)
        } else {
            OwnedAgentId::new(key.producer_environment_id, &key.producer)
        };
        if self.shard_service().check_worker(&target.agent_id).is_err() {
            debug!(target = %target, "Routing durable stream attachment control to a remote shard");
            return self
                .remote_rpc
                .control_durable_stream_attachment(request, auth_ctx)
                .await;
        }

        debug!(target = %target, "Routing durable stream attachment control within the local shard");

        if !matches!(auth_ctx, AuthCtx::System | AuthCtx::Agent(_)) {
            return Err(RpcError::from(WorkerExecutorError::invalid_request(
                "durable stream attachment control requires an authenticated internal caller",
            ))
            .into());
        }
        let (worker, _response_lease) = Worker::find_durable_stream_worker(self, &target)
            .await
            .map_err(|error| error.map_other(RpcError::from))?
            .ok_or_else(|| WorkerExecutorError::worker_not_found(target.agent_id()))
            .map_err(RpcError::from)?;
        worker
            .control_durable_stream_attachment(request)
            .await
            .map_err(|error| error.map_other(RpcError::from))
    }

    async fn read_durable_stream_segment(
        &self,
        request: DurableStreamReadRequest,
        auth_ctx: &AuthCtx,
    ) -> Result<Vec<u8>, DurableStreamRemoteError<RpcError>> {
        let producer = match &request {
            DurableStreamReadRequest::AttachedConsumer(request) => OwnedAgentId::new(
                request.attachment.producer_environment_id,
                &request.attachment.producer,
            ),
            DurableStreamReadRequest::AuthorizedExport(request) => OwnedAgentId::new(
                request.handle.producer_environment_id,
                &request.handle.producer,
            ),
        };
        if self
            .shard_service()
            .check_worker(&producer.agent_id)
            .is_err()
        {
            debug!(producer = %producer, "Routing durable stream segment read to a remote shard");
            return self
                .remote_rpc
                .read_durable_stream_segment(request, auth_ctx)
                .await;
        }

        debug!(producer = %producer, "Routing durable stream segment read within the local shard");

        match &request {
            DurableStreamReadRequest::AttachedConsumer(_) => {
                if !matches!(auth_ctx, AuthCtx::System | AuthCtx::Agent(_)) {
                    return Err(RpcError::from(WorkerExecutorError::invalid_request(
                        "durable stream segment reads require an authenticated internal caller",
                    ))
                    .into());
                }
            }
            DurableStreamReadRequest::AuthorizedExport(_) => auth_ctx
                .authorize_system_only("read authorized durable stream export")
                .map_err(|error| RpcError::Denied {
                    details: error.to_string(),
                })?,
        }
        let (worker, _response_lease) = Worker::find_durable_stream_worker(self, &producer)
            .await
            .map_err(|error| error.map_other(RpcError::from))?
            .ok_or_else(|| WorkerExecutorError::worker_not_found(producer.agent_id()))
            .map_err(RpcError::from)?;
        match request {
            DurableStreamReadRequest::AttachedConsumer(request) => {
                let events = worker
                    .read_durable_stream_segment(*request)
                    .await
                    .map_err(|error| error.map_other(RpcError::from))?;
                golem_common::serialization::serialize(&events)
                    .map_err(WorkerExecutorError::runtime)
                    .map_err(RpcError::from)
                    .map_err(Into::into)
            }
            DurableStreamReadRequest::AuthorizedExport(request) => worker
                .read_durable_stream_by_handle(*request)
                .await
                .map_err(|error| error.map_other(RpcError::from)),
        }
    }

    async fn invoke(
        &self,
        target: ResolvedTarget,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<AgentFingerprint>,
        method_name: String,
        method_parameters: SchemaValue,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
    ) -> Result<(), RpcError> {
        let owned_agent_id = &target.owned_agent_id;

        if freshness_disposition == InvocationFreshnessDisposition::KnownFresh
            && idempotency_key.is_none()
        {
            return Err(RpcError::ProtocolError {
                details: "KnownFresh requires an idempotency key".to_string(),
            });
        }

        if self
            .shard_service()
            .check_worker(&owned_agent_id.agent_id)
            .is_ok()
        {
            debug!(target_agent_id = %owned_agent_id, "Local direct agent invoke (fire-and-forget)");

            self.authorize(
                self_created_by,
                &target,
                AgentVerb::Invoke,
                AgentResourcePattern::Method(AgentMethodName(method_name.clone())),
                auth_ctx,
            )
            .await?;

            let caller = caller.clone();
            let request_key = idempotency_key
                .map(InvocationRequestKey::Internal)
                .unwrap_or_else(|| InvocationRequestKey::external(None, None));
            let worker = self
                .rpc_target_worker(
                    &target,
                    expected_callee_fingerprint,
                    &method_name,
                    &method_parameters,
                    &request_key,
                    self_env,
                    config,
                    self_agent_id,
                    &self_stack,
                    caller.clone(),
                    ancestors,
                    parent_invocation,
                    freshness_disposition,
                    "live streams cannot be used in fire-and-forget invocations",
                )
                .await?;
            let metadata = worker.get_initial_worker_metadata();
            let idempotency_key = request_key
                .finalize(metadata.agent_id, metadata.fingerprint, &method_name)
                .id();

            let invocation = AgentInvocation::AgentMethod {
                idempotency_key,
                method_name,
                allow_streams: false,
                input: method_parameters
                    .try_into()
                    .map_err(|details| RpcError::ProtocolError { details })?,
                ancestors: ancestors.clone(),
                invocation_context: self_stack,
                caller,
                parent_invocation: Some(parent_invocation.clone()),
                scope_card: None,
                authority: Some(auth_ctx.request_authority()),
            };

            let started = worker.clone().invoke_and_start(invocation, true).await;
            match worker
                .deleted_incarnation_as_not_found(expected_callee_fingerprint, started)
                .await?
            {
                // Only a committed invocation with this key and request finishes here: the target
                // accepted it, and the handle reports how it ended.
                crate::worker::ResultOrSubscription::Finished(_) => Ok(()),
                crate::worker::ResultOrSubscription::Pending(_) => Ok(()),
            }
        } else {
            self.remote_rpc
                .invoke(
                    target.clone(),
                    Some(idempotency_key.unwrap_or(IdempotencyKey::fresh())),
                    freshness_disposition,
                    expected_callee_fingerprint,
                    method_name,
                    method_parameters,
                    self_created_by,
                    self_agent_id,
                    self_env,
                    self_stack,
                    caller,
                    ancestors,
                    parent_invocation,
                    config,
                    auth_ctx,
                )
                .await
        }
    }
}

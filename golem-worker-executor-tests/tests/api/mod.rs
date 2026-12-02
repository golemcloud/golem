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

use crate::Tracing;
use crate::execution_observations::WorkerObservations;
use crate::gc_heap::{assert_settled_history, constructor_key};
use crate::persistent_storage::PersistentStorage;
use anyhow::{anyhow, bail};
use async_trait::async_trait;
use axum::Router;
use axum::routing::get;

use fred::types::Expiration;
use futures::future::BoxFuture;
use golem_api_grpc::proto::golem::worker::log_event;
use golem_common::config::RedisConfig;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::account_usage::{AccountUsagePeriod, MonthlyUsageMode};
use golem_common::model::agent::{
    AgentConfigEntryDto, AgentMetadataDto, ParsedAgentKey, RevertToOplogIndex, RevertWorkerTarget,
};
use golem_common::model::card::{CardId, ScopeCard};
use golem_common::model::component::{ComponentDto, ComponentId, ComponentRevision};
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::domain_registration::Domain;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::{OplogErrorKind, OplogIndex, PublicOplogEntry};
use golem_common::model::security_scheme::{
    Provider, SecuritySchemeId, SecuritySchemeLogin, SecuritySchemeName, SecuritySchemeRevision,
};
use golem_common::model::{
    AgentFilter, AgentFingerprint, AgentId, AgentStatus, FilterComparator, IdempotencyKey,
    InvocationId, OwnedAgentId, PromiseId, RetryConfig, ScanCursor, StringFilterComparator,
};
use golem_common::redis::RedisPool;
use golem_common::schema::schema_value::{ResultValuePayload, VariantValuePayload};
use golem_common::schema::{FromSchema, SchemaValue};
use golem_common::{agent_key, data_value};
use golem_service_base::clients::registry::{
    RegistryService, RegistryServiceError, ResourceUsageUpdate,
};
use golem_service_base::config::{BlobStorageConfig, LocalFileSystemBlobStorageConfig};
use golem_service_base::custom_api::{
    CorsOptions, PathSegment, SecuritySchemeDetails, WebhookCallbackBehaviour,
};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::{AccountResourceLimits, MonthlyResourcePolicy};
use golem_service_base::service::compiled_component::DefaultCompiledComponentService;
use golem_service_base::storage::blob::fs::FileSystemBlobStorage;
use golem_service_base::storage::blob::{BlobStorage, BlobStorageNamespace};
use golem_test_framework::dsl::TestDsl;
use golem_test_framework::dsl::{
    AgentResult, count_agent_invocation_pair_since, drain_connection, stdout_event_matching,
    stdout_events,
};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oidc::OidcFixture;
use golem_worker_executor::services::events::Event;
use golem_worker_executor::services::golem_config::FilesystemStorageMode;
use golem_worker_executor::services::golem_config::ResourceUsageMeteringConfig;
use golem_worker_executor::services::resource_limits::ResourceLimits;
use golem_worker_executor::services::worker_enumeration::WorkerEnumerationService;
use golem_worker_executor::worker::{
    INVOCATION_OWNERSHIP_RECHECK_INTERVAL, Worker, WorkerDeletionHook, WorkerDeletionStage,
};
use golem_worker_executor_test_utils::callers;
use golem_worker_executor_test_utils::{
    EmulatedWorkerService, LastUniqueId, PrecompiledComponent, RecordedCardTransfer, TestContext,
    TestExecutorOverrides, TestWorkerExecutor, WorkerExecutorTestDependencies,
    WorkerServiceOptions, agent_oplog_length, fake_ownership, registry_test_card, start,
    start_customized, start_with_overrides, start_with_resource_limits_and_configure,
    take_agent_oplog_over_at_epoch,
};
use golem_worker_service::custom_api::oidc::DefaultIdentityProvider;
use golem_worker_service::custom_api::oidc::handler::OidcHandler;
use golem_worker_service::custom_api::oidc::session_store::RedisSessionStore;
use golem_worker_service::custom_api::route_resolver::ResolvedRouteEntry;
use golem_worker_service::custom_api::{
    RichCompiledRoute, RichRequest, RichRouteBehaviour, RichRouteSecurity,
    RichSecuritySchemeRouteSecurity,
};
use openidconnect::{ClientId, ClientSecret, RedirectUrl, Scope};
use pretty_assertions::assert_eq;
use std::collections::{HashMap, HashSet};
use std::future::Future;

use std::io::Write;
use std::pin::Pin;

use golem_api_grpc::proto::golem::worker::AgentInvocationMode;
use golem_common::model::InvocationRequestOperation;
use golem_common::model::StoredAgentInvocationPayload;
use golem_worker_executor_test_utils::id_target;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use system_interface::fs::FileIoExt;
use test_r::{define_matrix_dimension, inherit_test_dep, test, timeout};
use tokio::sync::Semaphore;
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::{Instrument, Span, debug, info};

/// The shard manager process every shard push in these tests names.
const TEST_SHARD_MANAGER: &str = "5eed0000-0000-4000-8000-000000000001";

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(#[tagged_as("durable_sqlite")] Arc<PersistentStorage>);
inherit_test_dep!(#[tagged_as("durable_postgres")] Arc<PersistentStorage>);
define_matrix_dimension!(durable_storage: Arc<PersistentStorage> -> "durable_sqlite", "durable_postgres");
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("large_dynamic_memory")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_rust_provider")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_rust_caller")]
    PrecompiledComponent
);
#[derive(Clone, Copy, Debug)]
enum IntegrationExhaustion {
    Compute,
    Memory,
    DurableStorage,
    EphemeralStorage,
}

pub(super) struct MutableResourceLimitsRegistry {
    limits: Mutex<golem_service_base::model::ResourceLimits>,
    delayed_policy: Mutex<Option<DelayedPolicy>>,
    applied_updates: Mutex<Vec<ResourceUsageUpdate>>,
    batch_control: Mutex<Option<Arc<interruption::periodic_limits::BatchControl>>>,
}

struct DelayedPolicy {
    limits: golem_service_base::model::ResourceLimits,
    started: Arc<Semaphore>,
    release: Arc<Semaphore>,
}

impl MutableResourceLimitsRegistry {
    pub(super) fn new(policy: MonthlyResourcePolicy) -> Self {
        Self {
            limits: Mutex::new(resource_limits_response(policy, 0)),
            delayed_policy: Mutex::new(None),
            applied_updates: Mutex::new(Vec::new()),
            batch_control: Mutex::new(None),
        }
    }

    fn set_policy(&self, policy: MonthlyResourcePolicy) {
        let mut limits = self.limits.lock().unwrap();
        assert_eq!(
            policy.mode, limits.monthly_policy.mode,
            "ordinary policy updates cannot change the owner consent mode"
        );
        limits.monthly_policy = policy;
        limits.monthly_policy_revision += 1;
    }

    pub(super) fn set_max_memory_per_worker(&self, max_memory_per_worker: u64) {
        self.limits.lock().unwrap().max_memory_per_worker = max_memory_per_worker;
    }

    fn restore_monthly_policy(&self, policy: MonthlyResourcePolicy) {
        let mut limits = self.limits.lock().unwrap();
        assert_eq!(policy.mode, limits.monthly_policy.mode);
        limits.monthly_policy = policy;
        limits.monthly_policy_revision += 1;
        limits.monthly_policy_status =
            golem_service_base::model::MonthlyResourcePolicyStatus::Available;
    }

    fn mark_monthly_policy_unavailable(&self) {
        self.limits.lock().unwrap().monthly_policy_status =
            golem_service_base::model::MonthlyResourcePolicyStatus::Unavailable;
    }

    fn applied_updates(&self) -> Vec<ResourceUsageUpdate> {
        self.applied_updates.lock().unwrap().clone()
    }

    fn applied_memory_byte_nanoseconds(&self) -> u128 {
        self.applied_updates()
            .into_iter()
            .map(|update| {
                (update.memory_gb_seconds_delta.max(0) as u128)
                    .saturating_mul(
                        golem_common::model::account_usage::BYTE_NANOSECONDS_PER_GB_SECOND,
                    )
                    .saturating_add(update.memory_byte_nanoseconds_remainder as u128)
            })
            .sum()
    }

    fn applied_memory_byte_nanoseconds_at_revision(&self, revision: u64) -> u128 {
        self.applied_updates()
            .into_iter()
            .filter(|update| update.monthly_policy_revision == revision)
            .map(|update| {
                (update.memory_gb_seconds_delta.max(0) as u128)
                    .saturating_mul(
                        golem_common::model::account_usage::BYTE_NANOSECONDS_PER_GB_SECOND,
                    )
                    .saturating_add(update.memory_byte_nanoseconds_remainder as u128)
            })
            .sum()
    }

    fn delay_next_policy(&self, policy: MonthlyResourcePolicy) -> (Arc<Semaphore>, Arc<Semaphore>) {
        let limits = self.limits.lock().unwrap();
        assert_eq!(
            policy.mode, limits.monthly_policy.mode,
            "ordinary policy updates cannot change the owner consent mode"
        );
        let started = Arc::new(Semaphore::new(0));
        let release = Arc::new(Semaphore::new(0));
        let mut delayed_limits = limits.clone();
        delayed_limits.monthly_policy = policy;
        delayed_limits.monthly_policy_revision += 1;
        let delayed = DelayedPolicy {
            limits: delayed_limits,
            started: started.clone(),
            release: release.clone(),
        };
        assert!(
            self.delayed_policy
                .lock()
                .unwrap()
                .replace(delayed)
                .is_none(),
            "only one delayed policy may be pending"
        );
        (started, release)
    }

    fn current_limits(&self) -> golem_service_base::model::ResourceLimits {
        self.limits.lock().unwrap().clone()
    }

    fn monthly_usage_mode_revision(&self) -> u64 {
        self.limits.lock().unwrap().monthly_usage_mode_revision
    }
}

fn resource_limits_response(
    monthly_policy: MonthlyResourcePolicy,
    monthly_usage_mode_revision: u64,
) -> golem_service_base::model::ResourceLimits {
    golem_service_base::model::ResourceLimits {
        available_blob_storage_bytes: u64::MAX,
        monthly_policy,
        max_memory_per_worker: u64::MAX,
        max_table_elements_per_worker: u64::MAX,
        max_disk_space_per_worker: u64::MAX,
        per_invocation_http_call_limit: u64::MAX,
        per_invocation_rpc_call_limit: u64::MAX,
        available_http_calls: u64::MAX,
        available_rpc_calls: u64::MAX,
        max_concurrent_agents_per_executor: u64::MAX,
        oplog_writes_per_second: u64::MAX,
        monthly_policy_status: golem_service_base::model::MonthlyResourcePolicyStatus::Available,
        usage_update_applied: true,
        monthly_usage_mode_revision,
        monthly_policy_revision: monthly_usage_mode_revision,
    }
}

#[async_trait]
impl RegistryService for MutableResourceLimitsRegistry {
    async fn authenticate_token(
        &self,
        _token: &golem_common::model::auth::TokenSecret,
    ) -> Result<AuthCtx, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_resource_limits(
        &self,
        _account_id: AccountId,
        _metering: golem_service_base::clients::registry::ResourceUsageMetering,
    ) -> Result<golem_service_base::model::ResourceLimits, RegistryServiceError> {
        Ok(self.current_limits())
    }

    async fn update_worker_connection_limit(
        &self,
        _account_id: AccountId,
        _agent_id: &AgentId,
        _added: bool,
    ) -> Result<(), RegistryServiceError> {
        unimplemented!()
    }

    async fn batch_update_resource_usage(
        &self,
        updates: HashMap<AccountId, ResourceUsageUpdate>,
    ) -> Result<AccountResourceLimits, RegistryServiceError> {
        let control = self.batch_control.lock().unwrap().clone();
        if let Some(control) = control {
            control.receive_batch().await;
        }
        self.applied_updates
            .lock()
            .unwrap()
            .extend(updates.values().copied());
        let delayed = self.delayed_policy.lock().unwrap().take();
        let limits = if let Some(delayed) = delayed {
            delayed.started.add_permits(1);
            delayed.release.acquire().await.unwrap().forget();
            *self.limits.lock().unwrap() = delayed.limits.clone();
            delayed.limits
        } else {
            self.current_limits()
        };
        Ok(AccountResourceLimits(
            updates
                .into_keys()
                .map(|account_id| (account_id, limits.clone()))
                .collect(),
        ))
    }

    async fn download_component(
        &self,
        _component_id: ComponentId,
        _component_revision: ComponentRevision,
    ) -> Result<Vec<u8>, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_component_metadata(
        &self,
        _component_id: ComponentId,
        _component_revision: ComponentRevision,
    ) -> Result<golem_service_base::model::component::Component, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_deployed_component_metadata(
        &self,
        _component_id: ComponentId,
    ) -> Result<golem_service_base::model::component::Component, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_all_deployed_component_revisions(
        &self,
        _component_id: ComponentId,
    ) -> Result<Vec<golem_service_base::model::component::Component>, RegistryServiceError> {
        unimplemented!()
    }

    async fn resolve_component(
        &self,
        _resolving_account_id: AccountId,
        _resolving_application_id: golem_common::model::application::ApplicationId,
        _resolving_environment_id: EnvironmentId,
        _component_slug: &str,
    ) -> Result<golem_service_base::model::component::Component, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_all_agent_types(
        &self,
        _environment_id: EnvironmentId,
        _component_id: ComponentId,
        _component_revision: ComponentRevision,
    ) -> Result<Vec<golem_common::model::agent::RegisteredAgentType>, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_agent_type(
        &self,
        _environment_id: EnvironmentId,
        _component_id: ComponentId,
        _component_revision: ComponentRevision,
        _name: &golem_common::model::agent::AgentTypeName,
    ) -> Result<golem_common::model::agent::RegisteredAgentType, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_mcp_runtime_credential(
        &self,
        _source: &golem_common::model::mcp_import::McpImportSource,
        _auth_ctx: &AuthCtx,
    ) -> Result<golem_service_base::clients::registry::McpRuntimeCredential, RegistryServiceError>
    {
        unimplemented!()
    }

    async fn report_mcp_resource_unauthorized(
        &self,
        _source: &golem_common::model::mcp_import::McpImportSource,
        _auth_ctx: &AuthCtx,
        _oauth_grant_generation: Option<uuid::Uuid>,
    ) -> Result<(), RegistryServiceError> {
        unimplemented!()
    }

    async fn resolve_mcp_import(
        &self,
        _source: &golem_common::model::mcp_import::McpImportSource,
        _auth_ctx: &AuthCtx,
        _refresh: bool,
    ) -> Result<golem_service_base::model::mcp_import::McpImportObservation, RegistryServiceError>
    {
        unimplemented!()
    }

    async fn resolve_agent_type_by_names(
        &self,
        _app_name: &golem_common::model::application::ApplicationName,
        _environment_name: &golem_common::model::environment::EnvironmentName,
        _agent_type_name: &golem_common::model::agent::AgentTypeName,
        _deployment_revision: Option<golem_common::model::deployment::DeploymentRevision>,
        _owner_account_email: Option<&str>,
        _auth_ctx: &AuthCtx,
    ) -> Result<golem_common::model::agent::ResolvedAgentType, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_active_routes_for_domain(
        &self,
        _domain: &golem_common::model::domain_registration::Domain,
    ) -> Result<golem_service_base::custom_api::CompiledRoutes, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_active_compiled_mcps_for_domain(
        &self,
        _domain: &golem_common::model::domain_registration::Domain,
    ) -> Result<golem_service_base::mcp::CompiledMcp, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_current_environment_state(
        &self,
        _environment_id: EnvironmentId,
    ) -> Result<golem_service_base::model::environment::EnvironmentState, RegistryServiceError>
    {
        unimplemented!()
    }

    async fn get_resource_definition_by_id(
        &self,
        _resource_definition_id: golem_common::model::quota::ResourceDefinitionId,
    ) -> Result<golem_common::model::quota::ResourceDefinition, RegistryServiceError> {
        unimplemented!()
    }

    async fn get_resource_definition_by_name(
        &self,
        _environment_id: EnvironmentId,
        _resource_name: golem_common::model::quota::ResourceName,
    ) -> Result<golem_common::model::quota::ResourceDefinition, RegistryServiceError> {
        unimplemented!()
    }

    async fn subscribe_registry_invalidations(
        &self,
        _last_seen_event_id: Option<u64>,
    ) -> Result<
        Pin<
            Box<
                dyn futures::Stream<
                        Item = Result<
                            golem_common::model::agent::RegistryInvalidationEvent,
                            RegistryServiceError,
                        >,
                    > + Send,
            >,
        >,
        RegistryServiceError,
    > {
        unimplemented!()
    }

    async fn run_registry_invalidation_event_subscriber(
        &self,
        _service_name: &'static str,
        _shutdown_token: Option<CancellationToken>,
        _handler: Arc<dyn golem_service_base::clients::registry::RegistryInvalidationHandler>,
    ) {
        unimplemented!()
    }
}

fn exhaustion_error(exhaustion: IntegrationExhaustion) -> &'static str {
    match exhaustion {
        IntegrationExhaustion::Compute => "fuel exhausted",
        IntegrationExhaustion::Memory
        | IntegrationExhaustion::DurableStorage
        | IntegrationExhaustion::EphemeralStorage => "cannot suspend",
    }
}

fn probe_agent(exhaustion: IntegrationExhaustion) -> golem_common::model::agent::ParsedAgentKey {
    let name = format!("policy-probe-{exhaustion:?}-{}", uuid::Uuid::new_v4());
    match exhaustion {
        IntegrationExhaustion::DurableStorage => agent_key!("Counter", name),
        IntegrationExhaustion::Compute
        | IntegrationExhaustion::Memory
        | IntegrationExhaustion::EphemeralStorage => agent_key!("EphemeralCounter", name),
    }
}

fn policy_probe_uses_start(exhaustion: IntegrationExhaustion) -> bool {
    matches!(
        exhaustion,
        IntegrationExhaustion::DurableStorage | IntegrationExhaustion::EphemeralStorage
    )
}

/// Creates the probe agent: keyed for a durable probe, without a key for an ephemeral one.
async fn start_probe(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    exhaustion: IntegrationExhaustion,
    probe: golem_common::model::agent::ParsedAgentKey,
) -> anyhow::Result<OwnedAgentId> {
    if matches!(exhaustion, IntegrationExhaustion::DurableStorage) {
        executor.start_agent(&component.id, probe).await
    } else {
        executor
            .create_unkeyed_agent(&component.id, None, probe, HashMap::new())
            .await
    }
}

async fn wait_for_policy_rejection(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    exhaustion: IntegrationExhaustion,
) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let probe = probe_agent(exhaustion);
            let result = if matches!(exhaustion, IntegrationExhaustion::DurableStorage) {
                let worker_id = crate::agent::keyed_agent_id(component.environment_id, &probe);
                executor
                    .invoke_agent(component, &probe, "increment", data_value!())
                    .await
                    .map(|_| Some(worker_id))
            } else if policy_probe_uses_start(exhaustion) {
                start_probe(executor, component, exhaustion, probe)
                    .await
                    .map(Some)
            } else {
                executor
                    .invoke_and_await_agent(component, &probe, "increment", data_value!())
                    .await
                    .map(|_| None)
            };
            match result {
                Err(error) if error.to_string().contains(exhaustion_error(exhaustion)) => {
                    return Ok(());
                }
                Err(error) => return Err(anyhow!("unexpected probe rejection: {error}")),
                Ok(Some(worker_id)) => {
                    if executor
                        .wait_for_status(
                            &worker_id,
                            AgentStatus::Suspended,
                            Duration::from_millis(250),
                        )
                        .await
                        .is_ok()
                    {
                        return Ok(());
                    }
                }
                Ok(None) => {}
            }
        }
    })
    .await
    .map_err(|_| anyhow!("refreshed {exhaustion:?} policy was not enforced locally"))?
}

async fn wait_for_policy_admission(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    exhaustion: IntegrationExhaustion,
) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let probe = probe_agent(exhaustion);
            let result = if policy_probe_uses_start(exhaustion) {
                start_probe(executor, component, exhaustion, probe)
                    .await
                    .map(Some)
            } else {
                executor
                    .invoke_and_await_agent(component, &probe, "increment", data_value!())
                    .await
                    .map(|_| None)
            };
            match result {
                Ok(Some(worker_id)) => {
                    if executor
                        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_millis(250))
                        .await
                        .is_ok()
                    {
                        return Ok(());
                    }
                }
                Ok(None) => return Ok(()),
                Err(error) if error.to_string().contains(exhaustion_error(exhaustion)) => {}
                Err(error) => return Err(anyhow!("unexpected probe failure: {error}")),
            }
        }
    })
    .await
    .map_err(|_| anyhow!("refreshed {exhaustion:?} policy was not admitted locally"))?
}

async fn wait_for_invocation_pair(
    executor: &TestWorkerExecutor,
    worker_id: &AgentId,
    since: OplogIndex,
) -> anyhow::Result<()> {
    let worker_id = &OwnedAgentId::new(executor.context.default_environment_id, worker_id);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
            match count_agent_invocation_pair_since(&oplog, since) {
                (1, 1) => return Ok(()),
                (started, finished) if started > 1 || finished > 1 => {
                    return Err(anyhow!(
                        "pending invocation executed more than once: {started} started, {finished} finished"
                    ));
                }
                _ => tokio::task::yield_now().await,
            }
        }
    })
    .await
    .map_err(|_| anyhow!("timed out waiting for the pending invocation to finish"))?
}

/// Waits until the agent waits for the promise it created last, as
/// `Counter.increment_after_promise` and a blocking `ConstructorProbe` constructor do, and
/// returns the ID of that promise.
async fn wait_for_promise_wait(
    executor: &TestWorkerExecutor,
    worker_id: &AgentId,
) -> anyhow::Result<golem_common::model::PromiseId> {
    let owned = OwnedAgentId::new(executor.context.default_environment_id, worker_id);
    let created_at = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            // A waiting guest can hold a buffered Start; oplog reads only see commits.
            executor.commit_oplog(worker_id).await?;
            let oplog = executor.get_oplog(&owned, OplogIndex::INITIAL).await?;
            let created = oplog.iter().rev().find_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(parameters)
                    if parameters.function_name == "golem::api::create_promise" =>
                {
                    Some((entry.oplog_index, parameters.parent_start_index))
                }
                _ => None,
            });
            if let Some((created_at, parent)) = created
                && oplog.iter().any(|entry| {
                    entry.oplog_index > created_at
                        && matches!(
                            &entry.entry,
                            PublicOplogEntry::Start(parameters)
                                if parameters.function_name == "golem::api::get_promise_result"
                                    && parameters.parent_start_index == parent
                        )
                })
            {
                return Ok::<_, anyhow::Error>(created_at);
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| anyhow!("timed out waiting for the invocation to wait for its promise"))??;
    executor.promise_id(&owned, created_at).await
}

inherit_test_dep!(
    #[tagged_as("agent_rpc")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_rpc_rust")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_rpc_rust_as_resolve_target")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_counters")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("http_tests")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("initial_file_system")]
    PrecompiledComponent
);

struct DeletionStageHook {
    target: OwnedAgentId,
    calls: Mutex<HashMap<WorkerDeletionStage, usize>>,
    gated_stage: Option<WorkerDeletionStage>,
    gated_once: AtomicBool,
    entered: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
    fail_once: Mutex<Option<WorkerDeletionStage>>,
    claims: AtomicUsize,
    started_claims: AtomicUsize,
    claim_events: tokio::sync::Semaphore,
    cleanup_timeout: Option<Duration>,
    cleanup_gate: bool,
    cleanup_calls: AtomicUsize,
    cleanup_entered: tokio::sync::Semaphore,
    cleanup_release: tokio::sync::Semaphore,
    first_result: Mutex<Option<BoxFuture<'static, Result<(), WorkerExecutorError>>>>,
}

struct BeforeDeletionClaimHook {
    target: OwnedAgentId,
    gated_once: AtomicBool,
    entered: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
}

impl BeforeDeletionClaimHook {
    fn new(target: OwnedAgentId) -> Self {
        Self {
            target,
            gated_once: AtomicBool::new(false),
            entered: tokio::sync::Semaphore::new(0),
            release: tokio::sync::Semaphore::new(0),
        }
    }

    async fn wait_until_gated(&self) {
        self.entered.acquire().await.unwrap().forget();
    }

    fn release(&self) {
        self.release.add_permits(1);
    }
}

#[async_trait]
impl WorkerDeletionHook for BeforeDeletionClaimHook {
    async fn before_claim(&self, owned_agent_id: &OwnedAgentId) {
        if owned_agent_id != &self.target || self.gated_once.swap(true, Ordering::AcqRel) {
            return;
        }
        self.entered.add_permits(1);
        self.release.acquire().await.unwrap().forget();
    }

    async fn before_stage(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _stage: WorkerDeletionStage,
    ) -> Result<(), WorkerExecutorError> {
        Ok(())
    }
}

impl DeletionStageHook {
    fn new(
        target: OwnedAgentId,
        gated_stage: Option<WorkerDeletionStage>,
        fail_once: Option<WorkerDeletionStage>,
    ) -> Self {
        Self {
            target,
            calls: Mutex::new(HashMap::new()),
            gated_stage,
            gated_once: AtomicBool::new(false),
            entered: tokio::sync::Semaphore::new(0),
            release: tokio::sync::Semaphore::new(0),
            fail_once: Mutex::new(fail_once),
            claims: AtomicUsize::new(0),
            started_claims: AtomicUsize::new(0),
            claim_events: tokio::sync::Semaphore::new(0),
            cleanup_timeout: None,
            cleanup_gate: false,
            cleanup_calls: AtomicUsize::new(0),
            cleanup_entered: tokio::sync::Semaphore::new(0),
            cleanup_release: tokio::sync::Semaphore::new(0),
            first_result: Mutex::new(None),
        }
    }

    async fn wait_until_gated(&self) {
        self.entered.acquire().await.unwrap().forget();
    }

    fn release(&self) {
        self.release.add_permits(1);
    }

    fn calls(&self, stage: WorkerDeletionStage) -> usize {
        self.calls.lock().unwrap().get(&stage).copied().unwrap_or(0)
    }

    async fn wait_for_claims(&self, count: u32) {
        self.claim_events
            .acquire_many(count)
            .await
            .unwrap()
            .forget();
    }

    fn claims(&self) -> (usize, usize) {
        (
            self.claims.load(Ordering::Acquire),
            self.started_claims.load(Ordering::Acquire),
        )
    }
}

#[async_trait]
impl WorkerDeletionHook for DeletionStageHook {
    fn observe_result(
        &self,
        owned_agent_id: &OwnedAgentId,
        result: BoxFuture<'static, Result<(), WorkerExecutorError>>,
    ) {
        if owned_agent_id == &self.target && self.claims.load(Ordering::Acquire) == 0 {
            self.first_result.lock().unwrap().replace(result);
        }
    }

    fn unload_deadline(&self, owned_agent_id: &OwnedAgentId, deadline: Instant) -> Instant {
        if owned_agent_id == &self.target {
            self.cleanup_timeout
                .map_or(deadline, |timeout| Instant::now() + timeout)
        } else {
            deadline
        }
    }

    async fn before_filesystem_cleanup(&self, owned_agent_id: &OwnedAgentId) {
        if owned_agent_id == &self.target && self.cleanup_gate {
            self.cleanup_calls.fetch_add(1, Ordering::AcqRel);
            self.cleanup_entered.add_permits(1);
            self.cleanup_release.acquire().await.unwrap().forget();
        }
    }

    fn claimed(&self, owned_agent_id: &OwnedAgentId, started: bool) {
        if owned_agent_id == &self.target {
            self.claims.fetch_add(1, Ordering::AcqRel);
            if started {
                self.started_claims.fetch_add(1, Ordering::AcqRel);
            }
            self.claim_events.add_permits(1);
        }
    }

    async fn before_stage(
        &self,
        owned_agent_id: &OwnedAgentId,
        stage: WorkerDeletionStage,
    ) -> Result<(), WorkerExecutorError> {
        if owned_agent_id != &self.target {
            return Ok(());
        }
        *self.calls.lock().unwrap().entry(stage).or_default() += 1;
        if self.gated_stage == Some(stage) && !self.gated_once.swap(true, Ordering::AcqRel) {
            self.entered.add_permits(1);
            self.release.acquire().await.unwrap().forget();
        }
        let mut fail_once = self.fail_once.lock().unwrap();
        if *fail_once == Some(stage) {
            *fail_once = None;
            return Err(WorkerExecutorError::runtime(
                "injected worker deletion stage failure",
            ));
        }
        Ok(())
    }
}

test_r::tag_suite!(fenced_outcome, group5);
test_r::tag_suite!(p2_ready, group5);

mod card_transfers;
mod component_owner;
mod create_deletion_admission;
mod deletion;
mod deletion_fingerprints;
mod enumeration;
mod fenced_outcome;
mod idempotency;
mod interruption;
mod invocation_errors;
mod lifecycle;
mod poll_loop;
mod promises;
mod scheduling;
mod shard_ownership;
mod p2_ready;

async fn get_agent_wallet_cards(
    executor: &TestWorkerExecutor,
    agent_id: &AgentId,
) -> anyhow::Result<Vec<Vec<u8>>> {
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        GetAgentWalletRequest, get_agent_wallet_response,
    };

    let response = executor
        .client
        .clone()
        .get_agent_wallet(GetAgentWalletRequest {
            agent_id: Some((*agent_id).into()),
            component_owner_account_id: Some(executor.context.account_id.into()),
            environment_id: Some(executor.context.default_environment_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            caller: Some(callers::anonymous().into()),
        })
        .await?
        .into_inner();
    match response.result {
        Some(get_agent_wallet_response::Result::Success(success)) => Ok(success.wallet_cards),
        Some(get_agent_wallet_response::Result::Failure(error)) => {
            Err(anyhow!("failed to read agent wallet: {error:?}"))
        }
        None => Err(anyhow!("get agent wallet returned no result")),
    }
}

fn promise_id_from_value(value: &SchemaValue) -> PromiseId {
    PromiseId::from_value(value).expect("expected a promise ID returned by the guest")
}

/// The test executor runs `ShardManagerServiceSingleShard`, so every agent in
/// these tests lives on shard 0. Moving that one shard moves all of them.
async fn revoke_shard_zero(executor: &TestWorkerExecutor) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::shardmanager::ShardId;
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        RevokeShardsRequest, revoke_shards_response,
    };

    let revoked = executor
        .client
        .clone()
        .revoke_shards(RevokeShardsRequest {
            shard_ids: vec![ShardId { value: 0 }],
            revision: 1,
            incarnation_id: TEST_SHARD_MANAGER.to_string(),
            executor_count: 1,
        })
        .await?
        .into_inner();
    match revoked.result {
        Some(revoke_shards_response::Result::Success(_)) => Ok(()),
        other => bail!("the executor refused the revoke: {other:?}"),
    }
}

/// Hands shard 0 back, so the agents on it are this executor's again.
async fn assign_shard_zero(executor: &TestWorkerExecutor) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::shardmanager::{ShardEpochEntry, ShardId};
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        AssignShardsRequest, assign_shards_response,
    };

    let assigned = executor
        .client
        .clone()
        .assign_shards(AssignShardsRequest {
            executor_count: 1,
            shard_epochs: vec![ShardEpochEntry {
                shard_id: Some(ShardId { value: 0 }),
                epoch: 0,
            }],
            number_of_shards: 1,
            revision: 2,
            incarnation_id: TEST_SHARD_MANAGER.to_string(),
        })
        .await?
        .into_inner();
    match assigned.result {
        Some(assign_shards_response::Result::Success(_)) => Ok(()),
        other => bail!("the executor refused the assignment: {other:?}"),
    }
}

#[cfg(unix)]
mod unix;

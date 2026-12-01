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
use golem_api_grpc::proto::golem::worker::{UpdateMode, log_event};
use golem_common::config::RedisConfig;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::account_usage::{AccountUsagePeriod, MonthlyUsageMode};
use golem_common::model::agent::{
    AgentConfigEntryDto, AgentMetadataDto, ParsedAgentKey, ResolvedRevert, RevertToOplogIndex,
    RevertWorkerTarget,
};
use golem_common::model::agent::{AgentInvocationMode, InvocationFreshnessDisposition};
use golem_common::model::card::{CardId, ScopeCard, StoredCard};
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
    AgentFilter, AgentFingerprint, AgentId, AgentInvocationOutput, AgentStatus, FilterComparator,
    IdempotencyKey, InvocationId, OwnedAgentId, PromiseId, RetryConfig, ScanCursor,
    StringFilterComparator,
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
use golem_test_framework::oidc::OidcFixture;
use golem_worker_executor::services::events::Event;
use golem_worker_executor::services::golem_config::FilesystemStorageMode;
use golem_worker_executor::services::golem_config::ResourceUsageMeteringConfig;
use golem_worker_executor::services::resource_limits::ResourceLimits;
use golem_worker_executor::services::worker_enumeration::WorkerEnumerationService;
use golem_worker_executor::services::worker_proxy::{WorkerProxy, WorkerProxyError};
use golem_worker_executor::worker::target::ResolvedTarget;
use golem_worker_executor::worker::{
    INVOCATION_OWNERSHIP_RECHECK_INTERVAL, Worker, WorkerDeletionHook, WorkerDeletionStage,
};
use golem_worker_executor_test_utils::callers;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides, TestWorkerExecutor,
    WorkerExecutorTestDependencies, agent_oplog_length, fake_ownership, registry_test_card, start,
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

use golem_common::model::InvocationRequestOperation;
use golem_common::model::StoredAgentInvocationPayload;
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

mod create_deletion_admission;
mod fenced_outcome;
mod interruption;
mod p2_ready;

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn dropping_executor_releases_services(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let counter_id = agent_key!("Counter", "release-services");
    executor
        .start_agent(&component.id, counter_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;
    let leak_detector = executor.leak_detector();

    // Verify the sentinel is alive while the executor is running
    assert!(
        leak_detector.upgrade().is_some(),
        "Leak sentinel should be alive while executor is running"
    );

    drop(executor);

    tokio::time::timeout(Duration::from_secs(10), async {
        while leak_detector.upgrade().is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Service graph leaked after dropping an executor with a cached agent");

    Ok(())
}

async fn deliver_card_transfer(
    executor: &TestWorkerExecutor,
    request: golem_api_grpc::proto::golem::workerexecutor::v1::DeliverCardTransferRequest,
) -> anyhow::Result<Result<(), WorkerExecutorError>> {
    use golem_api_grpc::proto::golem::workerexecutor::v1::deliver_card_transfer_response;

    let response = executor
        .client
        .clone()
        .deliver_card_transfer(request)
        .await?
        .into_inner();
    match response.result {
        Some(deliver_card_transfer_response::Result::Success(_)) => Ok(Ok(())),
        Some(deliver_card_transfer_response::Result::Failure(error)) => Ok(Err(
            WorkerExecutorError::try_from(error).map_err(|error| anyhow!(error))?,
        )),
        None => Err(anyhow!("permission card delivery returned no result")),
    }
}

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

/// Wallet, cancel and connect of an agent that does not exist, or that a delete has claimed,
/// answer as for a missing agent.
async fn assert_management_finds_no_agent(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    name: &str,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        ConnectWorkerRequest, GetAgentWalletRequest, get_agent_wallet_response,
    };

    let wallet = executor
        .client
        .clone()
        .get_agent_wallet(GetAgentWalletRequest {
            agent_id: Some(agent.agent_id.into()),
            component_owner_account_id: Some(executor.context.account_id.into()),
            environment_id: Some(agent.environment_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            caller: Some(callers::anonymous().into()),
        })
        .await?
        .into_inner();
    let Some(get_agent_wallet_response::Result::Failure(error)) = wallet.result else {
        panic!("{name}: expected a wallet failure, got {:?}", wallet.result);
    };
    assert!(
        matches!(
            WorkerExecutorError::try_from(error).map_err(|error| anyhow!(error))?,
            WorkerExecutorError::AgentNotFound { .. }
        ),
        "{name}"
    );

    let cancel = executor
        .cancel_invocation(agent, &InvocationId(uuid::Uuid::new_v4()))
        .await
        .unwrap_err();
    assert!(
        cancel.to_string().contains("AgentNotFound"),
        "{name}: {cancel}"
    );

    let connect = executor
        .client
        .clone()
        .connect_worker(ConnectWorkerRequest {
            agent_id: Some(agent.agent_id.into()),
            environment_id: Some(agent.environment_id.into()),
            component_owner_account_id: Some(executor.context.account_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            caller: Some(callers::anonymous().into()),
        })
        .await
        .unwrap_err();
    assert_eq!(connect.code(), tonic::Code::NotFound, "{name}: {connect:?}");
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn wallet_cancel_and_connect_of_a_missing_or_deleted_agent_create_nothing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let missing = crate::agent::keyed_agent_id(
        component.environment_id,
        &agent_key!("Counter", "management-missing"),
    );
    let deleted_id = agent_key!("Counter", "management-deleted");
    let deleted = executor
        .start_agent(&component.id, deleted_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &deleted_id, "increment", data_value!())
        .await?;
    let _ = get_agent_wallet_cards(&executor, &deleted.agent_id).await?;
    executor.delete_worker(&deleted).await?;

    for (name, agent) in [("missing", &missing), ("deleted", &deleted)] {
        assert!(
            executor.get_worker_metadata_opt(agent).await?.is_none(),
            "{name}"
        );

        assert_management_finds_no_agent(&executor, agent, name).await?;

        assert!(
            executor.get_worker_metadata_opt(agent).await?.is_none(),
            "{name}: a management path created the agent"
        );
    }
    Ok(())
}

/// A file read, listing, wallet, cancel or connect that meets a delete at any of its stages
/// answers as for a missing agent and never recreates the agent, also while the deleted
/// generation is still cached.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn reads_and_management_racing_each_deletion_stage_find_no_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("initial_file_system")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use crate::filesystem_inspection::{
        assert_read_agent_not_found, file_system_node_is_not_found,
    };

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    for (name, gated_stage, fail_once) in [
        (
            "before-runtime-stopped",
            Some(WorkerDeletionStage::RuntimeStopped),
            None,
        ),
        (
            "before-durable-state-removed",
            Some(WorkerDeletionStage::DurableStateRemoved),
            None,
        ),
        (
            "before-cache-removed",
            Some(WorkerDeletionStage::CacheRemoved),
            None,
        ),
        (
            "cache-removal-failed",
            None,
            Some(WorkerDeletionStage::CacheRemoved),
        ),
    ] {
        let agent = executor
            .start_agent(
                &component.id,
                agent_key!("Inspection", name, "/a.txt", b"abc".to_vec(), false),
            )
            .await?;
        assert_eq!(
            executor.get_file_contents(&agent, "/a.txt").await?.as_ref(),
            b"abc",
            "{name}"
        );
        let owned = agent.clone();
        let hook = Arc::new(DeletionStageHook::new(
            owned.clone(),
            gated_stage,
            fail_once,
        ));
        executor.set_worker_deletion_hook(hook.clone());
        let deleting = tokio::spawn({
            let executor = executor.clone();
            let agent = agent.clone();
            async move { executor.delete_worker(&agent).await }
        });
        let mut deleting = Some(deleting);
        if gated_stage.is_some() {
            hook.wait_until_gated().await;
        } else {
            let result = deleting.take().unwrap().await?;
            assert!(result.is_err(), "{name}: injected failure ignored");
        }
        tokio::time::timeout(
            Duration::from_secs(10),
            assert_read_agent_not_found(&executor, &agent, "/a.txt"),
        )
        .await??;
        assert!(
            file_system_node_is_not_found(&executor, &agent, "/").await?,
            "{name}"
        );
        assert_management_finds_no_agent(&executor, &agent, name).await?;

        if let Some(deleting) = deleting {
            hook.release();
            tokio::time::timeout(Duration::from_secs(30), deleting).await???;
        }
        assert!(
            executor.get_worker_metadata_opt(&agent).await?.is_none(),
            "{name}: a read racing the delete recreated the agent"
        );
        assert_read_agent_not_found(&executor, &agent, "/a.txt").await?;
        assert!(
            executor.get_worker_metadata_opt(&agent).await?.is_none(),
            "{name}"
        );
    }
    Ok(())
}

/// A delete that fails before it removes durable state leaves the agent in place, so a read
/// keeps the deletion error instead of answering as for a missing agent, until a retried delete
/// removes the agent.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn reads_after_a_delete_failed_before_removing_state_keep_the_deletion_error(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("initial_file_system")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use crate::filesystem_inspection::{assert_read_agent_not_found, first_read_frame};
    use golem_api_grpc::proto::golem::workerexecutor::v1::get_file_contents_response;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = executor
        .start_agent(
            &component.id,
            agent_key!(
                "Inspection",
                "failed-delete",
                "/a.txt",
                b"abc".to_vec(),
                false
            ),
        )
        .await?;
    let owned = agent.clone();
    executor.set_worker_deletion_hook(Arc::new(DeletionStageHook::new(
        owned,
        None,
        Some(WorkerDeletionStage::DurableStateRemoved),
    )));
    assert!(executor.delete_worker(&agent).await.is_err());
    assert!(executor.get_worker_metadata_opt(&agent).await?.is_some());

    let (frame, _) = first_read_frame(&executor, &agent, "/a.txt").await?;
    let Some(get_file_contents_response::Result::Failure(error)) = frame else {
        panic!("a read of an agent that still exists answered {frame:?}");
    };
    let error = WorkerExecutorError::try_from(error).map_err(|error| anyhow!(error))?;
    assert!(
        matches!(&error, WorkerExecutorError::InvalidRequest { details }
            if details.contains("being deleted")),
        "{error:?}"
    );

    executor.delete_worker(&agent).await?;
    assert!(executor.get_worker_metadata_opt(&agent).await?.is_none());
    assert_read_agent_not_found(&executor, &agent, "/a.txt").await?;
    Ok(())
}

/// The same holds for an ephemeral agent whose delete failed while removing its durable state,
/// after the agent's runtime and status actor had stopped. The inspection gate that refuses to
/// make a read the agent's first start gives the deletion error instead of reading the stopped
/// status actor.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn ephemeral_reads_after_a_delete_failed_before_removing_state_keep_the_deletion_error(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use crate::filesystem_inspection::{assert_read_agent_not_found, first_read_frame};
    use golem_api_grpc::proto::golem::workerexecutor::v1::get_file_contents_response;
    use golem_worker_executor::storage::keyvalue::KeyValueStorageError;
    use golem_worker_executor::storage::keyvalue::fault_injecting::{
        FaultInjectingKeyValueStorage, KeyValueStorageFaults,
    };

    let context = TestContext::new(last_unique_id);
    let faults = KeyValueStorageFaults::default();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_key_value_storage: Some(Arc::new({
                let faults = faults.clone();
                move |storage| Arc::new(FaultInjectingKeyValueStorage::new(storage, faults.clone()))
            })),
            ..TestExecutorOverrides::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent = executor
        .create_unkeyed_agent(
            &component.id,
            None,
            agent_key!("EphemeralCounter", "failed-delete"),
            HashMap::new(),
        )
        .await?;
    let owned = agent.clone();

    // Armed once the delete reaches the durable state, so the failure lands in the removal of the
    // derived state, after the runtime stopped and before the oplog is deleted.
    let hook = Arc::new(DeletionStageHook::new(
        owned,
        Some(WorkerDeletionStage::DurableStateRemoved),
        None,
    ));
    executor.set_worker_deletion_hook(hook.clone());
    let deleting = tokio::spawn({
        let executor = executor.clone();
        let agent = agent.clone();
        async move { executor.delete_worker(&agent).await }
    });
    tokio::time::timeout(Duration::from_secs(10), hook.wait_until_gated()).await?;
    faults.fail(
        "remove",
        1,
        KeyValueStorageError::Other("injected: key-value storage unavailable".to_string()),
    );
    hook.release();
    assert!(
        tokio::time::timeout(Duration::from_secs(30), deleting)
            .await??
            .is_err(),
        "the injected failure has to fail the first delete"
    );
    assert!(executor.get_worker_metadata_opt(&agent).await?.is_some());

    let (frame, _) = first_read_frame(&executor, &agent, "/a.txt").await?;
    let Some(get_file_contents_response::Result::Failure(error)) = frame else {
        panic!("a read of an agent that still exists answered {frame:?}");
    };
    let error = WorkerExecutorError::try_from(error).map_err(|error| anyhow!(error))?;
    assert!(
        matches!(&error, WorkerExecutorError::InvalidRequest { details }
            if details.contains("being deleted")),
        "{error:?}"
    );

    executor.delete_worker(&agent).await?;
    assert!(executor.get_worker_metadata_opt(&agent).await?.is_none());
    assert_read_agent_not_found(&executor, &agent, "/a.txt").await?;
    Ok(())
}

/// A wallet read that waits behind guest work when a delete claims the agent answers as for a
/// missing agent, not with the deletion's failure. A file read and a listing do not wait behind the
/// guest work, and answer the same way once the delete claimed the agent.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_wallet_read_waiting_behind_guest_work_when_a_delete_starts_finds_no_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("initial_file_system")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use crate::filesystem_inspection::{
        assert_read_agent_not_found, file_system_node_is_not_found,
    };
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        GetAgentWalletRequest, get_agent_wallet_response,
    };
    use golem_common::model::agent::AgentFileSystemNodeKind;
    use golem_common::model::oplog::PublicAgentInvocation;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let parsed = agent_key!("Inspection", "queued", "/a.txt", b"abc".to_vec(), false);
    let agent = executor.start_agent(&component.id, parsed.clone()).await?;
    executor
        .invoke_and_await_agent(
            &component,
            &parsed,
            "replace",
            data_value!("/a.txt", b"abc".to_vec(), 0u64),
        )
        .await?;
    let before = executor.oplog_max_index(&agent).await?;
    let blocking = {
        let executor = executor.clone();
        let component = component.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &parsed,
                    "replace",
                    data_value!("/a.txt", b"def".to_vec(), 60_000u64),
                )
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let oplog = executor.get_oplog(&agent, before.next()).await.unwrap();
            if oplog.iter().any(|entry| {
                matches!(&entry.entry,
                PublicOplogEntry::AgentInvocationStarted(parameters)
                if matches!(parameters.invocation, PublicAgentInvocation::AgentMethodInvocation(_)))
            }) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;

    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(10),
            executor.get_file_contents(&agent, "/a.txt")
        )
        .await??
        .as_ref(),
        b"abc"
    );
    let listing = tokio::time::timeout(
        Duration::from_secs(10),
        executor.get_file_system_node(&agent, "/"),
    )
    .await??;
    assert!(
        listing
            .iter()
            .any(|node| node.name == "a.txt" && node.kind == AgentFileSystemNodeKind::File),
        "{listing:?}"
    );
    let wallet = tokio::spawn({
        let executor = executor.clone();
        let agent = agent.clone();
        async move {
            executor
                .client
                .clone()
                .get_agent_wallet(GetAgentWalletRequest {
                    agent_id: Some(agent.agent_id.into()),
                    component_owner_account_id: Some(executor.context.account_id.into()),
                    environment_id: Some(executor.context.default_environment_id.into()),
                    auth_ctx: Some(executor.auth_ctx().into()),
                    caller: Some(callers::anonymous().into()),
                })
                .await
        }
    });
    let worker = executor
        .active_agents()
        .try_get(&agent.clone())
        .await
        .expect("the agent is resident");
    tokio::time::timeout(Duration::from_secs(10), async {
        while worker.queued_command_count_for_test().await < 1 {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert!(
        !wallet.is_finished(),
        "the wallet read must wait behind the blocking invocation"
    );

    executor.delete_worker(&agent).await?;

    assert_read_agent_not_found(&executor, &agent, "/a.txt").await?;
    assert!(file_system_node_is_not_found(&executor, &agent, "/").await?);
    let wallet = wallet.await??.into_inner();
    let Some(get_agent_wallet_response::Result::Failure(error)) = wallet.result else {
        panic!("expected a wallet failure, got {:?}", wallet.result);
    };
    let error = WorkerExecutorError::try_from(error).map_err(|error| anyhow!(error))?;
    assert!(
        matches!(error, WorkerExecutorError::AgentNotFound { .. }),
        "{error:?}"
    );
    let _ = blocking.await?;
    assert!(executor.get_worker_metadata_opt(&agent).await?.is_none());
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RecordedCardTransfer {
    target_agent_id: AgentId,
    environment_id: EnvironmentId,
    transfer_id: uuid::Uuid,
    source_card_id: CardId,
    card: StoredCard,
}

type LocalCardTransferDelivery = dyn Fn(
        AgentId,
        EnvironmentId,
        uuid::Uuid,
        CardId,
        StoredCard,
    ) -> Pin<Box<dyn Future<Output = Result<(), WorkerProxyError>> + Send>>
    + Send
    + Sync;

type LocalWorkerResume = dyn Fn(OwnedAgentId, bool, AuthCtx) -> BoxFuture<'static, Result<(), WorkerProxyError>>
    + Send
    + Sync;

struct RecordingWorkerProxy {
    inner: Arc<dyn WorkerProxy>,
    transfers: Arc<Mutex<Vec<RecordedCardTransfer>>>,
    forward_transfers: bool,
    lost_response_transfer_ids: Arc<Mutex<HashSet<uuid::Uuid>>>,
    local_delivery: Option<Arc<Mutex<Option<Arc<LocalCardTransferDelivery>>>>>,
    local_resume: Option<Arc<Mutex<Option<Arc<LocalWorkerResume>>>>>,
}

pub(crate) fn accepting_card_transfer_proxy(inner: Arc<dyn WorkerProxy>) -> Arc<dyn WorkerProxy> {
    recording_accepting_card_transfer_proxy(inner, Default::default())
}

pub(crate) fn recording_accepting_card_transfer_proxy(
    inner: Arc<dyn WorkerProxy>,
    transfers: Arc<Mutex<Vec<RecordedCardTransfer>>>,
) -> Arc<dyn WorkerProxy> {
    Arc::new(RecordingWorkerProxy {
        inner,
        transfers,
        forward_transfers: false,
        lost_response_transfer_ids: Default::default(),
        local_delivery: None,
        local_resume: None,
    })
}

#[async_trait]
impl WorkerProxy for RecordingWorkerProxy {
    async fn wake_rpc_waiter(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: golem_common::model::AgentFingerprint,
    ) -> Result<(), WorkerProxyError> {
        self.inner
            .wake_rpc_waiter(owned_agent_id, fingerprint)
            .await
    }

    async fn invocation_handle(
        &self,
        request: golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleRequest,
    ) -> Result<
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleSuccess,
        WorkerProxyError,
    > {
        self.inner.invocation_handle(request).await
    }

    async fn prepare(
        &self,
        target: &ResolvedTarget,
        method_name: &str,
        invocation: Option<golem_api_grpc::proto::golem::worker::InvocationStart>,
        caller_agent_id: &AgentId,
        caller_env: HashMap<String, String>,
        caller_stack: InvocationContextStack,
        config: Vec<AgentConfigEntryDto>,
        caller: golem_common::model::caller::Caller,
        auth_ctx: &AuthCtx,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: golem_common::model::agent::InvocationFreshnessDisposition,
    ) -> Result<AgentFingerprint, WorkerProxyError> {
        self.inner
            .prepare(
                target,
                method_name,
                invocation,
                caller_agent_id,
                caller_env,
                caller_stack,
                config,
                caller,
                auth_ctx,
                idempotency_key,
                freshness_disposition,
            )
            .await
    }

    async fn create(
        &self,
        target: &ResolvedTarget,
        exclusive: bool,
        caller_agent_id: &AgentId,
        caller_env: HashMap<String, String>,
        caller_stack: InvocationContextStack,
        config: Vec<AgentConfigEntryDto>,
        caller: golem_common::model::caller::Caller,
        auth_ctx: &AuthCtx,
        idempotency_key: Option<IdempotencyKey>,
    ) -> Result<AgentFingerprint, WorkerProxyError> {
        self.inner
            .create(
                target,
                exclusive,
                caller_agent_id,
                caller_env,
                caller_stack,
                config,
                caller,
                auth_ctx,
                idempotency_key,
            )
            .await
    }

    async fn invoke_agent(
        &self,
        target: &ResolvedTarget,
        method_name: String,
        method_parameters: SchemaValue,
        mode: AgentInvocationMode,
        schedule_at: Option<jiff::Timestamp>,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<AgentFingerprint>,
        caller_agent_id: AgentId,
        caller_env: HashMap<String, String>,
        caller_stack: InvocationContextStack,
        config: Vec<AgentConfigEntryDto>,
        caller: golem_common::model::caller::Caller,
        environment_id: EnvironmentId,
        auth_ctx: &AuthCtx,
        scope_card: Option<ScopeCard>,
        requires_own_record: bool,
    ) -> Result<AgentInvocationOutput, WorkerProxyError> {
        self.inner
            .invoke_agent(
                target,
                method_name,
                method_parameters,
                mode,
                schedule_at,
                idempotency_key,
                freshness_disposition,
                expected_callee_fingerprint,
                caller_agent_id,
                caller_env,
                caller_stack,
                config,
                caller,
                environment_id,
                auth_ctx,
                scope_card,
                requires_own_record,
            )
            .await
    }

    async fn deliver_card_transfer(
        &self,
        target_agent_id: &AgentId,
        environment_id: EnvironmentId,
        transfer_id: uuid::Uuid,
        source_card_id: CardId,
        card: &StoredCard,
    ) -> Result<(), WorkerProxyError> {
        self.transfers.lock().unwrap().push(RecordedCardTransfer {
            target_agent_id: *target_agent_id,
            environment_id,
            transfer_id,
            source_card_id,
            card: card.clone(),
        });
        if !self.forward_transfers {
            return Ok(());
        }

        let result = if let Some(local_delivery) = &self.local_delivery {
            let local_delivery = local_delivery.lock().unwrap().clone().ok_or_else(|| {
                WorkerProxyError::InternalError(WorkerExecutorError::runtime(
                    "local card-transfer delivery is not connected",
                ))
            })?;
            local_delivery(
                *target_agent_id,
                environment_id,
                transfer_id,
                source_card_id,
                card.clone(),
            )
            .await
        } else {
            self.inner
                .deliver_card_transfer(
                    target_agent_id,
                    environment_id,
                    transfer_id,
                    source_card_id,
                    card,
                )
                .await
        };
        if result.is_ok()
            && self
                .lost_response_transfer_ids
                .lock()
                .unwrap()
                .remove(&transfer_id)
        {
            Err(WorkerProxyError::InternalError(
                WorkerExecutorError::runtime("simulated lost card-transfer response"),
            ))
        } else {
            result
        }
    }

    async fn update(
        &self,
        owned_agent_id: &OwnedAgentId,
        target_revision: ComponentRevision,
        mode: UpdateMode,
        disable_wakeup: bool,
        requester: golem_common::model::caller::Caller,
        auth_ctx: &AuthCtx,
    ) -> Result<(), WorkerProxyError> {
        self.inner
            .update(
                owned_agent_id,
                target_revision,
                mode,
                disable_wakeup,
                requester,
                auth_ctx,
            )
            .await
    }

    async fn resume(
        &self,
        owned_agent_id: &OwnedAgentId,
        force: bool,
        auth_ctx: &AuthCtx,
    ) -> Result<(), WorkerProxyError> {
        if let Some(resume) = &self.local_resume {
            let resume = resume
                .lock()
                .unwrap()
                .clone()
                .expect("local resume connected");
            return resume(owned_agent_id.clone(), force, auth_ctx.clone()).await;
        }
        self.inner.resume(owned_agent_id, force, auth_ctx).await
    }

    async fn fork_worker(
        &self,
        source_agent_id: &OwnedAgentId,
        target_agent_id: &AgentId,
        oplog_index_cutoff: &OplogIndex,
        caller: golem_common::model::caller::Caller,
        auth_ctx: &AuthCtx,
    ) -> Result<(), WorkerProxyError> {
        self.inner
            .fork_worker(
                source_agent_id,
                target_agent_id,
                oplog_index_cutoff,
                caller,
                auth_ctx,
            )
            .await
    }

    async fn revert(
        &self,
        owned_agent_id: &OwnedAgentId,
        target: RevertWorkerTarget,
        resolved_revert: Option<ResolvedRevert>,
        auth_ctx: &AuthCtx,
    ) -> Result<(), WorkerProxyError> {
        self.inner
            .revert(owned_agent_id, target, resolved_revert, auth_ctx)
            .await
    }

    async fn complete_promise(
        &self,
        environment_id: EnvironmentId,
        promise_id: PromiseId,
        data: Vec<u8>,
        auth_ctx: &AuthCtx,
    ) -> Result<bool, WorkerProxyError> {
        self.inner
            .complete_promise(environment_id, promise_id, data, auth_ctx)
            .await
    }

    async fn cancel_invocation(
        &self,
        owned_agent_id: &OwnedAgentId,
        idempotency_key: golem_common::model::InvocationId,
        auth_ctx: &AuthCtx,
    ) -> Result<bool, WorkerProxyError> {
        self.inner
            .cancel_invocation(owned_agent_id, idempotency_key, auth_ctx)
            .await
    }

    async fn lookup_invocation_status(
        &self,
        agent_id: &AgentId,
        idempotency_key: golem_common::model::InvocationId,
        environment_id: Option<EnvironmentId>,
        auth_ctx: &AuthCtx,
    ) -> Result<golem_common::model::InvocationStatus, WorkerProxyError> {
        self.inner
            .lookup_invocation_status(agent_id, idempotency_key, environment_id, auth_ctx)
            .await
    }

    async fn process_oplog_entries(
        &self,
        target_agent_id: &AgentId,
        environment_id: EnvironmentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
        idempotency_key: golem_common::model::InvocationId,
        account_id: AccountId,
        config: Vec<(String, String)>,
        metadata: golem_api_grpc::proto::golem::worker::AgentMetadata,
        first_entry_index: OplogIndex,
        entries: Vec<golem_api_grpc::proto::golem::worker::RawOplogEntry>,
        auth_ctx: &AuthCtx,
        caller: &golem_common::model::caller::Caller,
    ) -> Result<(), WorkerProxyError> {
        self.inner
            .process_oplog_entries(
                target_agent_id,
                environment_id,
                component_id,
                component_revision,
                idempotency_key,
                account_id,
                config,
                metadata,
                first_entry_index,
                entries,
                auth_ctx,
                caller,
            )
            .await
    }
}

fn connect_local_card_transfer_delivery(
    local_delivery: &Arc<Mutex<Option<Arc<LocalCardTransferDelivery>>>>,
    executor: &TestWorkerExecutor,
) {
    let client = executor.client.clone();
    *local_delivery.lock().unwrap() = Some(Arc::new(
        move |target_agent_id, environment_id, transfer_id, source_card_id, card| {
            let mut client = client.clone();
            Box::pin(async move {
                use golem_api_grpc::proto::golem::workerexecutor::v1::{
                    DeliverCardTransferRequest, deliver_card_transfer_response,
                };

                let response = client
                    .deliver_card_transfer(DeliverCardTransferRequest {
                        target_agent_id: Some(target_agent_id.into()),
                        environment_id: Some(environment_id.into()),
                        transfer_id: Some(transfer_id.into()),
                        card: desert_rust::serialize_to_byte_vec(&card).map_err(|error| {
                            WorkerProxyError::InternalError(WorkerExecutorError::unknown(format!(
                                "failed to serialize local card transfer: {error}"
                            )))
                        })?,
                        auth_ctx: Some(AuthCtx::System.into()),
                        source_card_id: Some(source_card_id.0.into()),
                    })
                    .await?
                    .into_inner();
                match response.result {
                    Some(deliver_card_transfer_response::Result::Success(_)) => Ok(()),
                    Some(deliver_card_transfer_response::Result::Failure(error)) => {
                        Err(WorkerProxyError::InternalError(
                            WorkerExecutorError::try_from(error).map_err(|error| {
                                WorkerProxyError::InternalError(WorkerExecutorError::unknown(error))
                            })?,
                        ))
                    }
                    None => Err(WorkerProxyError::InternalError(
                        WorkerExecutorError::unknown(
                            "local permission-card delivery returned no result",
                        ),
                    )),
                }
            })
        },
    ));
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn card_transfer_to_an_unknown_agent_does_not_create_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::workerexecutor::v1::DeliverCardTransferRequest;
    use golem_common::model::card::{Card, CardId, StoredCard, parse_permission_fields};
    use golem_service_base::model::auth::AuthCtx;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let target_agent_id = crate::agent::keyed_agent_id(
        component.environment_id,
        &agent_key!("Counter", "recipient-mismatch-new-target"),
    );
    assert_eq!(
        executor.get_worker_metadata_opt(&target_agent_id).await?,
        None
    );

    let card = StoredCard::Concrete(Card {
        card_id: CardId::new(),
        parent_ids: vec![],
        lower_positive: vec![parse_permission_fields(
            "card",
            "*",
            "nobody@example.com/*/*/*/*",
            "inspect",
            "*",
        )?],
        lower_negative: vec![],
        upper_positive: vec![],
        upper_negative: vec![],
        created_at: jiff::Timestamp::now(),
        expires_at: None,
        system_card: false,
        managed_by: None,
    });

    assert_eq!(
        deliver_card_transfer(
            &executor,
            DeliverCardTransferRequest {
                target_agent_id: Some(target_agent_id.agent_id.into()),
                environment_id: Some(context.default_environment_id.into()),
                transfer_id: Some(uuid::Uuid::new_v4().into()),
                card: desert_rust::serialize_to_byte_vec(&card)?,
                auth_ctx: Some(AuthCtx::System.into()),
                source_card_id: Some(CardId::new().0.into()),
            },
        )
        .await?
        .map_err(|error| matches!(error, WorkerExecutorError::AgentNotFound { .. })),
        Err(true),
        "a transfer reaches only an existing agent"
    );
    assert_eq!(
        executor.get_worker_metadata_opt(&target_agent_id).await?,
        None,
        "a transfer must not create its target"
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn card_transfer_delivery_is_durable_idempotent_and_rejects_payload_conflicts(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use futures::future::join_all;
    use golem_api_grpc::proto::golem::workerexecutor::v1::DeliverCardTransferRequest;
    use golem_common::base_model::oplog::{PublicQueuedCardEvent, QueuedCardEvent};
    use golem_common::model::card::{
        CardId, EffectiveSurface, StoredCard, parse_permission_fields,
    };
    use golem_common::model::oplog::{PublicOplogEntry, PublicOplogEntryWithIndex};
    use golem_service_base::model::auth::{AuthCtx, UserAuthCtx};
    use golem_worker_executor::grpc::{
        PERMISSION_CARD_INSTALL_RECIPIENT_MISMATCH, PERMISSION_CARD_TRANSFER_PAYLOAD_CONFLICT,
    };

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let target_agent_id = executor
        .start_agent(
            &component.id,
            agent_key!("Counter", "permission-transfer-target"),
        )
        .await?;
    let mut wallet_before = get_agent_wallet_cards(&executor, &target_agent_id.agent_id).await?;
    wallet_before.sort();
    let oplog_before = executor.oplog_max_index(&target_agent_id).await?;

    let transfer_id = uuid::Uuid::new_v4();
    let source_card_id = CardId::new();
    let card = registry_test_card();
    let request = DeliverCardTransferRequest {
        target_agent_id: Some(target_agent_id.agent_id.into()),
        environment_id: Some(context.default_environment_id.into()),
        transfer_id: Some(transfer_id.into()),
        card: desert_rust::serialize_to_byte_vec(&card)?,
        auth_ctx: Some(AuthCtx::System.into()),
        source_card_id: Some(source_card_id.0.into()),
    };

    assert_eq!(
        deliver_card_transfer(&executor, request.clone()).await?,
        Ok(())
    );
    assert_eq!(
        deliver_card_transfer(&executor, request.clone()).await?,
        Ok(())
    );

    let count_receipts = |entries: &[PublicOplogEntryWithIndex],
                          expected_transfer_id: uuid::Uuid| {
        entries
            .iter()
            .filter(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::CardEventQueued(params)
                        if matches!(
                            &params.event,
                            PublicQueuedCardEvent::TransferReceived(receipt)
                                if receipt.transfer_id == expected_transfer_id
                        )
                )
            })
            .count()
    };
    let entries = executor
        .get_oplog(&target_agent_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(count_receipts(&entries, transfer_id), 1);

    let detached_status_transfer_id = uuid::Uuid::new_v4();
    executor
        .commit_oplog_entry_bypassing_worker_status(
            &target_agent_id.agent_id,
            golem_common::model::oplog::OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_received(
                    detached_status_transfer_id,
                    source_card_id,
                    card.clone(),
                )),
            ),
        )
        .await?;
    drop(executor);
    let executor = start(deps, &context).await?;

    assert_eq!(
        deliver_card_transfer(
            &executor,
            DeliverCardTransferRequest {
                transfer_id: Some(detached_status_transfer_id.into()),
                ..request.clone()
            },
        )
        .await?,
        Ok(()),
        "the durable receipt must deduplicate a retry after status is reconstructed from the oplog"
    );
    let entries = executor
        .get_oplog(&target_agent_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(count_receipts(&entries, detached_status_transfer_id), 1);

    let mismatching_transfer_id = uuid::Uuid::new_v4();
    let mut mismatching_card = card.clone();
    match &mut mismatching_card {
        StoredCard::Concrete(card) => {
            card.lower_positive = vec![parse_permission_fields(
                "card",
                "*",
                "nobody@example.com/*/*/*/*",
                "inspect",
                "*",
            )?];
        }
        StoredCard::Polymorphic(_) => unreachable!(),
    }
    assert_eq!(
        deliver_card_transfer(
            &executor,
            DeliverCardTransferRequest {
                transfer_id: Some(mismatching_transfer_id.into()),
                card: desert_rust::serialize_to_byte_vec(&mismatching_card)?,
                ..request.clone()
            },
        )
        .await?,
        Err(WorkerExecutorError::invalid_request(
            PERMISSION_CARD_INSTALL_RECIPIENT_MISMATCH
        ))
    );

    let mut conflicting_card = card.clone();
    match &mut conflicting_card {
        StoredCard::Concrete(card) => card.system_card = true,
        StoredCard::Polymorphic(_) => unreachable!(),
    }
    let conflicting_request = DeliverCardTransferRequest {
        card: desert_rust::serialize_to_byte_vec(&conflicting_card)?,
        ..request.clone()
    };
    assert_eq!(
        deliver_card_transfer(&executor, conflicting_request.clone()).await?,
        Err(WorkerExecutorError::invalid_request(
            PERMISSION_CARD_TRANSFER_PAYLOAD_CONFLICT
        ))
    );

    let non_system_auth = AuthCtx::User(UserAuthCtx {
        account_id: context.account_id,
        account_email: golem_common::model::account::AccountEmail::new("caller@golem"),
        account_plan_id: context.account_plan_id,
        account_roles: context.account_roles.clone(),
        effective_surface: EffectiveSurface::default(),
        delegation_surface: None,
        authenticated_by: None,
    });
    let non_system_transfer_id = uuid::Uuid::new_v4();
    assert!(matches!(
        deliver_card_transfer(
            &executor,
            DeliverCardTransferRequest {
                transfer_id: Some(non_system_transfer_id.into()),
                auth_ctx: Some(non_system_auth.into()),
                ..request.clone()
            },
        )
        .await?,
        Err(WorkerExecutorError::InvalidRequest { .. })
    ));
    let malformed_transfer_id = uuid::Uuid::new_v4();
    assert!(matches!(
        deliver_card_transfer(
            &executor,
            DeliverCardTransferRequest {
                transfer_id: Some(malformed_transfer_id.into()),
                card: b"not-a-card".to_vec(),
                ..request.clone()
            },
        )
        .await?,
        Err(WorkerExecutorError::InvalidRequest { .. })
    ));
    let panicking_payload_transfer_id = uuid::Uuid::new_v4();
    let mut panicking_payload = vec![0, 0, 0];
    panicking_payload.extend_from_slice(&[0; 16]);
    panicking_payload.push(0x03);
    assert!(matches!(
        deliver_card_transfer(
            &executor,
            DeliverCardTransferRequest {
                transfer_id: Some(panicking_payload_transfer_id.into()),
                card: panicking_payload,
                ..request.clone()
            },
        )
        .await?,
        Err(WorkerExecutorError::InvalidRequest { .. })
    ));

    drop(executor);
    let executor = start(deps, &context).await?;

    assert_eq!(
        deliver_card_transfer(&executor, request.clone()).await?,
        Ok(())
    );
    assert_eq!(
        deliver_card_transfer(&executor, conflicting_request.clone()).await?,
        Err(WorkerExecutorError::invalid_request(
            PERMISSION_CARD_TRANSFER_PAYLOAD_CONFLICT
        ))
    );

    let concurrent_transfer_id = uuid::Uuid::new_v4();
    let concurrent_request = DeliverCardTransferRequest {
        transfer_id: Some(concurrent_transfer_id.into()),
        ..request.clone()
    };
    let identical_results = join_all((0..8).map(|_| {
        let executor = executor.clone();
        let request = concurrent_request.clone();
        async move { deliver_card_transfer(&executor, request).await }
    }))
    .await;
    for result in identical_results {
        assert_eq!(result?, Ok(()));
    }

    let conflicting_transfer_id = uuid::Uuid::new_v4();
    let conflicting_source_card_id = CardId::new();
    let concurrent_conflict_requests = [
        DeliverCardTransferRequest {
            transfer_id: Some(conflicting_transfer_id.into()),
            ..request.clone()
        },
        DeliverCardTransferRequest {
            transfer_id: Some(conflicting_transfer_id.into()),
            source_card_id: Some(conflicting_source_card_id.0.into()),
            ..request.clone()
        },
    ];
    let conflict_results = join_all(concurrent_conflict_requests.map(|request| {
        let executor = executor.clone();
        async move { deliver_card_transfer(&executor, request).await }
    }))
    .await;
    let mut accepted = 0;
    let mut conflicted = 0;
    for result in conflict_results {
        match result? {
            Ok(()) => accepted += 1,
            Err(error)
                if error
                    == WorkerExecutorError::invalid_request(
                        PERMISSION_CARD_TRANSFER_PAYLOAD_CONFLICT,
                    ) =>
            {
                conflicted += 1
            }
            Err(error) => return Err(anyhow!("unexpected concurrent delivery error: {error}")),
        }
    }
    assert_eq!((accepted, conflicted), (1, 1));

    let entries = executor
        .get_oplog(&target_agent_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(count_receipts(&entries, transfer_id), 1);
    assert_eq!(count_receipts(&entries, detached_status_transfer_id), 1);
    assert_eq!(count_receipts(&entries, concurrent_transfer_id), 1);
    assert_eq!(count_receipts(&entries, conflicting_transfer_id), 1);
    assert_eq!(count_receipts(&entries, mismatching_transfer_id), 0);
    assert_eq!(count_receipts(&entries, non_system_transfer_id), 0);
    assert_eq!(count_receipts(&entries, malformed_transfer_id), 0);
    assert_eq!(count_receipts(&entries, panicking_payload_transfer_id), 0);
    assert!(
        entries
            .iter()
            .filter(|entry| entry.oplog_index > oplog_before)
            .all(|entry| !matches!(
                entry.entry,
                PublicOplogEntry::CardInstalled(_)
                    | PublicOplogEntry::CardDerived(_)
                    | PublicOplogEntry::CardTransferred(_)
            ))
    );

    let mut wallet_after = get_agent_wallet_cards(&executor, &target_agent_id.agent_id).await?;
    wallet_after.sort();
    wallet_before
        .push(golem_common::serialization::serialize(&card).map_err(|error| anyhow!(error))?);
    wallet_before.sort();
    assert_eq!(wallet_after, wallet_before);

    let entries = executor
        .get_oplog(&target_agent_id, OplogIndex::INITIAL)
        .await?;
    let transferred = |expected_transfer_id| {
        entries
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::CardTransferred(params)
                    if params.transfer_id == expected_transfer_id =>
                {
                    Some(params)
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let original_transfer = transferred(transfer_id);
    let detached_status_transfer = transferred(detached_status_transfer_id);
    let concurrent_transfer = transferred(concurrent_transfer_id);
    let conflict_winner = transferred(conflicting_transfer_id);
    assert_eq!(original_transfer.len(), 1);
    assert_eq!(detached_status_transfer.len(), 1);
    assert_eq!(concurrent_transfer.len(), 1);
    assert_eq!(conflict_winner.len(), 1);
    assert_eq!(original_transfer[0].source_card_id, source_card_id);
    assert_eq!(original_transfer[0].installed_card_id, card.card_id());
    assert_eq!(concurrent_transfer[0].installed_card_id, card.card_id());
    assert_eq!(conflict_winner[0].installed_card_id, card.card_id());
    let target_generation = original_transfer[0].target_wallet_generation;
    assert!(
        [
            detached_status_transfer[0],
            concurrent_transfer[0],
            conflict_winner[0],
        ]
        .into_iter()
        .all(|transfer| transfer.target_wallet_generation == target_generation),
        "reinstalling the same card through another transfer must not bump the target generation"
    );

    let read_exact_before =
        executor.oplog_service_call_count(&target_agent_id.agent_id, "read_exact");
    let commit_before = executor.oplog_service_call_count(&target_agent_id.agent_id, "commit");
    assert_eq!(
        deliver_card_transfer(&executor, request.clone()).await?,
        Ok(()),
        "an exact retry after target admission must reuse the terminal receipt"
    );
    assert_eq!(
        executor.oplog_service_call_count(&target_agent_id.agent_id, "read_exact"),
        read_exact_before,
        "an indexed terminal duplicate lookup must not scan the worker oplog"
    );
    assert_eq!(
        executor.oplog_service_call_count(&target_agent_id.agent_id, "commit"),
        commit_before,
        "an indexed terminal duplicate lookup must not force an empty oplog commit"
    );
    assert_eq!(
        deliver_card_transfer(&executor, conflicting_request).await?,
        Err(WorkerExecutorError::invalid_request(
            PERMISSION_CARD_TRANSFER_PAYLOAD_CONFLICT
        ))
    );
    let entries_after_terminal_retry = executor
        .get_oplog(&target_agent_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        count_receipts(&entries_after_terminal_retry, transfer_id),
        1
    );
    assert_eq!(
        entries_after_terminal_retry
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardTransferred(params) if params.transfer_id == transfer_id
            ))
            .count(),
        1
    );

    let failed_transfer_id = uuid::Uuid::new_v4();
    let mut unregistered_card = card.clone();
    match &mut unregistered_card {
        StoredCard::Concrete(card) => card.card_id = CardId::new(),
        StoredCard::Polymorphic(_) => unreachable!(),
    }
    let failed_request = DeliverCardTransferRequest {
        transfer_id: Some(failed_transfer_id.into()),
        card: desert_rust::serialize_to_byte_vec(&unregistered_card)?,
        ..request.clone()
    };
    assert_eq!(
        deliver_card_transfer(&executor, failed_request.clone()).await?,
        Ok(())
    );
    let _ = get_agent_wallet_cards(&executor, &target_agent_id.agent_id).await?;
    assert_eq!(
        deliver_card_transfer(&executor, failed_request.clone()).await?,
        Ok(()),
        "an exact retry after terminal admission failure must reuse the failed receipt"
    );
    let mut conflicting_failed_card = unregistered_card;
    match &mut conflicting_failed_card {
        StoredCard::Concrete(card) => card.system_card = !card.system_card,
        StoredCard::Polymorphic(_) => unreachable!(),
    }
    assert_eq!(
        deliver_card_transfer(
            &executor,
            DeliverCardTransferRequest {
                card: desert_rust::serialize_to_byte_vec(&conflicting_failed_card)?,
                ..failed_request
            },
        )
        .await?,
        Err(WorkerExecutorError::invalid_request(
            PERMISSION_CARD_TRANSFER_PAYLOAD_CONFLICT
        ))
    );
    let entries_after_failed_retry = executor
        .get_oplog(&target_agent_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        count_receipts(&entries_after_failed_retry, failed_transfer_id),
        1
    );
    let failed_receipt_index = entries_after_failed_retry
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::CardEventQueued(params)
                if matches!(
                    &params.event,
                    PublicQueuedCardEvent::TransferReceived(receipt)
                        if receipt.transfer_id == failed_transfer_id
                ) =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("failed transfer must retain its durable receipt in the oplog");
    assert_eq!(
        entries_after_failed_retry
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardInstallFailed(params)
                    if params.queued_event_index == failed_receipt_index
            ))
            .count(),
        1,
        "retrying a terminally failed transfer must not repeat target admission"
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn pending_source_card_transfers_resume_only_after_replay_reaches_live_mode(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::base_model::oplog::{PublicQueuedCardEvent, QueuedCardEvent};
    use golem_common::model::card::{AgentCardHolder, CardHolder};
    use golem_common::model::oplog::{OplogEntry, PublicOplogEntry};

    let recorded_transfers = Arc::new(Mutex::new(Vec::new()));
    let lost_response_transfer_ids = Arc::new(Mutex::new(HashSet::new()));
    let overrides = TestExecutorOverrides {
        wrap_worker_proxy: Some(Arc::new({
            let recorded_transfers = recorded_transfers.clone();
            let lost_response_transfer_ids = lost_response_transfer_ids.clone();
            move |inner| {
                Arc::new(RecordingWorkerProxy {
                    inner,
                    transfers: recorded_transfers.clone(),
                    forward_transfers: false,
                    lost_response_transfer_ids: lost_response_transfer_ids.clone(),
                    local_delivery: None,
                    local_resume: None,
                })
            }
        })),
        ..Default::default()
    };
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let run_id = uuid::Uuid::new_v4();
    let source_agent_id = executor
        .start_agent(
            &component.id,
            agent_key!("Counter", format!("pending-transfer-source-{run_id}")),
        )
        .await?;
    let _ = get_agent_wallet_cards(&executor, &source_agent_id.agent_id).await?;
    let target_agent_id = crate::agent::keyed_agent_id(
        component.environment_id,
        &agent_key!("Counter", format!("pending-transfer-target-{run_id}")),
    );
    let source_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: source_agent_id.environment_id,
        agent_id: source_agent_id.agent_id,
    });
    let target_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: target_agent_id.environment_id,
        agent_id: target_agent_id.agent_id,
    });
    let card = registry_test_card();
    let pending_transfer_id = uuid::Uuid::new_v4();
    let started_transfer_id = uuid::Uuid::new_v4();
    let completed_transfer_id = uuid::Uuid::new_v4();

    let commit_count_before =
        executor.oplog_service_call_count(&source_agent_id.agent_id, "commit");
    executor
        .commit_oplog_entry_bypassing_worker_status(
            &source_agent_id.agent_id,
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_started_with_source(
                    pending_transfer_id,
                    card.card_id(),
                    card.clone(),
                    target_holder.clone(),
                )),
            ),
        )
        .await?;
    assert_eq!(
        executor.oplog_service_call_count(&source_agent_id.agent_id, "commit"),
        commit_count_before + 1,
        "an oplog call counter used to enforce no-commit invariants must observe commits through the Worker's oplog"
    );
    executor
        .commit_oplog_entry_bypassing_worker_status(
            &source_agent_id.agent_id,
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_started_with_source(
                    completed_transfer_id,
                    card.card_id(),
                    card.clone(),
                    target_holder.clone(),
                )),
            ),
        )
        .await?;
    executor
        .commit_oplog_entry_bypassing_worker_status(
            &source_agent_id.agent_id,
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_started_with_source(
                    started_transfer_id,
                    card.card_id(),
                    card.clone(),
                    target_holder.clone(),
                )),
            ),
        )
        .await?;
    executor
        .commit_oplog_entry_bypassing_worker_status(
            &source_agent_id.agent_id,
            OplogEntry::card_transfer_started(
                None,
                started_transfer_id,
                card.card_id(),
                source_holder.clone(),
                target_holder.clone(),
                0,
            ),
        )
        .await?;
    executor
        .commit_oplog_entry_bypassing_worker_status(
            &source_agent_id.agent_id,
            OplogEntry::card_transfer_started(
                None,
                completed_transfer_id,
                card.card_id(),
                source_holder,
                target_holder.clone(),
                0,
            ),
        )
        .await?;
    let pre_recovery_index = executor
        .commit_oplog_entry_bypassing_worker_status(
            &source_agent_id.agent_id,
            OplogEntry::card_transfer_confirmed(
                None,
                completed_transfer_id,
                card.card_id(),
                card.card_id(),
                target_holder,
            ),
        )
        .await?;
    assert!(recorded_transfers.lock().unwrap().is_empty());

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let _ = get_agent_wallet_cards(&executor, &source_agent_id.agent_id).await?;

    assert_eq!(
        *recorded_transfers.lock().unwrap(),
        [pending_transfer_id, started_transfer_id].map(|transfer_id| RecordedCardTransfer {
            target_agent_id: target_agent_id.agent_id,
            environment_id: context.default_environment_id,
            transfer_id,
            source_card_id: card.card_id(),
            card: card.clone(),
        }),
        "only unconfirmed source transfers should be delivered after replay"
    );

    let entries = executor
        .get_oplog(&source_agent_id, OplogIndex::INITIAL)
        .await?;
    for transfer_id in [
        pending_transfer_id,
        started_transfer_id,
        completed_transfer_id,
    ] {
        assert_eq!(
            entries
                .iter()
                .filter(|entry| matches!(
                    &entry.entry,
                    PublicOplogEntry::CardEventQueued(params)
                        if matches!(
                            &params.event,
                            PublicQueuedCardEvent::TransferStarted(transfer)
                                if transfer.transfer_id == transfer_id
                        )
                ))
                .count(),
            1,
            "recovery must not duplicate the queued source retry payload"
        );
        assert_eq!(
            entries
                .iter()
                .filter(|entry| matches!(
                    &entry.entry,
                    PublicOplogEntry::CardTransferStarted(transfer)
                        if transfer.transfer_id == transfer_id
                ))
                .count(),
            1,
            "recovery must append at most one source intent"
        );
        assert_eq!(
            entries
                .iter()
                .filter(|entry| matches!(
                    &entry.entry,
                    PublicOplogEntry::CardTransferConfirmed(transfer)
                        if transfer.transfer_id == transfer_id
                ))
                .count(),
            1,
            "recovery must append at most one source confirmation"
        );
    }

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let _ = get_agent_wallet_cards(&executor, &source_agent_id.agent_id).await?;
    assert_eq!(
        recorded_transfers.lock().unwrap().len(),
        2,
        "a confirmed source transfer must not be delivered on a later replay"
    );

    executor
        .revert(
            &source_agent_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: pre_recovery_index,
            }),
        )
        .await?;
    let _ = get_agent_wallet_cards(&executor, &source_agent_id.agent_id).await?;
    assert_eq!(
        recorded_transfers.lock().unwrap().len(),
        2,
        "reverting source terminal entries must preserve the externally completed transfer"
    );

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let _ = get_agent_wallet_cards(&executor, &source_agent_id.agent_id).await?;
    assert_eq!(
        recorded_transfers.lock().unwrap().len(),
        2,
        "a source revert followed by replay must not redeliver completed transfers"
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn pending_source_card_transfer_boundary_reads_no_oplog_entry(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::base_model::oplog::QueuedCardEvent;
    use golem_common::model::Timestamp;
    use golem_common::model::card::{AgentCardHolder, CardHolder};
    use golem_common::model::oplog::{LogLevel, OplogEntry, PublicOplogEntry};

    // The old boundary read every entry from the queued transfer to the end of the oplog, so its
    // cost grew with these entries.
    const ENTRIES_AFTER_QUEUED_TRANSFER: u64 = 50;

    let recorded_transfers = Arc::new(Mutex::new(Vec::new()));
    let overrides = TestExecutorOverrides {
        wrap_worker_proxy: Some(Arc::new({
            let recorded_transfers = recorded_transfers.clone();
            move |inner| recording_accepting_card_transfer_proxy(inner, recorded_transfers.clone())
        })),
        ..Default::default()
    };
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let run_id = uuid::Uuid::new_v4();
    let source_agent_id = executor
        .start_agent(
            &component.id,
            agent_key!("Counter", format!("boundary-transfer-source-{run_id}")),
        )
        .await?;
    let _ = get_agent_wallet_cards(&executor, &source_agent_id.agent_id).await?;
    let target_agent_id = crate::agent::keyed_agent_id(
        component.environment_id,
        &agent_key!("Counter", format!("boundary-transfer-target-{run_id}")),
    );
    let target_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: target_agent_id.environment_id,
        agent_id: target_agent_id.agent_id,
    });
    let card = registry_test_card();
    let transfer_id = uuid::Uuid::new_v4();

    executor
        .add_and_commit_oplog_entry(
            &source_agent_id.agent_id,
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_started_with_source(
                    transfer_id,
                    card.card_id(),
                    card.clone(),
                    target_holder,
                )),
            ),
        )
        .await?;
    for index in 0..ENTRIES_AFTER_QUEUED_TRANSFER {
        executor
            .add_and_commit_oplog_entry(
                &source_agent_id.agent_id,
                OplogEntry::Log {
                    timestamp: Timestamp::now_utc(),
                    parent_start_index: None,
                    level: LogLevel::Info,
                    context: String::new(),
                    message: format!("after queued transfer {index}"),
                    trace_context: None,
                },
            )
            .await?;
    }
    assert!(recorded_transfers.lock().unwrap().is_empty());

    // The next boundary starts, delivers and confirms the pending transfer. It must take the
    // progress of the transfer from the status, not from the entries after the queued event.
    let entries_read_before = executor.oplog_entries_read(&source_agent_id.agent_id);
    let _ = get_agent_wallet_cards(&executor, &source_agent_id.agent_id).await?;
    let entries_read = executor.oplog_entries_read(&source_agent_id.agent_id) - entries_read_before;

    assert_eq!(recorded_transfers.lock().unwrap().len(), 1);
    let entries = executor
        .get_oplog(&source_agent_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardTransferConfirmed(transfer)
                    if transfer.transfer_id == transfer_id
            ))
            .count(),
        1
    );
    assert_eq!(
        entries_read, 0,
        "the wallet read, whose card event boundary prepares and confirms the pending source \
         transfer, read {entries_read} oplog entries"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn pending_self_card_transfer_recovery_does_not_deadlock(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::base_model::oplog::{PublicQueuedCardEvent, QueuedCardEvent};
    use golem_common::model::card::{AgentCardHolder, CardHolder};
    use golem_common::model::oplog::{OplogEntry, PublicOplogEntry};

    let recorded_transfers = Arc::new(Mutex::new(Vec::new()));
    let local_delivery = Arc::new(Mutex::new(None));
    let overrides = TestExecutorOverrides {
        wrap_worker_proxy: Some(Arc::new({
            let recorded_transfers = recorded_transfers.clone();
            let local_delivery = local_delivery.clone();
            move |inner| {
                Arc::new(RecordingWorkerProxy {
                    inner,
                    transfers: recorded_transfers.clone(),
                    forward_transfers: true,
                    lost_response_transfer_ids: Arc::new(Mutex::new(HashSet::new())),
                    local_delivery: Some(local_delivery.clone()),
                    local_resume: None,
                })
            }
        })),
        ..Default::default()
    };
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    connect_local_card_transfer_delivery(&local_delivery, &executor);
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let source_agent_id = executor
        .start_agent(
            &component.id,
            agent_key!(
                "Counter",
                format!("pending-self-transfer-{}", uuid::Uuid::new_v4())
            ),
        )
        .await?;
    let _ = get_agent_wallet_cards(&executor, &source_agent_id.agent_id).await?;

    let transfer_id = uuid::Uuid::new_v4();
    let card = registry_test_card();
    let self_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: source_agent_id.environment_id,
        agent_id: source_agent_id.agent_id,
    });
    executor
        .commit_oplog_entry_bypassing_worker_status(
            &source_agent_id.agent_id,
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_started_with_source(
                    transfer_id,
                    card.card_id(),
                    card.clone(),
                    self_holder,
                )),
            ),
        )
        .await?;

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    connect_local_card_transfer_delivery(&local_delivery, &executor);
    tokio::time::timeout(
        Duration::from_secs(30),
        get_agent_wallet_cards(&executor, &source_agent_id.agent_id),
    )
    .await
    .map_err(|_| anyhow!("pending self-transfer recovery deadlocked"))??;

    assert_eq!(recorded_transfers.lock().unwrap().len(), 1);
    let entries = executor
        .get_oplog(&source_agent_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardEventQueued(params)
                    if matches!(
                        &params.event,
                        PublicQueuedCardEvent::TransferReceived(receipt)
                            if receipt.transfer_id == transfer_id
                    )
            ))
            .count(),
        1
    );
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardTransferred(transfer)
                    if transfer.transfer_id == transfer_id
            ))
            .count(),
        1
    );
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardTransferConfirmed(transfer)
                    if transfer.transfer_id == transfer_id
            ))
            .count(),
        1
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn lost_card_transfer_response_converges_after_source_and_target_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::base_model::oplog::{PublicQueuedCardEvent, QueuedCardEvent};
    use golem_common::model::card::{AgentCardHolder, CardHolder};
    use golem_common::model::oplog::{OplogEntry, PublicOplogEntry};

    let recorded_transfers = Arc::new(Mutex::new(Vec::new()));
    let transfer_id = uuid::Uuid::new_v4();
    let lost_response_transfer_ids = Arc::new(Mutex::new(HashSet::from([transfer_id])));
    let local_delivery = Arc::new(Mutex::new(None));
    let overrides = TestExecutorOverrides {
        wrap_worker_proxy: Some(Arc::new({
            let recorded_transfers = recorded_transfers.clone();
            let lost_response_transfer_ids = lost_response_transfer_ids.clone();
            let local_delivery = local_delivery.clone();
            move |inner| {
                Arc::new(RecordingWorkerProxy {
                    inner,
                    transfers: recorded_transfers.clone(),
                    forward_transfers: true,
                    lost_response_transfer_ids: lost_response_transfer_ids.clone(),
                    local_delivery: Some(local_delivery.clone()),
                    local_resume: None,
                })
            }
        })),
        ..Default::default()
    };
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    connect_local_card_transfer_delivery(&local_delivery, &executor);
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let run_id = uuid::Uuid::new_v4();
    let source_agent_id = executor
        .start_agent(
            &component.id,
            agent_key!("Counter", format!("lost-response-source-{run_id}")),
        )
        .await?;
    let target_agent_id = executor
        .start_agent(
            &component.id,
            agent_key!("Counter", format!("lost-response-target-{run_id}")),
        )
        .await?;
    let _ = get_agent_wallet_cards(&executor, &source_agent_id.agent_id).await?;
    let _ = get_agent_wallet_cards(&executor, &target_agent_id.agent_id).await?;

    let card = registry_test_card();
    let target_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: target_agent_id.environment_id,
        agent_id: target_agent_id.agent_id,
    });
    let source_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: source_agent_id.environment_id,
        agent_id: source_agent_id.agent_id,
    });
    executor
        .commit_oplog_entry_bypassing_worker_status(
            &source_agent_id.agent_id,
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_started_with_source(
                    transfer_id,
                    card.card_id(),
                    card.clone(),
                    target_holder.clone(),
                )),
            ),
        )
        .await?;
    executor
        .commit_oplog_entry_bypassing_worker_status(
            &source_agent_id.agent_id,
            OplogEntry::card_transfer_started(
                None,
                transfer_id,
                card.card_id(),
                source_holder,
                target_holder,
                0,
            ),
        )
        .await?;

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    connect_local_card_transfer_delivery(&local_delivery, &executor);
    let first_recovery_error = get_agent_wallet_cards(&executor, &source_agent_id.agent_id)
        .await
        .expect_err("losing the target response must leave source recovery pending");
    assert!(
        format!("{first_recovery_error:#}").contains("simulated lost card-transfer response"),
        "unexpected source recovery failure: {first_recovery_error:#}"
    );
    let _ = get_agent_wallet_cards(&executor, &target_agent_id.agent_id).await?;

    let expected_transfer = RecordedCardTransfer {
        target_agent_id: target_agent_id.agent_id,
        environment_id: context.default_environment_id,
        transfer_id,
        source_card_id: card.card_id(),
        card: card.clone(),
    };
    assert_eq!(
        *recorded_transfers.lock().unwrap(),
        vec![expected_transfer.clone()],
        "the first replay retry must reach the target before its response is lost"
    );
    let source_entries = executor
        .get_oplog(&source_agent_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        source_entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardTransferConfirmed(transfer)
                    if transfer.transfer_id == transfer_id
            ))
            .count(),
        0,
        "the source must not confirm a transfer whose success response was lost"
    );
    let target_entries = executor
        .get_oplog(&target_agent_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        target_entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardEventQueued(params)
                    if matches!(
                        &params.event,
                        PublicQueuedCardEvent::TransferReceived(receipt)
                            if receipt.transfer_id == transfer_id
                    )
            ))
            .count(),
        1,
        "the target must durably retain the delivery whose response was lost"
    );
    assert_eq!(
        target_entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardTransferred(transfer)
                    if transfer.transfer_id == transfer_id
            ))
            .count(),
        1,
        "target admission must complete exactly once before both sides restart"
    );

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    connect_local_card_transfer_delivery(&local_delivery, &executor);
    let _ = get_agent_wallet_cards(&executor, &source_agent_id.agent_id).await?;
    let _ = get_agent_wallet_cards(&executor, &target_agent_id.agent_id).await?;
    assert_eq!(
        *recorded_transfers.lock().unwrap(),
        vec![expected_transfer.clone(), expected_transfer],
        "source recovery must retry the exact durable transfer payload"
    );

    let source_entries = executor
        .get_oplog(&source_agent_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        source_entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardEventQueued(params)
                    if matches!(
                        &params.event,
                        PublicQueuedCardEvent::TransferStarted(transfer)
                            if transfer.transfer_id == transfer_id
                    )
            ))
            .count(),
        1
    );
    assert_eq!(
        source_entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardTransferStarted(transfer)
                    if transfer.transfer_id == transfer_id
            ))
            .count(),
        1
    );
    assert_eq!(
        source_entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardTransferConfirmed(transfer)
                    if transfer.transfer_id == transfer_id
            ))
            .count(),
        1
    );
    let target_entries = executor
        .get_oplog(&target_agent_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        target_entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardEventQueued(params)
                    if matches!(
                        &params.event,
                        PublicQueuedCardEvent::TransferReceived(receipt)
                            if receipt.transfer_id == transfer_id
                    )
            ))
            .count(),
        1
    );
    assert_eq!(
        target_entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardTransferred(transfer)
                    if transfer.transfer_id == transfer_id
            ))
            .count(),
        1
    );

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    connect_local_card_transfer_delivery(&local_delivery, &executor);
    let _ = get_agent_wallet_cards(&executor, &source_agent_id.agent_id).await?;
    let _ = get_agent_wallet_cards(&executor, &target_agent_id.agent_id).await?;
    assert_eq!(
        recorded_transfers.lock().unwrap().len(),
        2,
        "the confirmed source transfer must remain terminal on later replay"
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn interruption(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Clocks", "interruption-1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // Warmup: ensure the agent constructor has completed before we invoke the
    // long-running function we intend to interrupt.
    executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await?;

    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let fiber = tokio::spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(
                    &component_clone,
                    &agent_id_clone,
                    "interruption",
                    data_value!(),
                )
                .await
        }
        .in_current_span(),
    );

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(10))
        .await?;

    executor.interrupt(&worker_id).await?;
    let result = fiber.await?;

    drop(executor);

    assert!(result.is_err());
    let err_msg = format!("{}", result.err().unwrap());
    assert!(err_msg.contains("Interrupted via the Golem API"));
    Ok(())
}

/// Shard-assignment recovery must not acknowledge an assignment whose activations failed.
///
/// Recovery resolves each running worker's identity and metadata while enumerating the shard,
/// then resolves its identity again when the worker is activated. This fails the activation read
/// only, so enumeration succeeds and activation does not. The assignment must fail - the shard
/// manager retries a failed one, whereas a worker skipped here would stay stopped, unrecorded,
/// until an unrelated invocation happened to arrive - and the retry, once storage is back, must
/// restart the worker.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn shard_assignment_fails_when_a_recovered_worker_cannot_be_activated(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::shardmanager::{ShardEpochEntry, ShardId};
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        AssignShardsRequest, RevokeShardsRequest, assign_shards_response, revoke_shards_response,
    };
    use golem_worker_executor::storage::keyvalue::KeyValueStorageError;
    use golem_worker_executor::storage::keyvalue::fault_injecting::{
        FaultInjectingKeyValueStorage, KeyValueStorageFaults,
    };

    let context = TestContext::new(last_unique_id);
    let faults = KeyValueStorageFaults::default();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_key_value_storage: Some(Arc::new({
                let faults = faults.clone();
                move |storage| Arc::new(FaultInjectingKeyValueStorage::new(storage, faults.clone()))
            })),
            ..TestExecutorOverrides::default()
        },
    )
    .await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Clocks", "recovery-activation-fails");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let owned_agent_id = worker_id.clone();

    // A long invocation keeps the worker Running, which is what puts it in the recovery index.
    executor
        .invoke_agent(&component, &agent_id, "sleep_for", data_value!(60.0f64))
        .await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(10))
        .await?;

    let shard = ShardId { value: 0 };
    let mut client = executor.client.clone();
    let revoked = client
        .revoke_shards(RevokeShardsRequest {
            shard_ids: vec![shard],
            revision: 1,
            incarnation_id: TEST_SHARD_MANAGER.to_string(),
            executor_count: 1,
        })
        .await?
        .into_inner();
    assert!(matches!(
        revoked.result,
        Some(revoke_shards_response::Result::Success(_))
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.worker_is_loaded(&owned_agent_id).await {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("worker remained loaded after its shard was revoked"))?;
    // Retire the unloaded shell as the idle-expiry sweep would, so activation must reconstruct the
    // worker and load its metadata. This is also the shape of an executor restart.
    executor.retire_unloaded_worker(&owned_agent_id).await?;
    assert!(!executor.worker_is_cached(&owned_agent_id).await);

    // Enumeration resolves the worker's identity, then loads its metadata (which resolves the
    // identity again); activation resolves it once more. Fail the activation read.
    faults.fail_after(
        "read_cached_agent_mode",
        2,
        1,
        KeyValueStorageError::Other("injected: key-value storage unavailable".to_string()),
    );
    let assigned = client
        .assign_shards(AssignShardsRequest {
            executor_count: 1,
            shard_epochs: vec![ShardEpochEntry {
                shard_id: Some(shard),
                epoch: 0,
            }],
            number_of_shards: 1,
            revision: 2,
            incarnation_id: TEST_SHARD_MANAGER.to_string(),
        })
        .await?
        .into_inner();
    let failure = match assigned.result {
        Some(assign_shards_response::Result::Failure(failure)) => format!("{failure:?}"),
        other => panic!("an assignment whose activation failed was acknowledged: {other:?}"),
    };
    assert!(
        failure.contains("failed to restart") && failure.contains("injected"),
        "the assignment failed for a different reason: {failure}"
    );
    assert!(!executor.worker_is_loaded(&owned_agent_id).await);

    // Storage is back: the retried assignment restarts the worker.
    faults.clear();
    let assigned = client
        .assign_shards(AssignShardsRequest {
            executor_count: 1,
            shard_epochs: vec![ShardEpochEntry {
                shard_id: Some(shard),
                epoch: 0,
            }],
            number_of_shards: 1,
            revision: 3,
            incarnation_id: TEST_SHARD_MANAGER.to_string(),
        })
        .await?
        .into_inner();
    assert!(
        matches!(
            assigned.result,
            Some(assign_shards_response::Result::Success(_))
        ),
        "{:?}",
        assigned.result
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        while !executor.worker_is_loaded(&owned_agent_id).await {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("worker was not restarted by the retried assignment"))?;

    drop(client);
    drop(executor);
    Ok(())
}

/// A guest invocation exceeding the configured `limits.max_invocation_duration` is aborted and
/// fails like a trap: no invocation-finished marker is written and normal retry handling
/// applies. With a single-attempt retry policy the worker ends up `Failed` and the awaiting
/// client observes the timeout error.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn max_invocation_duration_aborts_long_running_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.limits.max_invocation_duration = Some(Duration::from_secs(2));
            config.retry = RetryConfig {
                max_attempts: 1,
                min_delay: Duration::from_millis(10),
                max_delay: Duration::from_millis(10),
                multiplier: 1.0,
                max_jitter_factor: None,
            };
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Clocks", "max-invocation-duration-1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // An invocation well under the limit succeeds normally.
    executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await?;

    // `interruption` sleeps for ~10 seconds in 100ms steps, well over the 2s limit.
    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "interruption", data_value!())
        .await;

    assert!(result.is_err());
    let err_msg = format!("{}", result.err().unwrap());
    assert!(
        err_msg.contains("maximum invocation duration"),
        "Expected the max invocation duration error, got: {err_msg}"
    );

    executor
        .wait_for_status(&worker_id, AgentStatus::Failed, Duration::from_secs(10))
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn delete_interrupts_long_rpc_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc)
        .store()
        .await?;
    let unique_id = context.redis_prefix();
    let agent_id = agent_key!("TestAgent", unique_id);
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    executor
        .invoke_agent(
            &component,
            &agent_id,
            "longRpcCall",
            data_value!(600000f64), // 10 minutes
        )
        .await?;

    tokio::time::sleep(Duration::from_secs(10)).await;
    executor.delete_worker(&worker_id).await?;

    let metadata = executor.get_worker_metadata(&worker_id).await;
    assert!(metadata.is_err());

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn simulated_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Clocks", "simulated-crash-1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let mut rx = executor.capture_output(&worker_id).await?;

    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let fiber = tokio::spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(
                    &component_clone,
                    &agent_id_clone,
                    "interruption",
                    data_value!(),
                )
                .await
        }
        .in_current_span(),
    );

    tokio::time::sleep(Duration::from_secs(5)).await;

    let _ = executor.simulated_crash(&worker_id).await;
    let result = fiber.await?;

    let mut events = vec![];
    rx.recv_many(&mut events, 100).await;
    drop(executor);

    assert!(
        result.is_ok(),
        "Expected successful result after simulated crash recovery, got: {:?}",
        result.err()
    );
    assert_eq!(
        stdout_events(events.into_iter()),
        vec!["Starting interruption test\n"]
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn shopping_cart_example(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let repo_id = agent_key!("Repository", "test-repo");
    let worker_id = executor.start_agent(&component.id, repo_id.clone()).await?;

    executor
        .invoke_and_await_agent(
            &component,
            &repo_id,
            "add",
            data_value!("G1000", "Golem T-Shirt M"),
        )
        .await?;

    executor
        .invoke_and_await_agent(
            &component,
            &repo_id,
            "add",
            data_value!("G1001", "Golem Cloud Subscription 1y"),
        )
        .await?;

    executor
        .invoke_and_await_agent(
            &component,
            &repo_id,
            "add",
            data_value!("G1002", "Mud Golem"),
        )
        .await?;

    executor
        .invoke_and_await_agent(
            &component,
            &repo_id,
            "add",
            data_value!("G1002", "Mud Golem"),
        )
        .await?;

    let contents = executor
        .invoke_and_await_agent(&component, &repo_id, "list", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let contents_value = contents
        .into_return_value()
        .expect("Expected a single return value");

    assert_eq!(
        contents_value,
        SchemaValue::List {
            elements: vec![
                SchemaValue::Record {
                    fields: vec![
                        SchemaValue::String("G1000".to_string()),
                        SchemaValue::String("Golem T-Shirt M".to_string()),
                        SchemaValue::U64(1),
                    ],
                },
                SchemaValue::Record {
                    fields: vec![
                        SchemaValue::String("G1001".to_string()),
                        SchemaValue::String("Golem Cloud Subscription 1y".to_string()),
                        SchemaValue::U64(1),
                    ],
                },
                SchemaValue::Record {
                    fields: vec![
                        SchemaValue::String("G1002".to_string()),
                        SchemaValue::String("Mud Golem".to_string()),
                        SchemaValue::U64(2),
                    ],
                },
            ],
        }
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn dynamic_worker_creation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Environment", "dynamic-worker-creation-1");

    let args = executor
        .invoke_and_await_agent(&component, &agent_id, "get_arguments", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    let env = executor
        .invoke_and_await_agent(&component, &agent_id, "get_environment", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    let agent_key = agent_id.to_string();
    let worker_agent_id = crate::agent::keyed_agent_id(component.environment_id, &agent_id)
        .agent_id
        .to_string();
    assert_eq!(
        args,
        SchemaValue::Result(ResultValuePayload::Ok {
            value: Some(Box::new(SchemaValue::List { elements: vec![] }))
        })
    );
    assert_eq!(
        env,
        SchemaValue::Result(ResultValuePayload::Ok {
            value: Some(Box::new(SchemaValue::List {
                elements: vec![
                    SchemaValue::Tuple {
                        elements: vec![
                            SchemaValue::String("GOLEM_AGENT_ID".to_string()),
                            SchemaValue::String(worker_agent_id),
                        ],
                    },
                    SchemaValue::Tuple {
                        elements: vec![
                            SchemaValue::String("GOLEM_AGENT_KEY".to_string()),
                            SchemaValue::String(agent_key),
                        ],
                    },
                    SchemaValue::Tuple {
                        elements: vec![
                            SchemaValue::String("GOLEM_COMPONENT_REVISION".to_string()),
                            SchemaValue::String("0".to_string()),
                        ],
                    },
                    SchemaValue::Tuple {
                        elements: vec![
                            SchemaValue::String("GOLEM_AGENT_TYPE".to_string()),
                            SchemaValue::String("Environment".to_string()),
                        ],
                    },
                ],
            }))
        })
    );
    Ok(())
}

fn get_env_result_from_value(env: SchemaValue) -> HashMap<String, String> {
    match env {
        SchemaValue::Result(ResultValuePayload::Ok { value: Some(inner) }) => match *inner {
            SchemaValue::List { elements: items } => {
                let pairs = items
                    .into_iter()
                    .filter_map(|item| match item {
                        SchemaValue::Tuple { elements: values } if values.len() == 2 => {
                            let mut iter = values.into_iter();
                            match (iter.next(), iter.next()) {
                                (
                                    Some(SchemaValue::String(key)),
                                    Some(SchemaValue::String(value)),
                                ) => Some((key, value)),
                                _ => None,
                            }
                        }
                        _ => None,
                    })
                    .collect::<Vec<(String, String)>>();
                HashMap::from_iter(pairs)
            }
            _ => panic!("Unexpected result value"),
        },
        _ => panic!("Unexpected result value"),
    }
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn ephemeral_worker_creation_with_name_is_not_persistent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("EphemeralCounter", "test");

    let _ = executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?
        .into_typed::<u32>()?;

    drop(executor);

    assert_eq!(result, 1);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn promise(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    // The executor checks a blocked guest for suspension after `wait_suspend_grace` and then
    // every `wait_suspend_check_interval`. The default interval equals the wait for Suspended
    // below, so a guest that blocks after the first check would never suspend in time.
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
            })),
            ..Default::default()
        },
    )
    .await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let agent_id = agent_key!("GolemHostApi", "promise-1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let promise_id_value = executor
        .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    let promise_data = crate::raw_params(vec![promise_id_value.clone()]);

    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let promise_data_clone = promise_data.clone();

    let mut fiber = tokio::spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(
                    &component_clone,
                    &agent_id_clone,
                    "await_promise",
                    promise_data_clone,
                )
                .await
        }
        .in_current_span(),
    );

    info!("Waiting for worker to be suspended on promise");

    tokio::select! {
        result = &mut fiber => {
            let invoke_result = result??;
            return Err(anyhow!("await_promise returned immediately instead of suspending: {:?}", invoke_result));
        }
        status = executor.wait_for_status(&worker_id, AgentStatus::Suspended, Duration::from_secs(10)) => {
            status?;
        }
    }

    info!("Completing promise to resume worker");

    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &promise_id_from_value(&promise_id_value),
            vec![42],
        )
        .await?;

    let result = fiber.await??;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let result_value = result
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;
    assert_eq!(
        result_value,
        SchemaValue::List {
            elements: vec![SchemaValue::U8(42)]
        }
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn promise_of_a_deleted_incarnation_does_not_reach_the_recreated_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_worker_executor::services::promise::promise_namespace_of;
    use golem_worker_executor::storage::keyvalue::{KeyValueStorage, KeyValueStorageLabelledApi};

    let context = TestContext::new(last_unique_id);
    let storage: Arc<std::sync::Mutex<Option<Arc<dyn KeyValueStorage + Send + Sync>>>> =
        Arc::default();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
            })),
            wrap_key_value_storage: Some(Arc::new({
                let storage = storage.clone();
                move |inner| {
                    *storage.lock().unwrap() = Some(inner.clone());
                    inner
                }
            })),
            ..Default::default()
        },
    )
    .await?;
    let storage = storage
        .lock()
        .unwrap()
        .clone()
        .expect("the executor uses key-value storage");

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let agent_id = agent_key!("GolemHostApi", "promise-incarnations");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let old_promise_value = executor
        .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;
    let old_promise_id = promise_id_from_value(&old_promise_value);
    // A completed promise has both its pending and its completed row.
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &old_promise_id,
            vec![0],
        )
        .await?;
    let old_namespace = promise_namespace_of(&worker_id, old_promise_id.fingerprint);
    assert!(
        !storage
            .with("test", "keys")
            .keys(old_namespace.clone())
            .await
            .map_err(|e| anyhow!(e))?
            .is_empty()
    );

    executor.delete_worker(&worker_id).await?;
    assert_eq!(
        storage
            .with("test", "keys")
            .keys(old_namespace)
            .await
            .map_err(|e| anyhow!(e))?,
        Vec::<String>::new(),
        "delete must remove the deleted incarnation's promises"
    );

    // Before any re-creation, the deleted incarnation's promise is gone from storage.
    let error = executor
        .complete_promise(
            &executor.context.default_environment_id,
            &old_promise_id,
            vec![1],
        )
        .await
        .expect_err("completing a promise of a deleted agent must fail");
    assert!(
        format!("{error:?}").contains("PromiseNotFound"),
        "unexpected error: {error:?}"
    );

    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let new_promise_value = executor
        .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;
    let new_promise_id = promise_id_from_value(&new_promise_value);
    assert_eq!(new_promise_id.agent_id, old_promise_id.agent_id);
    assert_ne!(new_promise_id.fingerprint, old_promise_id.fingerprint);

    // The new incarnation restarts its oplog, so its promises can reuse the deleted
    // incarnation's oplog indexes. An ID that differs from the new promise only in the
    // fingerprint must not reach it.
    let colliding_promise_id = PromiseId {
        fingerprint: old_promise_id.fingerprint,
        ..new_promise_id.clone()
    };
    for promise_id in [&old_promise_id, &colliding_promise_id] {
        let error = executor
            .complete_promise(
                &executor.context.default_environment_id,
                promise_id,
                vec![1],
            )
            .await
            .expect_err("an old incarnation's promise ID must not complete the new promise");
        assert!(
            format!("{error:?}").contains("PromiseNotFound"),
            "unexpected error for {promise_id}: {error:?}"
        );
    }

    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let mut fiber = tokio::spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(
                    &component_clone,
                    &agent_id_clone,
                    "await_promise",
                    crate::raw_params(vec![new_promise_value]),
                )
                .await
        }
        .in_current_span(),
    );
    tokio::select! {
        result = &mut fiber => {
            return Err(anyhow!("the new promise was not pending: {:?}", result??));
        }
        status = executor.wait_for_status(&worker_id, AgentStatus::Suspended, Duration::from_secs(10)) => {
            status?;
        }
    }
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &new_promise_id,
            vec![2],
        )
        .await?;
    assert_eq!(
        fiber.await??.into_return_value(),
        Some(SchemaValue::List {
            elements: vec![SchemaValue::U8(2)]
        })
    );

    // The new incarnation cannot await the old incarnation's promise either.
    let error = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "await_promise",
            crate::raw_params(vec![old_promise_value]),
        )
        .await
        .expect_err("awaiting the old promise ID must fail");
    assert!(
        format!("{error:?}").contains("not created by the current agent"),
        "unexpected error: {error:?}"
    );

    Ok(())
}

/// Agent deletion and an ordinary completion of one of the deleted incarnation's promises race.
/// The completion is paused between its check that the promise exists and its write of the
/// result. Deletion must not remove the incarnation's promises while that write is outstanding:
/// the write would then land after the removal and leave a row that nothing removes.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn promise_completion_racing_agent_deletion_leaves_no_row_of_the_deleted_incarnation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_worker_executor::services::promise::promise_namespace_of;
    use golem_worker_executor::storage::keyvalue::fault_injecting::{
        FaultInjectingKeyValueStorage, KeyValueStorageFaults,
    };
    use golem_worker_executor::storage::keyvalue::{KeyValueStorage, KeyValueStorageLabelledApi};

    struct DurableStateRemovalReached(Arc<tokio::sync::Notify>);

    #[async_trait]
    impl WorkerDeletionHook for DurableStateRemovalReached {
        async fn before_stage(
            &self,
            _owned_agent_id: &OwnedAgentId,
            stage: WorkerDeletionStage,
        ) -> Result<(), WorkerExecutorError> {
            if stage == WorkerDeletionStage::DurableStateRemoved {
                self.0.notify_one();
            }
            Ok(())
        }
    }

    let context = TestContext::new(last_unique_id);
    let faults = KeyValueStorageFaults::default();
    let storage: Arc<Mutex<Option<Arc<dyn KeyValueStorage + Send + Sync>>>> = Arc::default();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_key_value_storage: Some(Arc::new({
                let faults = faults.clone();
                let storage = storage.clone();
                move |inner| {
                    *storage.lock().unwrap() = Some(inner.clone());
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, faults.clone()))
                }
            })),
            ..Default::default()
        },
    )
    .await?;
    let storage = storage
        .lock()
        .unwrap()
        .clone()
        .expect("the executor uses key-value storage");
    let removal_reached = Arc::new(tokio::sync::Notify::new());
    executor.set_worker_deletion_hook(Arc::new(DurableStateRemovalReached(
        removal_reached.clone(),
    )));

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("GolemHostApi", "promise-completion-racing-delete");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let old_promise_id = promise_id_from_value(
        &executor
            .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
            .await?
            .into_return_value()
            .ok_or_else(|| anyhow!("expected return value"))?,
    );
    let old_namespace = promise_namespace_of(&worker_id, old_promise_id.fingerprint);

    // A completion first checks that the promise exists, then writes its result; both storage
    // calls are labelled `complete`. The first gate lets the check through and arms the second,
    // which holds the write.
    let check = faults.pause_next("complete");
    let mut completion = tokio::spawn({
        let executor = executor.clone();
        let promise_id = old_promise_id.clone();
        async move {
            executor
                .complete_promise(
                    &executor.context.default_environment_id,
                    &promise_id,
                    vec![1],
                )
                .await
        }
        .in_current_span()
    });
    check.entered().await;
    let write = faults.pause_next("complete");
    check.release();
    tokio::select! {
        _ = write.entered() => {}
        result = &mut completion => bail!("the completion did not reach its write: {result:?}"),
    }

    let mut deletion = tokio::spawn({
        let executor = executor.clone();
        let worker_id = worker_id.clone();
        async move { executor.delete_worker(&worker_id).await }.in_current_span()
    });
    removal_reached.notified().await;
    // Deletion now removes the incarnation's durable state, promises included. It must wait for
    // the paused write; the bound only ends the wait for a deletion that must not finish.
    let early_deletion = tokio::time::timeout(Duration::from_secs(3), &mut deletion).await;
    let deletion_finished_during_write = early_deletion.is_ok();
    write.release();
    let completion = completion.await?;
    match early_deletion {
        Ok(deletion) => deletion??,
        Err(_) => deletion.await??,
    }

    assert_eq!(
        storage
            .with("test", "keys")
            .keys(old_namespace.clone())
            .await
            .map_err(|e| anyhow!(e))?,
        Vec::<String>::new(),
        "no promise row of the deleted incarnation may remain"
    );
    assert!(
        !deletion_finished_during_write,
        "deletion finished while a completion was between its check and its write"
    );
    completion?;

    // The re-created agent's promise is untouched by the deleted incarnation's completion.
    executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let new_promise_id = promise_id_from_value(
        &executor
            .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
            .await?
            .into_return_value()
            .ok_or_else(|| anyhow!("expected return value"))?,
    );
    assert_ne!(new_promise_id.fingerprint, old_promise_id.fingerprint);
    assert_eq!(
        storage
            .with("test", "keys")
            .keys(promise_namespace_of(&worker_id, new_promise_id.fingerprint))
            .await
            .map_err(|e| anyhow!(e))?
            .len(),
        1,
        "the re-created agent's promise must be pending and uncompleted"
    );
    assert_eq!(
        storage
            .with("test", "keys")
            .keys(old_namespace)
            .await
            .map_err(|e| anyhow!(e))?,
        Vec::<String>::new()
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn p3_promise_suspend_survives_executor_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let agent_id = agent_key!("GolemHostApi", "p3-promise-restart");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let promise_id_value = executor
        .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    let promise_data = crate::raw_params(vec![promise_id_value.clone()]);
    let await_key = IdempotencyKey::fresh();

    executor
        .invoke_agent_with_key(
            &component,
            &agent_id,
            &await_key,
            "await_promise",
            promise_data.clone(),
        )
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, Duration::from_secs(10))
        .await?;

    drop(executor);
    let executor = start(deps, &context).await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, Duration::from_secs(10))
        .await?;

    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &promise_id_from_value(&promise_id_value),
            vec![42],
        )
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(10))
        .await?;

    let result = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &await_key,
            "await_promise",
            promise_data,
        )
        .await?;

    let result_value = result
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;
    assert_eq!(
        result_value,
        SchemaValue::List {
            elements: vec![SchemaValue::U8(42)]
        }
    );

    Ok(())
}

fn promise_id_from_value(value: &SchemaValue) -> PromiseId {
    PromiseId::from_value(value).expect("expected a promise ID returned by the guest")
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn get_workers_from_worker(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let agent_id1 = agent_key!("GolemHostApi", "worker-3");
    let worker_id1 = executor
        .start_agent(&component.id, agent_id1.clone())
        .await?;

    let agent_id2 = agent_key!("GolemHostApi", "worker-4");
    let worker_id2 = executor
        .start_agent(&component.id, agent_id2.clone())
        .await?;

    async fn get_check(
        component: &ComponentDto,
        caller_agent_id: &golem_common::model::agent::ParsedAgentKey,
        name_filter: Option<String>,
        expected_count: usize,
        executor: &TestWorkerExecutor,
    ) -> anyhow::Result<()> {
        let agent_type_value = SchemaValue::String("GolemHostApi".to_string());

        let filter_value = SchemaValue::Option {
            inner: name_filter.map(|name| {
                Box::new(SchemaValue::Record {
                    fields: vec![SchemaValue::List {
                        elements: vec![SchemaValue::Record {
                            fields: vec![SchemaValue::List {
                                elements: vec![SchemaValue::Variant(VariantValuePayload {
                                    case: 0,
                                    payload: Some(Box::new(SchemaValue::Record {
                                        fields: vec![
                                            // `string-filter-comparator` is a WIT
                                            // `enum`; `equal` is case 0.
                                            SchemaValue::Enum { case: 0 },
                                            SchemaValue::String(name),
                                        ],
                                    })),
                                })],
                            }],
                        }],
                    }],
                })
            }),
        };

        let params = crate::raw_params(vec![
            agent_type_value,
            filter_value,
            SchemaValue::Bool(true),
        ]);

        let result = executor
            .invoke_and_await_agent(component, caller_agent_id, "get_workers", params)
            .await?;

        let result_value = result
            .into_return_value()
            .ok_or_else(|| anyhow!("expected return value"))?;

        match result_value {
            SchemaValue::List { elements: list } => {
                assert_eq!(list.len(), expected_count);
            }
            _ => {
                panic!("unexpected");
            }
        }
        Ok(())
    }
    get_check(&component, &agent_id1, None, 2, &executor).await?;
    get_check(
        &component,
        &agent_id2,
        Some("GolemHostApi(\"worker-3\")".to_string()),
        1,
        &executor,
    )
    .await?;

    executor.check_oplog_is_queryable(&worker_id1).await?;
    executor.check_oplog_is_queryable(&worker_id2).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn malformed_worker_enumeration_cursor_returns_domain_failure(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::worker::Cursor;
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        GetWorkersMetadataRequest, get_workers_metadata_response,
    };

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let response = executor
        .client
        .clone()
        .get_workers_metadata(GetWorkersMetadataRequest {
            type_id: 1,
            environment_id: Some(context.default_environment_id.into()),
            filter: None,
            cursor: Some(Cursor {
                value: "not-a-valid-cursor".to_string(),
            }),
            count: 1,
            precise: false,
            page_scan: None,
            auth_ctx: Some(executor.auth_ctx().into()),
        })
        .await?
        .into_inner();

    match response.result {
        Some(get_workers_metadata_response::Result::Failure(error)) => {
            let error: WorkerExecutorError = error.try_into().map_err(anyhow::Error::msg)?;
            assert!(matches!(error, WorkerExecutorError::InvalidRequest { .. }));
        }
        other => panic!("expected InvalidRequest domain failure, got {other:?}"),
    }

    Ok(())
}

#[derive(Clone)]
struct CountingWorkerEnumerationService {
    inner: Arc<dyn WorkerEnumerationService>,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl WorkerEnumerationService for CountingWorkerEnumerationService {
    async fn get(
        &self,
        environment_id: &EnvironmentId,
        type_id: golem_common::model::type_id::TypeId,
        filter: Option<AgentFilter>,
        cursor: ScanCursor,
        count: u64,
        precise: bool,
        page_scan: Option<golem_common::model::PageScanRequest>,
    ) -> Result<
        golem_worker_executor::services::worker_enumeration::AgentListing,
        WorkerExecutorError,
    > {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner
            .get(
                environment_id,
                type_id,
                filter,
                cursor,
                count,
                precise,
                page_scan,
            )
            .await
    }
}

async fn wait_for_enumeration_before_promise(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    after: OplogIndex,
) -> anyhow::Result<()> {
    loop {
        let oplog = executor.get_oplog(worker_id, after).await?;
        let invocation_start = oplog.iter().find_map(|entry| {
            matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_))
                .then_some(entry.oplog_index)
        });
        if let Some(invocation_start) = invocation_start {
            if oplog.iter().any(|entry| {
                entry.oplog_index > invocation_start
                    && matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
            }) {
                return Err(anyhow!(
                    "enumeration invocation finished before reaching the promise wait"
                ));
            }
            let enumeration_start = oplog.iter().find_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(start)
                    if entry.oplog_index > invocation_start
                        && start.function_name == "golem::api::get-agents::get-next" =>
                {
                    Some(entry.oplog_index)
                }
                _ => None,
            });
            if let Some(enumeration_start) = enumeration_start {
                let enumeration_end = oplog.iter().find_map(|entry| match &entry.entry {
                    PublicOplogEntry::End(end) if end.start_index == enumeration_start => {
                        Some(entry.oplog_index)
                    }
                    _ => None,
                });
                if let Some(enumeration_end) = enumeration_end {
                    let promise_start = oplog.iter().find_map(|entry| match &entry.entry {
                        PublicOplogEntry::Start(start)
                            if entry.oplog_index > enumeration_end
                                && start.function_name == "golem::api::get_promise_result" =>
                        {
                            Some(entry.oplog_index)
                        }
                        _ => None,
                    });
                    if let Some(promise_start) = promise_start {
                        let settled = oplog.iter().any(|entry| match &entry.entry {
                            PublicOplogEntry::End(end) => end.start_index == promise_start,
                            PublicOplogEntry::Cancelled(cancelled) => {
                                cancelled.start_index == promise_start
                            }
                            _ => false,
                        });
                        if !settled {
                            return Ok(());
                        }
                    }
                }
            }
        }
        tokio::task::yield_now().await;
    }
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn get_workers_opaque_cursor_replays_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let enumeration_calls = Arc::new(AtomicUsize::new(0));
    let wrap_calls = enumeration_calls.clone();
    let overrides = TestExecutorOverrides {
        wrap_worker_enumeration_service: Some(Arc::new(move |inner| {
            Arc::new(CountingWorkerEnumerationService {
                inner,
                calls: wrap_calls.clone(),
            })
        })),
        ..TestExecutorOverrides::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let caller = agent_key!("GolemHostApi", "opaque-cursor-replay");
    let caller_id = executor.start_agent(&component.id, caller.clone()).await?;

    let mut expected_ids = HashSet::from([caller_id.agent_id.to_string()]);
    for index in 0..50 {
        let target = agent_key!("GolemHostApi", format!("opaque-cursor-target-{index}"));
        let target_id = executor.start_agent(&component.id, target).await?;
        expected_ids.insert(target_id.agent_id.to_string());
    }

    let promise_id_value = executor
        .invoke_and_await_agent(&component, &caller, "create_promise", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected promise id"))?;
    let agent_type_value = SchemaValue::String("GolemHostApi".to_string());
    let params = crate::raw_params(vec![agent_type_value, promise_id_value.clone()]);
    let resumed_params = params.clone();
    let invocation_key = IdempotencyKey::fresh();
    let before_invocation = executor
        .get_oplog(&caller_id, OplogIndex::INITIAL)
        .await?
        .last()
        .map_or(OplogIndex::INITIAL, |entry| entry.oplog_index.next());
    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let caller_clone = caller.clone();
    let key_clone = invocation_key.clone();
    let mut pending_invocation =
        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            executor_clone
                .invoke_and_await_agent_with_key(
                    &component_clone,
                    &caller_clone,
                    &key_clone,
                    "get_agents_across_promise",
                    params,
                )
                .await
        }));
    tokio::select! {
        biased;
        result = &mut pending_invocation => {
            return Err(anyhow!("enumeration returned before the promise was completed: {:?}", result??));
        }
        checkpoint = wait_for_enumeration_before_promise(&executor, &caller_id, before_invocation) => {
            checkpoint?;
        }
    }
    assert_eq!(enumeration_calls.load(Ordering::SeqCst), 1);
    pending_invocation.abort();
    assert!(
        pending_invocation
            .await
            .expect_err("pending invocation should be cancelled")
            .is_cancelled()
    );

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &promise_id_from_value(&promise_id_value),
            Vec::new(),
        )
        .await?;
    let pages = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &invocation_key,
            "get_agents_across_promise",
            resumed_params,
        )
        .await?
        .into_typed::<Result<Vec<Vec<String>>, String>>()?
        .map_err(anyhow::Error::msg)?;

    assert_eq!(pages.len(), 2);
    assert_eq!(pages[0].len(), 50);
    assert_eq!(pages[1].len(), 1);
    let first_page: HashSet<_> = pages[0].iter().cloned().collect();
    let second_page: HashSet<_> = pages[1].iter().cloned().collect();
    assert!(first_page.is_disjoint(&second_page));
    assert_eq!(
        first_page
            .union(&second_page)
            .cloned()
            .collect::<HashSet<_>>(),
        expected_ids
    );
    assert_eq!(enumeration_calls.load(Ordering::SeqCst), 2);
    executor.check_oplog_is_queryable(&caller_id).await?;

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn get_metadata_from_worker(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let agent_id1 = agent_key!("GolemHostApi", "worker-1");
    let worker_id1 = executor
        .start_agent(&component.id, agent_id1.clone())
        .await?;

    let agent_id2 = agent_key!("GolemHostApi", "worker-2");
    let worker_id2 = executor
        .start_agent(&component.id, agent_id2.clone())
        .await?;

    fn get_agent_id_schema_value(agent_id: &OwnedAgentId) -> SchemaValue {
        SchemaValue::Record {
            fields: vec![SchemaValue::Uuid(agent_id.agent_id.as_uuid())],
        }
    }

    async fn get_check(
        component: &ComponentDto,
        caller_agent_id: &golem_common::model::agent::ParsedAgentKey,
        caller_worker_id: &OwnedAgentId,
        other_worker_id: &OwnedAgentId,
        executor: &TestWorkerExecutor,
    ) -> anyhow::Result<()> {
        let agent_id_val1 = get_agent_id_schema_value(caller_worker_id);

        let result = executor
            .invoke_and_await_agent(component, caller_agent_id, "get_self_uri", data_value!())
            .await?;

        let result_value = result
            .into_return_value()
            .ok_or_else(|| anyhow!("expected return value"))?;

        match result_value {
            SchemaValue::Record { fields: values } if !values.is_empty() => {
                let id_val = values.first().unwrap();
                assert_eq!(agent_id_val1, *id_val);
            }
            _ => {
                panic!("unexpected");
            }
        }

        let agent_id_schema_val2 = get_agent_id_schema_value(other_worker_id);

        let params = crate::raw_params(vec![agent_id_schema_val2.clone()]);

        let result = executor
            .invoke_and_await_agent(component, caller_agent_id, "get_worker_metadata", params)
            .await?;

        let result_value = result
            .into_return_value()
            .ok_or_else(|| anyhow!("expected return value"))?;

        match result_value {
            SchemaValue::Option { inner: value } if value.is_some() => {
                let result = *value.unwrap();
                match result {
                    SchemaValue::Record { fields: values } if !values.is_empty() => {
                        let id_val = values.first().unwrap();
                        assert_eq!(agent_id_schema_val2, *id_val);
                    }
                    _ => {
                        panic!("unexpected");
                    }
                }
            }
            _ => {
                panic!("unexpected");
            }
        }
        Ok(())
    }

    get_check(&component, &agent_id1, &worker_id1, &worker_id2, &executor).await?;
    get_check(&component, &agent_id2, &worker_id2, &worker_id1, &executor).await?;

    executor.check_oplog_is_queryable(&worker_id1).await?;
    executor.check_oplog_is_queryable(&worker_id2).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn invoking_with_same_idempotency_key_is_idempotent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::PublicAgentInvocation;
    use golem_common::model::{IdempotencyScope, OwnedInvocationId};

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let repo_id = agent_key!("Repository", "test-repo-2");
    let worker_id = executor.start_agent(&component.id, repo_id.clone()).await?;

    let idempotency_key = IdempotencyKey::fresh();
    let scope = executor.idempotency_scope().unwrap();
    assert!(matches!(scope, IdempotencyScope::Pair { .. }));
    let final_key = OwnedInvocationId::external(
        worker_id.agent_id,
        executor.get_worker_metadata(&worker_id).await?.fingerprint,
        "add",
        Some(scope),
        Some(&idempotency_key),
    )
    .id();
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &repo_id,
            &idempotency_key,
            "add",
            data_value!("G1000", "Golem T-Shirt M"),
        )
        .await?;

    executor
        .invoke_and_await_agent_with_key(
            &component,
            &repo_id,
            &idempotency_key,
            "add",
            data_value!("G1000", "Golem T-Shirt M"),
        )
        .await?;

    let conflict = executor
        .invoke_and_await_agent_with_key(
            &component,
            &repo_id,
            &idempotency_key,
            "add",
            data_value!("G1000", "Changed description"),
        )
        .await
        .expect_err("changed input must not reuse the accepted invocation");
    assert!(
        conflict.to_string().contains("IdempotencyConflict:"),
        "{conflict}"
    );
    let starts = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?
        .into_iter().filter(|entry| matches!(&entry.entry,
            PublicOplogEntry::AgentInvocationStarted(parameters)
                if matches!(&parameters.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.invocation_id == final_key)
        )).count();
    assert_eq!(starts, 1);

    let contents = executor
        .invoke_and_await_agent(&component, &repo_id, "list", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let contents_value = contents
        .into_return_value()
        .expect("Expected a single return value");

    assert_eq!(
        contents_value,
        SchemaValue::List {
            elements: vec![SchemaValue::Record {
                fields: vec![
                    SchemaValue::String("G1000".to_string()),
                    SchemaValue::String("Golem T-Shirt M".to_string()),
                    SchemaValue::U64(1),
                ],
            }],
        }
    );
    Ok(())
}

/// One idempotency key names a different invocation for each operation and each caller scope.
/// The scope is the caller's pair, not the kind of authority, so an agent authority of the same
/// account shares the user's scope. A caller with no scope, such as the system, never
/// deduplicates by its key.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn idempotency_keys_are_scoped_by_operation_and_caller(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let counter_id = agent_key!("Counter", "idempotency-key-scopes");
    executor
        .start_agent(&component.id, counter_id.clone())
        .await?;

    let AuthCtx::User(user) = executor.auth_ctx() else {
        bail!("the test executor authenticates as a user");
    };
    let mut other_user = user.clone();
    other_user.account_id = AccountId::new();
    let other_user = executor.as_caller(AuthCtx::User(other_user));
    let same_account_agent = executor.as_caller(AuthCtx::agent_with_effective_surface(
        user.account_id,
        user.account_email.clone(),
        user.effective_surface.clone(),
    ));
    let system = executor.as_caller(AuthCtx::System);

    let key = IdempotencyKey::fresh();
    let steps = [
        (&executor, "increment", data_value!(), 1),
        (&executor, "increment", data_value!(), 1),
        (&executor, "sleep_and_increment", data_value!(0u32), 2),
        (&other_user, "increment", data_value!(), 3),
        (&same_account_agent, "increment", data_value!(), 1),
        (&system, "increment", data_value!(), 4),
        (&system, "increment", data_value!(), 5),
        (&executor, "increment", data_value!(), 1),
    ];
    for (step, (caller, method, input, expected)) in steps.into_iter().enumerate() {
        let result = caller
            .invoke_and_await_agent_with_key(&component, &counter_id, &key, method, input)
            .await?
            .into_typed::<u32>()?;
        assert_eq!(result, expected, "step {step}: {method}");
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn invoking_with_same_idempotency_key_is_idempotent_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::PublicAgentInvocation;
    use golem_common::model::{IdempotencyScope, OwnedInvocationId};

    let context = TestContext::new(last_unique_id);
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.invocation_results.recent_capacity = 2;
            config.invocation_results.bloom_bits = 128;
            config.invocation_results.bloom_hashes = 2;
            config.invocation_results.physical_index_catch_up_chunk_size = 2;
        })),
        ..TestExecutorOverrides::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let counter_id = agent_key!("Counter", "idempotency-index-after-restart");
    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;

    let mut oldest_key = None;
    for expected in 1..=32 {
        let idempotency_key = IdempotencyKey::fresh();
        let result = executor
            .invoke_and_await_agent_with_key(
                &component,
                &counter_id,
                &idempotency_key,
                "increment",
                data_value!(),
            )
            .await?
            .into_typed::<u32>()?;
        assert_eq!(result, expected);
        oldest_key.get_or_insert(idempotency_key);
    }

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    executor.resume(&worker_id, false).await?;

    let oldest_key = oldest_key.unwrap();
    let scope = executor.idempotency_scope().unwrap();
    assert!(matches!(scope, IdempotencyScope::Pair { .. }));
    let final_key = OwnedInvocationId::external(
        worker_id.agent_id,
        executor.get_worker_metadata(&worker_id).await?.fingerprint,
        "increment",
        Some(scope),
        Some(&oldest_key),
    )
    .id();
    let read_exact_before = executor.oplog_service_call_count(&worker_id.agent_id, "read_exact");
    let duplicate_result = executor
        .invoke_and_await_agent_with_key(
            &component,
            &counter_id,
            &oldest_key,
            "increment",
            data_value!(),
        )
        .await?
        .into_typed::<u32>()?;
    assert_eq!(duplicate_result, 1);
    assert!(
        executor.oplog_service_call_count(&worker_id.agent_id, "read_exact") > read_exact_before,
        "the terminal index must lead back to the accepted request for conflict detection"
    );

    let next_key = IdempotencyKey::fresh();
    let next_result = executor
        .invoke_and_await_agent_with_key(
            &component,
            &counter_id,
            &next_key,
            "increment",
            data_value!(),
        )
        .await?
        .into_typed::<u32>()?;
    assert_eq!(next_result, 33);
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let starts = oplog
        .iter().filter(|entry| matches!(&entry.entry,
            PublicOplogEntry::AgentInvocationStarted(parameters)
                if matches!(&parameters.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.invocation_id == final_key)
        )).count();
    assert_eq!(starts, 1);

    // Every terminal names the invocation that started before it, across the restart.
    let mut started_invocation_id = None;
    let mut started = 0;
    let mut finished = 0;
    for entry in &oplog {
        match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(parameters) => {
                started_invocation_id = match &parameters.invocation {
                    PublicAgentInvocation::AgentInitialization(init) => Some(init.invocation_id),
                    PublicAgentInvocation::AgentMethodInvocation(method) => {
                        Some(method.invocation_id)
                    }
                    PublicAgentInvocation::ExternalTool(tool) => Some(tool.invocation_id),
                    PublicAgentInvocation::ProcessOplogEntries(process) => {
                        Some(process.invocation_id)
                    }
                    PublicAgentInvocation::SaveSnapshot(_)
                    | PublicAgentInvocation::LoadSnapshot(_)
                    | PublicAgentInvocation::ManualUpdate(_) => None,
                };
                if started_invocation_id.is_some() {
                    started += 1;
                }
            }
            PublicOplogEntry::AgentInvocationFinished(parameters) => {
                if let Some(started_invocation_id) = &started_invocation_id {
                    assert_eq!(
                        &parameters.invocation_id, started_invocation_id,
                        "AgentInvocationFinished at {} names another invocation",
                        entry.oplog_index
                    );
                    finished += 1;
                }
            }
            _ => {}
        }
    }
    assert_eq!(
        finished, started,
        "every started invocation must finish exactly once"
    );
    assert!(oplog.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::AgentInvocationFinished(parameters)
            if parameters.invocation_id == final_key)));

    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn component_env_variables(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .with_env("Environment", vec![("FOO".to_string(), "bar".to_string())])
        .store()
        .await?;

    let agent_id = agent_key!("Environment", "component-env-variables-1");
    let agent_key = agent_id.to_string();
    let worker_agent_id = crate::agent::keyed_agent_id(component.environment_id, &agent_id)
        .agent_id
        .to_string();

    let env = executor
        .invoke_and_await_agent(&component, &agent_id, "get_environment", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    assert_eq!(
        env,
        SchemaValue::Result(ResultValuePayload::Ok {
            value: Some(Box::new(SchemaValue::List {
                elements: vec![
                    SchemaValue::Tuple {
                        elements: vec![
                            SchemaValue::String("FOO".to_string()),
                            SchemaValue::String("bar".to_string()),
                        ],
                    },
                    SchemaValue::Tuple {
                        elements: vec![
                            SchemaValue::String("GOLEM_AGENT_ID".to_string()),
                            SchemaValue::String(worker_agent_id),
                        ],
                    },
                    SchemaValue::Tuple {
                        elements: vec![
                            SchemaValue::String("GOLEM_AGENT_KEY".to_string()),
                            SchemaValue::String(agent_key),
                        ],
                    },
                    SchemaValue::Tuple {
                        elements: vec![
                            SchemaValue::String("GOLEM_COMPONENT_REVISION".to_string()),
                            SchemaValue::String("0".to_string()),
                        ],
                    },
                    SchemaValue::Tuple {
                        elements: vec![
                            SchemaValue::String("GOLEM_AGENT_TYPE".to_string()),
                            SchemaValue::String("Environment".to_string()),
                        ],
                    },
                ],
            }))
        })
    );

    Ok(())
}

/// The agent-type env and the create env cannot set the variables that Golem sets, but
/// `GOLEM_WORKER_NAME` and `GOLEM_COMPONENT_ID` are ordinary variables.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn an_env_cannot_override_the_variables_that_golem_sets(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .with_env(
            "Environment",
            vec![
                ("GOLEM_WORKER_NAME".to_string(), "from-type-env".to_string()),
                ("GOLEM_AGENT_ID".to_string(), "forged".to_string()),
                ("GOLEM_AGENT_TYPE".to_string(), "forged".to_string()),
            ],
        )
        .store()
        .await?;

    let key = agent_key!("Environment", "env-cannot-override-golem-variables");
    let agent_id = executor
        .start_agent_with(
            &component.id,
            key.clone(),
            HashMap::from([
                (
                    "GOLEM_COMPONENT_ID".to_string(),
                    "from-create-env".to_string(),
                ),
                ("GOLEM_AGENT_KEY".to_string(), "forged".to_string()),
                ("GOLEM_COMPONENT_REVISION".to_string(), "forged".to_string()),
            ]),
            Vec::<AgentConfigEntryDto>::new(),
        )
        .await?;
    assert_eq!(
        agent_id,
        crate::agent::keyed_agent_id(component.environment_id, &key)
    );

    let mut env = executor
        .invoke_and_await_agent(&component, &key, "get_environment", data_value!())
        .await?
        .into_typed::<Result<Vec<(String, String)>, String>>()?
        .map_err(anyhow::Error::msg)?;
    env.sort();

    assert_eq!(
        env,
        vec![
            ("GOLEM_AGENT_ID".to_string(), agent_id.agent_id.to_string()),
            ("GOLEM_AGENT_KEY".to_string(), key.to_string()),
            ("GOLEM_AGENT_TYPE".to_string(), "Environment".to_string()),
            (
                "GOLEM_COMPONENT_ID".to_string(),
                "from-create-env".to_string()
            ),
            ("GOLEM_COMPONENT_REVISION".to_string(), "0".to_string()),
            ("GOLEM_WORKER_NAME".to_string(), "from-type-env".to_string()),
        ]
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn component_env_variables_update(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .with_env("Environment", vec![("FOO".to_string(), "bar".to_string())])
        .store()
        .await?;

    let agent_id = agent_key!("Environment", "component-env-variables-1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // Worker metadata env contains only per-worker overrides — agent-type defaults
    // (FOO=bar is set on the component, not passed as a per-worker override) are
    // not stored in the worker record; they are applied at runtime in get_environment.
    let AgentMetadataDto { mut env, .. } = executor.get_worker_metadata(&worker_id).await?;
    env.retain(|k, _| k == "FOO");
    assert_eq!(env, HashMap::new());

    let updated_component = executor
        .update_component_with_env(
            &component.id,
            "Environment",
            "golem_it_host_api_tests_release",
            &[("BAR".to_string(), "baz".to_string())],
        )
        .await?;

    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    executor
        .wait_for_component_revision(
            &worker_id,
            updated_component.revision,
            Duration::from_secs(30),
        )
        .await?;

    let env = executor
        .invoke_and_await_agent(&component, &agent_id, "get_environment", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    let env = get_env_result_from_value(env);

    // Rust initializes libc's environment cache during agent initialization. Replaying
    // that initialization restores its recorded values, even after a component update.
    assert_eq!(env.get("FOO"), Some(&"bar".to_string()));
    assert_eq!(env.get("BAR"), None);
    assert_eq!(
        env.get("GOLEM_AGENT_ID"),
        Some(&worker_id.agent_id.to_string())
    );

    let fresh_agent = agent_key!("Environment", "component-env-variables-2");
    let fresh_agent_id = executor
        .start_agent(&updated_component.id, fresh_agent.clone())
        .await?;
    let fresh_env = executor
        .invoke_and_await_agent(
            &updated_component,
            &fresh_agent,
            "get_environment",
            data_value!(),
        )
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;
    let fresh_env = get_env_result_from_value(fresh_env);
    assert_eq!(fresh_env.get("FOO"), None);
    assert_eq!(fresh_env.get("BAR"), Some(&"baz".to_string()));
    assert_eq!(
        fresh_env.get("GOLEM_AGENT_ID"),
        Some(&fresh_agent_id.agent_id.to_string())
    );
    assert_eq!(
        fresh_env.get("GOLEM_AGENT_KEY"),
        Some(&fresh_agent.to_string())
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn component_env_and_worker_env_priority(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .with_env("Environment", vec![("FOO".to_string(), "bar".to_string())])
        .store()
        .await?;

    let agent_id = agent_key!("Environment", "component-env-variables-1");
    let worker_env = HashMap::from_iter(vec![("FOO".to_string(), "baz".to_string())]);

    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), worker_env, Vec::new())
        .await?;

    let AgentMetadataDto { mut env, .. } = executor.get_worker_metadata(&worker_id).await?;
    env.retain(|k, _| k == "FOO");

    assert_eq!(
        env,
        HashMap::from_iter(vec![("FOO".to_string(), "baz".to_string())])
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn delete_worker(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let counter_id = agent_key!("Counter", "delete-worker-1");
    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;

    executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;

    let metadata1 = executor.get_worker_metadata(&worker_id).await;

    let (cursor1, values1) = executor
        .get_workers_metadata(
            &worker_id.environment_id,
            &counter_id.agent_type,
            Some(AgentFilter::new_key(
                StringFilterComparator::Equal,
                counter_id.to_string(),
            )),
            ScanCursor::default(),
            10,
            true,
        )
        .await?;

    executor.delete_worker(&worker_id).await?;

    let metadata2 = executor.get_worker_metadata(&worker_id).await;

    assert_eq!(values1.len(), 1);
    assert!(cursor1.is_none());
    assert!(metadata1.is_ok());
    assert!(metadata2.is_err());
    Ok(())
}

/// A delete that arrives while the agent is still initializing waits for the initialization to
/// publish a runtime, then claims and deletes that runtime once.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn delete_during_initialization_deletes_the_initialized_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let counter_id = agent_key!("Counter", "delete-during-initialization");
    let worker_id = crate::agent::keyed_agent_id(component.environment_id, &counter_id);
    let hook = Arc::new(DeletionStageHook::new(
        OwnedAgentId::new(context.default_environment_id, &worker_id.agent_id),
        None,
        None,
    ));
    executor.set_worker_deletion_hook(hook.clone());
    let mut gate = executor
        .gate_next_agent_initialization_enqueue(&worker_id.agent_id)
        .await;

    let starting_executor = executor.clone();
    let component_id = component.id;
    let starting = tokio::spawn(async move {
        starting_executor
            .start_agent(&component_id, counter_id)
            .await
    });
    gate.entered().await;
    let deleting_executor = executor.clone();
    let deleting_worker_id = worker_id.clone();
    let deleting =
        tokio::spawn(async move { deleting_executor.delete_worker(&deleting_worker_id).await });
    drop(gate);

    // The start may also observe the deletion that follows its initialization.
    if let Err(error) = starting.await? {
        assert!(error.to_string().contains("being deleted"), "{error}");
    }
    deleting.await??;
    assert_eq!(hook.claims(), (1, 1));
    assert!(executor.get_worker_metadata(&worker_id).await.is_err());
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn delete_nonexistent_worker(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let counter_id = agent_key!("Counter", "delete-nonexistent-1");
    let worker_id = crate::agent::keyed_agent_id(component.environment_id, &counter_id);

    let result = executor
        .delete_worker_with_fingerprint(
            &worker_id,
            golem_common::model::AgentFingerprint(uuid::Uuid::new_v4()),
        )
        .await;

    let err = result.expect_err("Deleting a non-existent worker should fail");
    let err_msg = format!("{err:?}");
    assert!(
        err_msg.contains("AgentNotFound"),
        "Expected AgentNotFound error, got: {err_msg}"
    );
    let owned_agent_id = OwnedAgentId::new(context.default_environment_id, &worker_id.agent_id);
    assert!(!executor.worker_is_cached(&owned_agent_id).await);
    assert!(executor.get_worker_metadata(&owned_agent_id).await.is_err());
    assert_eq!(
        executor.oplog_service_call_count(&worker_id.agent_id, "create"),
        0
    );
    assert_eq!(
        executor.oplog_service_call_count(&worker_id.agent_id, "create_fresh"),
        0
    );
    assert_eq!(
        executor.oplog_service_call_count(&worker_id.agent_id, "open"),
        0
    );
    assert_eq!(
        executor.oplog_service_call_count(&worker_id.agent_id, "get_last_index"),
        0
    );
    assert_eq!(
        executor.oplog_service_call_count(&worker_id.agent_id, "commit"),
        0
    );
    assert_eq!(
        executor.oplog_service_call_count(&worker_id.agent_id, "read_exact"),
        0
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn fork_missing_source_does_not_construct_either_worker(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let source = crate::agent::keyed_agent_id(
        component.environment_id,
        &agent_key!("Counter", "missing-fork-source"),
    );
    let target = crate::fork::fresh_fork_target(&source);
    let error = crate::fork::fork_worker_to(&executor, &source, &target, OplogIndex::from_u64(2))
        .await
        .expect_err("fork must not create a missing source");
    assert!(format!("{error:?}").contains("AgentNotFound"));
    for agent in [&source, &target] {
        assert!(!executor.worker_is_cached(agent).await);
        assert!(executor.get_worker_metadata(agent).await.is_err());
        for api in ["create", "create_fresh", "open", "commit"] {
            assert_eq!(executor.oplog_service_call_count(&agent.agent_id, api), 0);
        }
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn fork_source_lifecycle_blocks_deletion_until_history_copy_finishes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_worker_executor::services::{HasOplog, HasOplogService};

    let context = TestContext::new(last_unique_id);
    let local_resume: Arc<Mutex<Option<Arc<LocalWorkerResume>>>> = Arc::new(Mutex::new(None));
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_worker_proxy: Some(Arc::new({
                let local_resume = local_resume.clone();
                move |inner| {
                    Arc::new(RecordingWorkerProxy {
                        inner,
                        transfers: Arc::new(Mutex::new(Vec::new())),
                        forward_transfers: true,
                        lost_response_transfer_ids: Arc::new(Mutex::new(HashSet::new())),
                        local_delivery: None,
                        local_resume: Some(local_resume.clone()),
                    })
                }
            })),
            ..Default::default()
        },
    )
    .await?;
    let client = executor.client.clone();
    *local_resume.lock().unwrap() =
        Some(Arc::new(move |agent_id: OwnedAgentId, force, auth_ctx| {
            let mut client = client.clone();
            Box::pin(async move {
                use golem_api_grpc::proto::golem::workerexecutor::v1::{
                    ResumeWorkerRequest, resume_worker_response,
                };
                let response = client
                    .resume_worker(ResumeWorkerRequest {
                        agent_id: Some(agent_id.agent_id.into()),
                        force: Some(force),
                        environment_id: Some(agent_id.environment_id.into()),
                        auth_ctx: Some(auth_ctx.into()),
                        caller: Some(callers::anonymous().into()),
                        expected_fingerprint: None,
                        wake: false,
                    })
                    .await?
                    .into_inner();
                match response.result {
                    Some(resume_worker_response::Result::Success(_)) => Ok(()),
                    Some(resume_worker_response::Result::Failure(error)) => {
                        Err(WorkerProxyError::InternalError(
                            WorkerExecutorError::try_from(error).map_err(|error| {
                                WorkerProxyError::InternalError(WorkerExecutorError::unknown(error))
                            })?,
                        ))
                    }
                    None => Err(WorkerProxyError::InternalError(
                        WorkerExecutorError::unknown("local resume returned no result"),
                    )),
                }
            })
        }));
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let source_name = agent_key!("Counter", "fork-source-locked");
    let source = executor
        .start_agent(&component.id, source_name.clone())
        .await?;
    for expected in [1, 2] {
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &source_name, "increment", data_value!())
                .await?
                .into_typed::<u32>()?,
            expected
        );
    }
    let owned = source.clone();
    let worker = executor.active_agent(&owned).await.unwrap().primary();
    let cut = worker.oplog().current_oplog_index().await;
    let target = crate::fork::fresh_fork_target(&source);
    let service = worker.oplog_service();
    let target_guard = service.lock_lifecycle(&target.agent_id).await;
    let (copy_entered, release_copy) =
        executor.gate_next_oplog_read(&source.agent_id, OplogIndex::INITIAL);
    let fork = tokio::spawn({
        let executor = executor.clone();
        let source = source.clone();
        let target = target.clone();
        async move { crate::fork::fork_worker_to(&executor, &source, &target, cut).await }
    });
    tokio::time::timeout(Duration::from_secs(10), copy_entered).await??;
    let hook = Arc::new(DeletionStageHook::new(
        owned.clone(),
        Some(WorkerDeletionStage::DurableStateRemoved),
        None,
    ));
    executor.set_worker_deletion_hook(hook.clone());
    let mut deleting = tokio::spawn({
        let executor = executor.clone();
        let source = source.clone();
        async move { executor.delete_worker(&source).await }
    });
    hook.wait_until_gated().await;
    hook.release();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut deleting)
            .await
            .is_err()
    );
    assert_eq!(hook.calls(WorkerDeletionStage::CacheRemoved), 0);
    release_copy.send(()).unwrap();
    // Once the hidden copy is complete, deletion must not wait for target publication.
    tokio::time::timeout(Duration::from_secs(10), deleting).await???;
    assert!(!fork.is_finished());
    drop(target_guard);
    fork.await??;
    assert!(executor.get_worker_metadata(&source).await.is_err());
    assert_eq!(
        crate::agent::invoke_and_await_agent_by_id(
            &executor,
            &component,
            &target,
            None,
            "increment",
            data_value!()
        )
        .await?
        .into_typed::<u32>()?,
        3
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn deletion_joins_removed_shell_status_actor_before_storage_removal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::invocation_context::TraceId;
    use golem_common::model::oplog::{OplogEntry, OplogPayload};
    use golem_worker_executor::services::{HasOplog, UsesAllDeps};
    use golem_worker_executor::storage::keyvalue::KeyValueStorageError;
    use golem_worker_executor::storage::keyvalue::fault_injecting::{
        FaultInjectingKeyValueStorage, KeyValueStorageFaults,
    };
    use golem_worker_executor::worker::Worker;

    for drop_old_shell in [true, false] {
        let context = TestContext::new(last_unique_id);
        let faults = KeyValueStorageFaults::default();
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new({
                    let faults = faults.clone();
                    move |storage| {
                        Arc::new(FaultInjectingKeyValueStorage::new(storage, faults.clone()))
                    }
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_counters)
            .store()
            .await?;
        let agent = agent_key!("Counter", "removed-shell-status");
        let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
        executor
            .invoke_and_await_agent(&component, &agent, "increment", data_value!())
            .await?;
        let owned = worker_id.clone();
        let old = executor.active_agent(&owned).await.unwrap().primary();
        let all = old.all().clone();
        let old_oplog = old.oplog();
        tokio::time::timeout(Duration::from_secs(10), async {
            while executor.worker_is_loaded(&owned).await {
                if executor.stop_worker_if_idle(&owned).await? {
                    break;
                }
                tokio::task::yield_now().await;
            }
            anyhow::Ok(())
        })
        .await??;

        faults.apply_before_failing();
        let gate = faults.gate_next(
            "add",
            KeyValueStorageError::Other("injected late recovery-index write failure".into()),
        );
        let pending = tokio::spawn({
            let old = old.clone();
            async move {
                old.add_and_commit_oplog(OplogEntry::pending_agent_invocation(
                    None,
                    golem_common::model::InvocationId(uuid::Uuid::new_v4()),
                    Box::new(InvocationRequestOperation::SaveSnapshot),
                    OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::SaveSnapshot {
                        caller: callers::anonymous(),
                    })),
                    TraceId::generate(),
                    Vec::new(),
                    Vec::new(),
                ))
                .await
            }
        });
        gate.entered().await;
        executor.retire_unloaded_worker(&owned).await?;
        let new = Worker::get_or_create_suspended(
            &all,
            &owned,
            None,
            Vec::new(),
            None,
            None,
            &InvocationContextStack::fresh(),
            callers::anonymous(),
        )
        .await?;
        assert!(!Arc::ptr_eq(&old, &new));
        assert!(std::ptr::eq(
            old_oplog.task_owner().unwrap(),
            new.oplog().task_owner().unwrap(),
        ));
        let old_weak = Arc::downgrade(&old);
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
        let mut retained_old = Some(old);
        if drop_old_shell {
            drop(retained_old.take());
            tokio::time::timeout(Duration::from_secs(5), async {
                while old_weak.upgrade().is_some() {
                    tokio::task::yield_now().await;
                }
            })
            .await?;
        }

        let hook = Arc::new(DeletionStageHook::new(owned.clone(), None, None));
        executor.set_worker_deletion_hook(hook.clone());
        let mut deleting = tokio::spawn({
            let executor = executor.clone();
            let worker_id = worker_id.clone();
            async move { executor.delete_worker(&worker_id).await }
        });
        hook.wait_for_claims(1).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut deleting)
                .await
                .is_err()
        );
        assert_eq!(hook.calls(WorkerDeletionStage::CacheRemoved), 0);
        gate.release();
        let failure = deleting.await?.unwrap_err().to_string();
        assert!(failure.contains("status"), "{failure}");
        assert!(executor.worker_is_cached(&owned).await);
        executor.get_worker_metadata(&worker_id).await?;
        let metadata = Worker::get_latest_metadata(&all, &owned).await?.unwrap();
        let reconstructed =
            golem_worker_executor::worker::status::calculate_last_known_status_with_checkpoint(
                &all,
                &owned,
                metadata.fingerprint,
                metadata.agent_mode,
                None,
            )
            .await
            .map_err(anyhow::Error::msg)?
            .unwrap();
        assert_eq!(metadata.last_known_status, reconstructed);

        // The old attempt keeps its error, but all old writes have finished. An explicit retry
        // can now remove the persisted generation without a late actor restoring its index.
        executor.delete_worker(&worker_id).await?;
        assert!(!executor.worker_is_cached(&owned).await);
        assert!(executor.get_worker_metadata(&worker_id).await.is_err());
        assert!(Worker::get_latest_metadata(&all, &owned).await?.is_none());
        assert_eq!(hook.calls(WorkerDeletionStage::OwnedWorkJoined), 1);
        // Keeping the old shell alive retains its failed stop result across the explicit retry.
        assert_eq!(old_weak.upgrade().is_some(), !drop_old_shell);
        drop(retained_old);
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn concurrent_deletes_share_worker_owned_completion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("Counter", "concurrent-delete-completion");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let owned_agent_id = worker_id.clone();
    let hook = Arc::new(DeletionStageHook::new(
        owned_agent_id.clone(),
        Some(WorkerDeletionStage::CacheRemoved),
        None,
    ));
    executor.set_worker_deletion_hook(hook.clone());

    let initiating_executor = executor.clone();
    let initiating_worker_id = worker_id.clone();
    let initiator = tokio::spawn(async move {
        initiating_executor
            .delete_worker_with_fingerprint(&initiating_worker_id, fingerprint)
            .await
    });
    hook.wait_until_gated().await;
    initiator.abort();
    assert!(initiator.await.unwrap_err().is_cancelled());
    assert!(executor.worker_is_cached(&owned_agent_id).await);
    executor.retire_unloaded_worker(&owned_agent_id).await?;
    assert!(executor.worker_is_cached(&owned_agent_id).await);

    let first_executor = executor.clone();
    let first_worker_id = worker_id.clone();
    let first = tokio::spawn(async move {
        first_executor
            .delete_worker_with_fingerprint(&first_worker_id, fingerprint)
            .await
    });
    let second_executor = executor.clone();
    let second_worker_id = worker_id.clone();
    let second = tokio::spawn(async move {
        second_executor
            .delete_worker_with_fingerprint(&second_worker_id, fingerprint)
            .await
    });
    hook.wait_for_claims(3).await;
    assert_eq!(hook.claims(), (3, 1));
    assert!(!first.is_finished());
    assert!(!second.is_finished());

    hook.release();
    first.await??;
    second.await??;

    for stage in [
        WorkerDeletionStage::ExecutionFenced,
        WorkerDeletionStage::BarriersClosed,
        WorkerDeletionStage::RuntimeStopped,
        WorkerDeletionStage::StreamsCleaned,
        WorkerDeletionStage::DurableStateRemoved,
        WorkerDeletionStage::CacheRemoved,
    ] {
        assert_eq!(hook.calls(stage), 1, "unexpected calls for {stage:?}");
    }
    assert!(!executor.worker_is_cached(&owned_agent_id).await);
    assert!(executor.get_worker_metadata(&worker_id).await.is_err());
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn delete_reacquires_the_same_generation_retired_before_claim(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!(
        "InstantiationGrowthCounter",
        "delete-reacquires-retired-generation"
    );
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let owned_agent_id = worker_id.clone();
    executor
        .invoke_agent(
            &component,
            &agent_id,
            "delayed_increment",
            data_value!(30_000u64),
        )
        .await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(10))
        .await?;
    executor.interrupt(&worker_id).await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.worker_is_loaded(&owned_agent_id).await {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let hook = Arc::new(BeforeDeletionClaimHook::new(owned_agent_id.clone()));
    executor.set_worker_deletion_hook(hook.clone());

    let deleting_executor = executor.clone();
    let deleting_worker_id = worker_id.clone();
    let deleting =
        tokio::spawn(async move { deleting_executor.delete_worker(&deleting_worker_id).await });
    hook.wait_until_gated().await;

    executor.retire_unloaded_worker(&owned_agent_id).await?;
    assert!(!executor.worker_is_cached(&owned_agent_id).await);
    hook.release();
    deleting.await??;

    assert!(!executor.worker_is_cached(&owned_agent_id).await);
    assert!(executor.get_worker_metadata(&worker_id).await.is_err());
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn stale_delete_does_not_follow_its_agent_id_to_a_replacement_generation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let counter_id = agent_key!("Counter", "stale-delete-replacement");
    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;
    let original = executor.get_worker_metadata(&worker_id).await?;
    let owned_agent_id = worker_id.clone();
    let hook = Arc::new(BeforeDeletionClaimHook::new(owned_agent_id));
    executor.set_worker_deletion_hook(hook.clone());

    let stale_executor = executor.clone();
    let stale_worker_id = worker_id.clone();
    let stale_delete =
        tokio::spawn(async move { stale_executor.delete_worker(&stale_worker_id).await });
    hook.wait_until_gated().await;

    executor.delete_worker(&worker_id).await?;
    assert!(!executor.worker_is_cached(&worker_id.clone()).await);
    assert!(executor.get_worker_metadata(&worker_id).await.is_err());
    executor
        .start_agent(&component.id, counter_id.clone())
        .await?;
    let replacement = executor.get_worker_metadata(&worker_id).await?;
    assert_ne!(replacement.fingerprint, original.fingerprint);

    hook.release();
    stale_delete.await??;

    // A dispatch admitted by the service before replacement, or retried after a lost delete
    // reply, must keep the original fingerprint rather than capture the replacement's.
    let stale_request = golem_api_grpc::proto::golem::workerexecutor::v1::DeleteWorkerRequest {
        agent_id: Some(worker_id.agent_id.into()),
        environment_id: Some(worker_id.environment_id.into()),
        auth_ctx: Some(AuthCtx::System.into()),
        caller: Some(callers::anonymous().into()),
        expected_fingerprint: Some(original.fingerprint.0.into()),
    };
    for _ in 0..2 {
        let response = executor
            .client
            .clone()
            .delete_worker(stale_request.clone())
            .await?
            .into_inner();
        let Some(golem_api_grpc::proto::golem::workerexecutor::v1::delete_worker_response::Result::Failure(error)) = response.result else {
            bail!("a stale deletion did not refuse the replacement");
        };
        assert!(matches!(
            WorkerExecutorError::try_from(error).map_err(anyhow::Error::msg)?,
            WorkerExecutorError::AgentNotFound { .. }
        ));
    }

    let after_stale_delete = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(after_stale_delete.fingerprint, replacement.fingerprint);
    let result = executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;
    assert_eq!(result.into_typed::<u32>()?, 1);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn failed_delete_is_shared_and_one_retry_resumes_completed_stages(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("Counter", "retry-delete-completion");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let owned_agent_id = worker_id.clone();
    let hook = Arc::new(DeletionStageHook::new(
        owned_agent_id.clone(),
        Some(WorkerDeletionStage::ExecutionFenced),
        Some(WorkerDeletionStage::DurableStateRemoved),
    ));
    executor.set_worker_deletion_hook(hook.clone());

    let first_executor = executor.clone();
    let first_worker_id = worker_id.clone();
    let first = tokio::spawn(async move { first_executor.delete_worker(&first_worker_id).await });
    hook.wait_until_gated().await;
    let second_executor = executor.clone();
    let second_worker_id = worker_id.clone();
    let second =
        tokio::spawn(async move { second_executor.delete_worker(&second_worker_id).await });
    hook.wait_for_claims(2).await;
    assert_eq!(hook.claims(), (2, 1));
    hook.release();

    let first_error = first.await?.unwrap_err().to_string();
    let second_error = second.await?.unwrap_err().to_string();
    assert_eq!(first_error, second_error);
    assert!(first_error.contains("injected worker deletion stage failure"));
    assert!(executor.worker_is_cached(&owned_agent_id).await);

    let retry_hook = Arc::new(DeletionStageHook::new(
        owned_agent_id.clone(),
        Some(WorkerDeletionStage::DurableStateRemoved),
        None,
    ));
    executor.set_worker_deletion_hook(retry_hook.clone());
    let retry_a_executor = executor.clone();
    let retry_a_worker_id = worker_id.clone();
    let retry_a =
        tokio::spawn(async move { retry_a_executor.delete_worker(&retry_a_worker_id).await });
    retry_hook.wait_until_gated().await;
    let retry_b_executor = executor.clone();
    let retry_b_worker_id = worker_id.clone();
    let retry_b =
        tokio::spawn(async move { retry_b_executor.delete_worker(&retry_b_worker_id).await });
    retry_hook.wait_for_claims(2).await;
    assert_eq!(retry_hook.claims(), (2, 1));
    retry_hook.release();
    retry_a.await??;
    retry_b.await??;

    for stage in [
        WorkerDeletionStage::ExecutionFenced,
        WorkerDeletionStage::BarriersClosed,
        WorkerDeletionStage::RuntimeStopped,
        WorkerDeletionStage::StreamsCleaned,
    ] {
        assert_eq!(hook.calls(stage), 1, "completed stage reran: {stage:?}");
    }
    assert_eq!(hook.calls(WorkerDeletionStage::DurableStateRemoved), 1);
    assert_eq!(hook.calls(WorkerDeletionStage::CacheRemoved), 0);
    assert_eq!(
        retry_hook.calls(WorkerDeletionStage::DurableStateRemoved),
        1
    );
    assert_eq!(retry_hook.calls(WorkerDeletionStage::CacheRemoved), 1);
    assert!(!executor.worker_is_cached(&owned_agent_id).await);
    assert!(executor.get_worker_metadata(&worker_id).await.is_err());
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn deletion_retry_joins_timed_out_cleanup_before_removing_storage(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.suspend_after = Duration::from_secs(3600);
            })),
            ..TestExecutorOverrides::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent = agent_key!("Counter", "delete-cleanup-timeout");
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "increment", data_value!())
        .await?;
    let owned = worker_id.clone();
    assert!(executor.worker_is_loaded(&owned).await);
    let mut hook = DeletionStageHook::new(owned.clone(), None, None);
    hook.cleanup_gate = true;
    hook.cleanup_timeout = Some(Duration::from_millis(50));
    let hook = Arc::new(hook);
    executor.set_worker_deletion_hook(hook.clone());

    let first_executor = executor.clone();
    let first_id = worker_id.clone();
    let first = tokio::spawn(async move { first_executor.delete_worker(&first_id).await });
    hook.cleanup_entered.acquire().await?.forget();
    let original_error = first.await?.unwrap_err().to_string();
    assert!(
        original_error.contains("unload deadline"),
        "{original_error}"
    );
    assert!(executor.worker_is_cached(&owned).await);
    executor.get_worker_metadata(&worker_id).await?;

    let retry_executor = executor.clone();
    let retry_id = worker_id.clone();
    let retry = tokio::spawn(async move { retry_executor.delete_worker(&retry_id).await });
    hook.wait_for_claims(2).await;
    retry.abort();
    assert!(retry.await.unwrap_err().is_cancelled());
    let a_executor = executor.clone();
    let a_id = worker_id.clone();
    let mut retry_a = tokio::spawn(async move { a_executor.delete_worker(&a_id).await });
    let b_executor = executor.clone();
    let b_id = worker_id.clone();
    let retry_b = tokio::spawn(async move { b_executor.delete_worker(&b_id).await });
    hook.wait_for_claims(2).await;
    assert_eq!(hook.claims(), (4, 2));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut retry_a)
            .await
            .is_err()
    );
    assert!(!retry_b.is_finished());
    assert_eq!(hook.calls(WorkerDeletionStage::DurableStateRemoved), 0);
    assert!(executor.worker_is_cached(&owned).await);
    executor.retire_unloaded_worker(&owned).await?;
    assert!(executor.worker_is_cached(&owned).await);
    executor.get_worker_metadata(&worker_id).await?;

    hook.cleanup_release.add_permits(1);
    retry_a.await??;
    retry_b.await??;
    assert_eq!(hook.cleanup_calls.load(Ordering::Acquire), 1);
    assert_eq!(hook.calls(WorkerDeletionStage::ExecutionFenced), 1);
    assert_eq!(hook.calls(WorkerDeletionStage::BarriersClosed), 1);
    assert_eq!(hook.calls(WorkerDeletionStage::RuntimeStopped), 2);
    assert_eq!(hook.calls(WorkerDeletionStage::DurableStateRemoved), 1);
    assert!(!executor.worker_is_cached(&owned).await);
    assert!(executor.get_worker_metadata(&worker_id).await.is_err());
    let first_result = hook.first_result.lock().unwrap().take().unwrap();
    let late_error = first_result.await.unwrap_err().to_string();
    assert!(late_error.contains("unload deadline"), "{late_error}");
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn cold_existing_only_acquisition_preserves_persisted_identity_without_starting(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("InstantiationGrowthCounter", "cold-existing-only");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("ACQUISITION_TEST".to_string(), "preserved".to_string())]),
            Vec::new(),
        )
        .await?;
    let owned_agent_id = worker_id.clone();
    let (mut rx, abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    executor
        .invoke_agent(
            &component,
            &agent_id,
            "delayed_increment",
            data_value!(30_000u64),
        )
        .await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(Some(event)) = rx.recv().await {
            if matches!(
                event.event,
                Some(log_event::Event::InvocationStarted(ref started))
                    if started.function == "delayed_increment"
            ) {
                return Ok(());
            }
        }
        Err(anyhow!("Log stream ended before delayed_increment started"))
    })
    .await
    .map_err(|_| anyhow!("Timed out waiting for delayed_increment to start"))??;
    let _ = abort_capture.send(());
    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(10))
        .await?;
    executor.interrupt(&worker_id).await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.worker_is_loaded(&owned_agent_id).await {
            tokio::task::yield_now().await;
        }
    })
    .await?;

    let before = executor.get_worker_metadata(&worker_id).await?;
    executor.retire_unloaded_worker(&owned_agent_id).await?;
    assert!(!executor.worker_is_cached(&owned_agent_id).await);

    // Interrupting an already-interrupted worker is a no-op after acquisition. It exercises the
    // cold existing-only constructor without starting a guest generation.
    executor.interrupt(&worker_id).await?;
    let after = executor.get_worker_metadata(&worker_id).await?;
    assert!(executor.worker_is_cached(&owned_agent_id).await);
    assert!(!executor.worker_is_loaded(&owned_agent_id).await);
    assert_eq!(after.component_revision, before.component_revision);
    assert_eq!(after.env, before.env);
    assert_eq!(after.config, before.config);
    assert_eq!(after.fingerprint, before.fingerprint);
    assert_eq!(after.status, AgentStatus::Interrupted);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn existing_only_hydration_repairs_initialization_after_create_only_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::{PublicAgentInvocation, PublicOplogEntry};

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let counter_id = agent_key!("Counter", "existing-only-initialization-repair");
    let worker_id = crate::agent::keyed_agent_id(component.environment_id, &counter_id);
    let mut gate = executor
        .gate_next_agent_initialization_enqueue(&worker_id.agent_id)
        .await;

    let starting_executor = executor.clone();
    let component_id = component.id;
    let starting_counter_id = counter_id.clone();
    let starting = tokio::spawn(async move {
        starting_executor
            .start_agent(&component_id, starting_counter_id)
            .await
    });
    gate.entered().await;
    starting.abort();
    assert!(starting.await.unwrap_err().is_cancelled());
    drop(gate);
    drop(executor);

    let executor = start(deps, &context).await?;
    executor.interrupt(&worker_id).await?;
    let result = executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;
    assert_eq!(result.into_typed::<u32>()?, 1);

    let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let initialization_count = entries
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::PendingAgentInvocation(params)
                    if matches!(
                        params.invocation,
                        PublicAgentInvocation::AgentInitialization(_)
                    )
            )
        })
        .count();
    assert_eq!(initialization_count, 1);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn scheduled_timer_completion_resumes_its_existing_incarnation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.suspend_after = Duration::from_millis(50);
                config.suspend.wait_suspend_grace = Duration::from_millis(20);
                config.suspend.wait_suspend_check_interval = Duration::from_millis(20);
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let counter_id = agent_key!("Counter", "scheduled-timer");
    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let boundary = executor.oplog_max_index(&worker_id).await?;
    let invocation = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let counter_id = counter_id.clone();
        async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &counter_id,
                    "sleep_and_increment",
                    data_value!(3_000u32),
                )
                .await
        }
        .in_current_span()
    });
    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, Duration::from_secs(10))
        .await?;
    let owned = worker_id.clone();
    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.worker_is_loaded(&owned).await {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let result = tokio::time::timeout(Duration::from_secs(30), invocation).await???;
    assert_eq!(result.into_typed::<u32>()?, 2);
    assert_eq!(
        executor.get_worker_metadata(&worker_id).await?.fingerprint,
        fingerprint
    );
    let oplog = executor.get_oplog(&worker_id, boundary).await?;
    assert!(
        oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Suspend(_)))
    );
    let (started, finished) = count_agent_invocation_pair_since(&oplog, boundary);
    assert_eq!((started, finished), (1, 1));
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
            .await?
            .into_typed::<u32>()?,
        3
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn stale_scheduled_actions_do_not_recreate_or_mutate_agents(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::{ScheduleId, ScheduledAction, ShardAssignment, ShardId};
    use golem_common::serialization::serialize;
    use golem_worker_executor::services::{HasPromiseService, UsesAllDeps};
    use golem_worker_executor::storage::scheduler::SchedulerStorage;
    use golem_worker_executor::storage::scheduler::sqlite::SqliteSchedulerStorage;
    use golem_worker_executor_test_utils::scheduler_sqlite_storage_config;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let storage =
        SqliteSchedulerStorage::configured(&scheduler_sqlite_storage_config(deps, &context))
            .await
            .map_err(anyhow::Error::msg)?;
    let assignment = ShardAssignment::unexpiring(1, [ShardId::new(0)]);
    for kind in ["wake-invocation", "resume", "complete-promise"] {
        for recreate in [false, true] {
            let counter_id = agent_key!("Counter", format!("stale-{kind}-{recreate}"));
            let worker_id = executor
                .start_agent(&component.id, counter_id.clone())
                .await?;
            let original = executor.get_worker_metadata(&worker_id).await?;
            let owned = worker_id.clone();
            let promises = executor
                .active_agent(&owned)
                .await
                .expect("started agent must be resident")
                .primary()
                .all()
                .promise_service();
            executor.delete_worker(&worker_id).await?;
            let (before, promise_fingerprint) = if recreate {
                executor
                    .start_agent(&component.id, counter_id.clone())
                    .await?;
                let replacement = executor.get_worker_metadata(&worker_id).await?.fingerprint;
                assert_ne!(replacement, original.fingerprint);
                executor
                    .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
                    .await?;
                executor
                    .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(30))
                    .await?;
                assert!(executor.stop_worker_if_idle(&owned).await?);
                tokio::time::timeout(Duration::from_secs(30), async {
                    while executor.worker_is_loaded(&owned).await {
                        tokio::task::yield_now().await;
                    }
                })
                .await?;
                executor.retire_unloaded_worker(&owned).await?;
                assert!(!executor.worker_is_cached(&owned).await);
                (
                    Some(executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?),
                    replacement,
                )
            } else {
                (None, original.fingerprint)
            };
            // Reuse the public promise identity deliberately: stale delivery must not
            // complete a replacement's promise at the same oplog index.
            let promise_id = promises
                .create(&worker_id, promise_fingerprint, OplogIndex::from_u64(42))
                .await?;
            let promise = promises
                .poll(context.default_environment_id, promise_id.clone())
                .await?;
            let action = match kind {
                "wake-invocation" => ScheduledAction::WakeInvocation {
                    owned_agent_id: owned.clone(),
                    target_worker_fingerprint: original.fingerprint,
                    idempotency_key: golem_common::model::InvocationId(uuid::Uuid::new_v4()),
                },
                "resume" => ScheduledAction::Resume {
                    agent_created_by: component.account_id,
                    owned_agent_id: owned.clone(),
                    target_worker_fingerprint: original.fingerprint,
                },
                _ => ScheduledAction::CompletePromise {
                    account_id: component.account_id,
                    environment_id: context.default_environment_id,
                    promise_id: promise_id.clone(),
                    target_worker_fingerprint: original.fingerprint,
                },
            };
            storage
                .insert(
                    ScheduleId::fresh(),
                    jiff::Timestamp::now(),
                    ShardId::new(0),
                    &serialize(&action).map_err(anyhow::Error::msg)?,
                )
                .await?;
            tokio::time::timeout(Duration::from_secs(30), async {
                while storage
                    .count_due(jiff::Timestamp::now(), &assignment)
                    .await
                    .unwrap()
                    != 0
                {
                    tokio::task::yield_now().await;
                }
            })
            .await?;
            assert!(
                !promise.is_ready().await,
                "{kind} completed a stale promise"
            );
            assert!(
                !promises
                    .poll(context.default_environment_id, promise_id)
                    .await?
                    .is_ready()
                    .await
            );
            assert!(
                !executor.worker_is_cached(&owned).await,
                "{kind} acquired a replacement"
            );
            if let Some(before) = before {
                let after = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
                assert_eq!(
                    after.len(),
                    before.len(),
                    "{kind} changed the replacement's oplog"
                );
                let result = executor
                    .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
                    .await?;
                assert_eq!(result.into_typed::<u32>()?, 2);
            } else {
                assert!(
                    executor
                        .get_worker_metadata_opt(&worker_id)
                        .await?
                        .is_none(),
                    "{kind} recreated a deleted agent"
                );
            }
        }
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn get_workers(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    async fn get_check(
        component: &ComponentDto,
        filter: Option<AgentFilter>,
        expected_count: usize,
        executor: &TestWorkerExecutor,
    ) -> anyhow::Result<Vec<AgentMetadataDto>> {
        let (cursor, values) = executor
            .get_workers_metadata(
                &component.environment_id,
                &golem_common::model::agent::AgentTypeName("Counter".to_string()),
                filter,
                ScanCursor::default(),
                20,
                true,
            )
            .await?;

        assert_eq!(values.len(), expected_count);
        assert!(cursor.is_none());

        Ok(values)
    }

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let workers_count = 10;
    let mut worker_ids = vec![];

    for i in 0..workers_count {
        let agent_id = agent_key!("Counter", format!("test-worker-{i}"));
        let worker_id = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;

        worker_ids.push((worker_id, agent_id));
    }

    for (_, agent_id) in worker_ids.clone() {
        executor
            .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
            .await?;

        get_check(
            &component,
            Some(AgentFilter::new_key(
                StringFilterComparator::Equal,
                agent_id.to_string(),
            )),
            1,
            &executor,
        )
        .await?;
    }

    get_check(
        &component,
        Some(AgentFilter::new_key(
            StringFilterComparator::Like,
            "test-worker".to_string(),
        )),
        workers_count,
        &executor,
    )
    .await?;

    get_check(
        &component,
        Some(
            AgentFilter::new_key(StringFilterComparator::Like, "test-worker".to_string())
                .and(
                    AgentFilter::new_status(FilterComparator::Equal, AgentStatus::Idle).or(
                        AgentFilter::new_status(FilterComparator::Equal, AgentStatus::Running),
                    ),
                )
                .and(AgentFilter::new_revision(
                    FilterComparator::Equal,
                    ComponentRevision::INITIAL,
                )),
        ),
        workers_count,
        &executor,
    )
    .await?;

    get_check(
        &component,
        Some(AgentFilter::new_key(StringFilterComparator::Like, "test-worker".to_string()).not()),
        0,
        &executor,
    )
    .await?;

    get_check(&component, None, workers_count, &executor).await?;

    let (cursor1, values1) = executor
        .get_workers_metadata(
            &component.environment_id,
            &golem_common::model::agent::AgentTypeName("Counter".to_string()),
            None,
            ScanCursor::default(),
            (workers_count / 2) as u64,
            true,
        )
        .await?;

    assert!(cursor1.is_some());
    assert!(values1.len() >= workers_count / 2);

    let (cursor2, values2) = executor
        .get_workers_metadata(
            &component.environment_id,
            &golem_common::model::agent::AgentTypeName("Counter".to_string()),
            None,
            cursor1.unwrap(),
            (workers_count - values1.len()) as u64,
            true,
        )
        .await?;

    assert_eq!(values2.len(), workers_count - values1.len());

    if let Some(cursor2) = cursor2 {
        let (_, values3) = executor
            .get_workers_metadata(
                &component.environment_id,
                &golem_common::model::agent::AgentTypeName("Counter".to_string()),
                None,
                cursor2,
                workers_count as u64,
                true,
            )
            .await?;
        assert_eq!(values3.len(), 0);
    }

    for (worker_id, _) in worker_ids {
        executor.delete_worker(&worker_id).await?;
    }

    get_check(&component, None, 0, &executor).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn error_handling_when_worker_is_invoked_with_fewer_than_expected_parameters(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let agent_id = agent_key!("FailingCounter", "fewer-than-expected-parameters-1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let failure = executor
        .invoke_and_await_agent(&component, &agent_id, "add", data_value!())
        .await;

    executor.check_oplog_is_queryable(&worker_id).await?;
    assert!(failure.is_err());
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
#[ignore] // TODO: Fix this test as part of the
async fn error_handling_when_worker_is_invoked_with_more_than_expected_parameters(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let agent_id = agent_key!("Counter", "more-than-expected-parameters-1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let failure = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "increment",
            data_value!("extra parameter"),
        )
        .await;

    executor.check_oplog_is_queryable(&worker_id).await?;

    assert!(failure.is_err());

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn get_worker_metadata(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let agent_id = agent_key!("Clock", "get-worker-metadata-1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let fiber = tokio::spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(
                    &component_clone,
                    &agent_id_clone,
                    "sleep",
                    data_value!(2u64),
                )
                .await
        }
        .in_current_span(),
    );

    let metadata1 = executor
        .wait_for_statuses(
            &worker_id,
            &[AgentStatus::Running, AgentStatus::Suspended],
            Duration::from_secs(5),
        )
        .await?;

    fiber.await??;

    let metadata2 = executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(10))
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    assert!(
        metadata1.status == AgentStatus::Suspended || // it is sleeping - whether it is suspended or not is the server's decision
        metadata1.status == AgentStatus::Running
    );
    assert_eq!(metadata2.status, AgentStatus::Idle);
    assert_eq!(metadata1.component_revision, ComponentRevision::INITIAL);
    assert_eq!(metadata1.agent_id, worker_id.agent_id);
    assert_eq!(metadata1.created_by, context.account_id);

    let component_file_size = std::fs::metadata(
        executor
            .deps
            .component_directory
            .join("golem_it_host_api_tests_release.wasm"),
    )?
    .len();
    assert_eq!(metadata2.component_size, component_file_size);
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let initial_memory = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Create(create) => Some(create.initial_total_linear_memory_size),
            _ => None,
        })
        .expect("the worker must have a Create entry");
    let memory_growth: u64 = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::GrowMemory(growth) => Some(growth.delta),
            _ => None,
        })
        .sum();
    assert!(initial_memory > 0);
    assert_eq!(
        metadata2.total_linear_memory_size,
        initial_memory + memory_growth
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn create_invoke_delete_create_invoke(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let counter_id = agent_key!("Counter", "delete-recreate-test");
    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;

    let r1 = executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;
    assert_eq!(r1.into_typed::<u32>()?, 1);

    let key = IdempotencyKey::fresh();
    let r2 = executor
        .invoke_and_await_agent_with_key(&component, &counter_id, &key, "increment", data_value!())
        .await?;
    assert_eq!(r2.into_typed::<u32>()?, 2);
    let deleted_invocation = executor
        .external_invocation_key(&worker_id.agent_id, &key, "increment")
        .await?;

    executor.delete_worker(&worker_id).await?;

    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;

    // The key names a new invocation of the new incarnation, so it runs instead of returning
    // the deleted agent's result.
    let r3 = executor
        .invoke_and_await_agent_with_key(&component, &counter_id, &key, "increment", data_value!())
        .await?;
    assert_eq!(r3.into_typed::<u32>()?, 1);
    let recreated_invocation = executor
        .external_invocation_key(&worker_id.agent_id, &key, "increment")
        .await?;
    assert_ne!(recreated_invocation, deleted_invocation);
    let started = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter_map(|entry| match entry.entry {
            PublicOplogEntry::AgentInvocationStarted(started) => match started.invocation {
                golem_common::model::oplog::PublicAgentInvocation::AgentMethodInvocation(
                    method,
                ) => Some(method.invocation_id),
                _ => None,
            },
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(started, vec![recreated_invocation]);

    executor.check_oplog_is_queryable(&worker_id).await?;

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn recovering_an_old_worker_after_updating_a_component(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let counter_id = agent_key!("Counter", "recover-test");
    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;

    let r1 = executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;

    // Updating the component with an incompatible new version
    executor
        .update_component(&component.id, "golem_it_agent_rpc")
        .await?;

    // Creating a new worker of the updated component and call it
    let new_agent_id = agent_key!("SimpleChildAgent", "recover-test-new");
    let _worker_id2 = executor
        .start_agent(&component.id, new_agent_id.clone())
        .await?;

    let r2 = executor
        .invoke_and_await_agent(&component, &new_agent_id, "value", data_value!())
        .await?;

    // Restarting the server to force worker recovery
    drop(executor);
    let executor = start(deps, &context).await?;

    // Call the first worker again to check if it is still working. The updated component no
    // longer implements `Counter`, so its key does not resolve, but its ID still reaches it.
    let r3 = executor
        .invoke_and_await_agent_by_id(&component, &worker_id, None, "increment", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    executor.delete_worker(&worker_id).await?;
    assert!(
        executor
            .get_worker_metadata_opt(&worker_id)
            .await?
            .is_none()
    );
    drop(executor);

    assert_eq!(r1.into_typed::<u32>()?, 1);
    assert_eq!(r2.into_typed::<f64>()?, 1.0);
    assert_eq!(r3.into_typed::<u32>()?, 2);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn recreating_a_worker_after_it_got_deleted_with_a_different_version(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let counter_id = agent_key!("Counter", "recreate-after-delete");
    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;

    let r1 = executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;

    // Updating the component with an incompatible new version that also has a "counter" agent
    // but with different methods (get-value -> string instead of increment -> u32)
    executor
        .update_component(&component.id, "golem_it_agent_rpc_rust_release")
        .await?;

    // Deleting the first instance
    executor.delete_worker(&worker_id).await?;

    // Recreate the same agent (same type name and constructor params) on the updated component
    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;

    let r2 = executor
        .invoke_and_await_agent(&component, &counter_id, "get_value", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    assert_eq!(r1.into_typed::<u32>()?, 1);
    assert_eq!(r2.into_typed::<String>()?, "counter-recreate-after-delete");
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn trying_to_use_a_wasm_that_wasmtime_cannot_load_provides_good_error_message(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    // case: WASM can be parsed, but wasmtime does not support it
    let blob_dir = tempfile::tempdir()?;
    let executor = start_with_overrides(
        deps,
        &context,
        isolated_compilation_cache(blob_dir.path().to_path_buf()),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let target_dir = deps.component_service_directory.clone();
    let component_path = target_dir.join(format!("wasms/{}-0.wasm", component.id));

    let span = Span::current();
    tokio::task::spawn_blocking(move || {
        let _enter = span.enter();

        let mut file = std::fs::File::options()
            .write(true)
            .truncate(false)
            .open(&component_path)
            .expect("Failed to open component file");
        file.write_at(&[1, 2, 3, 4], 0)
            .expect("Failed to write to component file");
        file.flush().expect("Failed to flush component file");
    })
    .await
    .unwrap();

    let agent_id = agent_key!("Clocks", "bad-wasm-1");
    let result = executor.try_start_agent(&component.id, agent_id).await?;

    let Err(WorkerExecutorError::ComponentParseFailed {
        component_id,
        component_revision,
        reason,
    }) = result
    else {
        panic!("Expected ComponentParseFailed, got {:?}", result)
    };
    assert_eq!(component_id, component.id);
    assert_eq!(component_revision, ComponentRevision::INITIAL);
    assert_eq!(reason, "failed to parse WebAssembly module");
    Ok(())
}

// These tests corrupt Wasm and must not read or remove an artifact shared with another test.
fn isolated_compilation_cache(root: std::path::PathBuf) -> TestExecutorOverrides {
    TestExecutorOverrides {
        configure: Some(Arc::new(move |config| {
            config.blob_storage =
                BlobStorageConfig::LocalFileSystem(LocalFileSystemBlobStorageConfig {
                    root: root.clone(),
                });
        })),
        ..Default::default()
    }
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn trying_to_use_a_wasm_that_wasmtime_cannot_load_provides_good_error_message_after_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let blob_dir = tempfile::tempdir()?;
    let overrides = isolated_compilation_cache(blob_dir.path().to_path_buf());
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let agent_id = agent_key!("Clocks", "bad-wasm-2");
    let worker_id = executor
        .try_start_agent(&component.id, agent_id.clone())
        .await??;

    // worker is idle. if we restart the server, it will get recovered
    drop(executor);

    // corrupting the uploaded WASM
    let component_path = deps
        .component_service_directory
        .join(format!("wasms/{}-0.wasm", component.id));
    let engine = wasmtime::Engine::new(
        &golem_common::wasmtime_config::create_wasmtime_config_with_fs_cache(),
    )?;
    let artifact_fingerprint =
        golem_common::wasmtime_config::wasmtime_artifact_fingerprint(&engine);
    let compiled_component_path =
        DefaultCompiledComponentService::key(component.wasm_hash, &artifact_fingerprint);

    let span = Span::current();
    tokio::task::spawn_blocking(move || {
        let _enter = span.enter();
        debug!("Corrupting {:?}", component_path);
        let mut file = std::fs::File::options()
            .write(true)
            .truncate(false)
            .open(&component_path)
            .expect("Failed to open component file");
        file.write_at(&[1, 2, 3, 4], 0)
            .expect("Failed to write to component file");
        file.flush().expect("Failed to flush component file");
    })
    .await
    .unwrap();

    debug!("Deleting {:?}", compiled_component_path);
    FileSystemBlobStorage::new(blob_dir.path())
        .await?
        .delete(
            "test",
            "delete-compiled-component",
            BlobStorageNamespace::CompilationCache,
            compiled_component_path.as_ref(),
        )
        .await
        .expect("Failed to delete compiled component");

    let executor = start_with_overrides(deps, &context, overrides).await?;

    debug!("Trying to invoke recovered worker");

    // trying to invoke the previously created worker
    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await;

    let err = result.expect_err("Expected ComponentParseFailed error");
    let err_msg = format!("{err}");
    assert!(
        err_msg.contains("failed to parse WebAssembly module"),
        "Expected ComponentParseFailed error, got: {err_msg}"
    );

    executor.check_oplog_is_queryable(&worker_id).await?;

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn long_running_poll_loop_works_as_expected(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let response = Arc::new(Mutex::new("initial".to_string()));
    let response_clone = response.clone();

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();

    let host_http_port = listener.local_addr().unwrap().port();

    let http_server = tokio::spawn(
        async move {
            let route = Router::new().route(
                "/poll",
                get(move || async move {
                    let body = response_clone.lock().unwrap();
                    body.clone()
                }),
            );

            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span(),
    );

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient2");
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());
    env.insert("RUST_BACKTRACE".to_string(), "1".to_string());

    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    executor.log_output(&worker_id).await?;

    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("first"))
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(10))
        .await?;

    {
        let mut response = response.lock().unwrap();
        *response = "first".to_string();
    }

    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(10))
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    http_server.abort();
    Ok(())
}

struct HttpPollServer {
    cancel: CancellationToken,
    thread: Option<std::thread::JoinHandle<anyhow::Result<()>>>,
}

impl HttpPollServer {
    fn stop(mut self) -> anyhow::Result<()> {
        self.cancel.cancel();
        self.join()
    }

    fn join(&mut self) -> anyhow::Result<()> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        thread
            .join()
            .map_err(|_| anyhow!("HTTP poll server thread panicked"))?
    }
}

impl Drop for HttpPollServer {
    fn drop(&mut self) {
        self.cancel.cancel();
        let _ = self.join();
    }
}

async fn start_http_poll_server(
    response: Arc<Mutex<String>>,
    forced_port: Option<u16>,
    stall_on_arrival: Option<usize>,
) -> anyhow::Result<(
    u16,
    HttpPollServer,
    tokio::sync::mpsc::UnboundedReceiver<Instant>,
)> {
    let (arrived_tx, arrived_rx) = tokio::sync::mpsc::unbounded_channel();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let cancel = CancellationToken::new();
    let thread_cancel = cancel.clone();
    let arrival_count = Arc::new(AtomicUsize::new(0));
    let thread = std::thread::Builder::new()
        .name("http-poll-server".to_string())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| anyhow!("Failed to build HTTP poll server runtime: {error}"))?;
            runtime.block_on(async move {
                let listener = match tokio::net::TcpListener::bind((
                    std::net::Ipv4Addr::UNSPECIFIED,
                    forced_port.unwrap_or(0),
                ))
                .await
                {
                    Ok(listener) => listener,
                    Err(error) => {
                        let message = format!("Failed to bind HTTP poll server: {error}");
                        let _ = started_tx.send(Err(message.clone()));
                        return Err(anyhow!(message));
                    }
                };
                let host_http_port = listener
                    .local_addr()
                    .map_err(|error| anyhow!("Failed to read HTTP poll server address: {error}"))?
                    .port();
                let _ = started_tx.send(Ok(host_http_port));
                let route = Router::new().route(
                    "/poll",
                    get(move || {
                        let arrived_tx = arrived_tx.clone();
                        let response = response.clone();
                        let arrival_count = arrival_count.clone();
                        async move {
                            let arrival = arrival_count.fetch_add(1, Ordering::Relaxed) + 1;
                            let body = response.lock().unwrap().clone();
                            let _ = arrived_tx.send(Instant::now());
                            if stall_on_arrival == Some(arrival) {
                                std::future::pending::<()>().await;
                            }
                            body
                        }
                    }),
                );

                tokio::select! {
                    _ = thread_cancel.cancelled() => Ok(()),
                    result = axum::serve(listener, route) => {
                        result.map_err(|error| anyhow!("HTTP poll server failed: {error}"))
                    }
                }
            })
        })
        .map_err(|error| anyhow!("Failed to spawn HTTP poll server thread: {error}"))?;
    let server = HttpPollServer {
        cancel,
        thread: Some(thread),
    };
    let host_http_port = started_rx
        .await
        .map_err(|_| anyhow!("HTTP poll server stopped before reporting its port"))?
        .map_err(|error| anyhow!(error))?;

    Ok((host_http_port, server, arrived_rx))
}

async fn wait_for_http_polls(
    arrived: &mut tokio::sync::mpsc::UnboundedReceiver<Instant>,
    arrivals: &mut Vec<Instant>,
    count: usize,
) -> anyhow::Result<()> {
    while arrivals.len() < count {
        arrivals.push(
            arrived
                .recv()
                .await
                .ok_or_else(|| anyhow!("HTTP poll server stopped before the next request"))?,
        );
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn long_running_poll_loop_http_failures_are_retried(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_customized(
        deps,
        &context,
        None,
        Some(RetryConfig {
            max_attempts: 30,
            min_delay: Duration::from_millis(100),
            max_delay: Duration::from_millis(500),
            multiplier: 1.5,
            max_jitter_factor: None,
        }),
        None,
        None,
        None,
    )
    .await?;

    let response = Arc::new(Mutex::new("initial".to_string()));

    let (host_http_port, http_server, mut poll_arrivals) =
        start_http_poll_server(response.clone(), None, Some(3)).await?;

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient2");
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());
    env.insert("POLL_DELAY_NANOS".to_string(), "10000000".to_string());
    env.insert("RUST_BACKTRACE".to_string(), "1".to_string());

    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let (mut rx, _abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    executor
        .invoke_agent(
            &component,
            &agent_id,
            "start_polling",
            data_value!("stop now"),
        )
        .await?;

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match rx.recv().await {
                Some(Some(event))
                    if stdout_event_matching(&event, "Calling the poll endpoint\n") =>
                {
                    return Ok(());
                }
                Some(Some(_)) => {}
                _ => return Err(anyhow!("Poll-loop output ended before the first request")),
            }
        }
    })
    .await
    .map_err(|_| anyhow!("Timed out waiting for poll loop to start"))??;

    let initial_wait_started = Instant::now();
    let mut initial_arrivals = Vec::with_capacity(3);
    tokio::time::timeout(
        Duration::from_secs(2),
        wait_for_http_polls(&mut poll_arrivals, &mut initial_arrivals, 3),
    )
    .await
    .map_err(|_| {
        let handler_span = initial_arrivals
            .first()
            .zip(initial_arrivals.last())
            .map(|(first, last)| last.duration_since(*first));
        anyhow!(
            "Only {}/3 polls arrived in 2 seconds after guest readiness (elapsed {:?}, handler span {:?})",
            initial_arrivals.len(),
            initial_wait_started.elapsed(),
            handler_span
        )
    })??;

    // Kill the HTTP server
    http_server.stop()?;

    // Wait more than the poll cycle time
    tokio::time::sleep(Duration::from_secs(1)).await;

    // Restart the HTTP server (TODO: another test could have taken the port for now - we need to retry until we can bind again)
    let (_, http_server, mut poll_arrivals) =
        start_http_poll_server(response.clone(), Some(host_http_port), None).await?;

    // Wait until more polls are coming in
    let restart_wait_started = Instant::now();
    let mut restarted_arrivals = Vec::with_capacity(3);
    tokio::time::timeout(
        Duration::from_secs(30),
        wait_for_http_polls(&mut poll_arrivals, &mut restarted_arrivals, 3),
    )
    .await
    .map_err(|_| {
        let handler_span = restarted_arrivals
            .first()
            .zip(restarted_arrivals.last())
            .map(|(first, last)| last.duration_since(*first));
        anyhow!(
            "Only {}/3 polls arrived in 30 seconds after server restart (elapsed {:?}, handler span {:?})",
            restarted_arrivals.len(),
            restart_wait_started.elapsed(),
            handler_span
        )
    })??;

    // Finish signal

    {
        let mut response = response.lock().unwrap();
        *response = "stop now".to_string();
    }

    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(30))
        .await?;

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let invocation_start = oplog
        .iter()
        .position(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .ok_or_else(|| anyhow!("polling invocation start is missing from the oplog"))?;
    let invocation_end = oplog
        .iter()
        .rposition(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .ok_or_else(|| anyhow!("polling invocation end is missing from the oplog"))?;
    assert!(
        oplog[invocation_start..=invocation_end]
            .iter()
            .any(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::Error(error)
                    if error.kind == OplogErrorKind::Invocation
                        && error.error.contains("in-function retry")
            )),
        "polling invocation did not persist evidence of retrying an HTTP failure"
    );

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    http_server.stop()?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn long_running_poll_loop_works_as_expected_async_http(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let response = Arc::new(Mutex::new("initial".to_string()));
    let response_clone = response.clone();

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();

    let host_http_port = listener.local_addr().unwrap().port();

    let http_server = tokio::spawn(
        async move {
            let route = Router::new().route(
                "/poll",
                get(move || async move {
                    let body = response_clone.lock().unwrap();
                    body.clone()
                }),
            );

            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span(),
    );

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient3");
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());
    env.insert("RUST_BACKTRACE".to_string(), "1".to_string());

    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    executor.log_output(&worker_id).await?;

    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("first"))
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(10))
        .await?;

    {
        let mut response = response.lock().unwrap();
        *response = "first".to_string();
    }

    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(10))
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    http_server.abort();
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout(300_000)]
async fn long_running_poll_loop_interrupting_and_resuming_by_second_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let response = Arc::new(Mutex::new("initial".to_string()));
    let response_clone = response.clone();

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();

    let host_http_port = listener.local_addr().unwrap().port();

    let http_server = tokio::spawn(
        async move {
            let route = Router::new().route(
                "/poll",
                get(move || async move {
                    let body = response_clone.lock().unwrap();
                    body.clone()
                }),
            );

            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span(),
    );

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient2");
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let (mut rx, _abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("first"))
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(20))
        .await?;

    // Running can describe initialization before the poll invocation starts.
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut saw_call = false;
        let mut saw_initial = false;
        while !(saw_call && saw_initial) {
            match rx.recv().await {
                Some(Some(event)) => {
                    if stdout_event_matching(&event, "Calling the poll endpoint\n") {
                        saw_call = true;
                    } else if stdout_event_matching(&event, "Received initial\n") {
                        saw_initial = true;
                    }
                }
                _ => {
                    return Err(anyhow!("Did not receive expected poll-loop log events"));
                }
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| anyhow!("Timed out waiting for poll loop to start"))??;

    let values1 = executor
        .get_running_workers_metadata(
            &worker_id.environment_id,
            &agent_id.agent_type,
            Some(AgentFilter::new_key(
                StringFilterComparator::Equal,
                agent_id.to_string(),
            )),
        )
        .await?;

    executor.interrupt(&worker_id).await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Interrupted, Duration::from_secs(5))
        .await?;

    let values2 = executor
        .get_running_workers_metadata(
            &worker_id.environment_id,
            &agent_id.agent_type,
            Some(AgentFilter::new_key(
                StringFilterComparator::Equal,
                agent_id.to_string(),
            )),
        )
        .await?;

    executor
        .invoke_agent(
            &component,
            &agent_id,
            "start_polling",
            data_value!("second"),
        )
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(20))
        .await?;

    let (mut rx, _abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    {
        let mut response = response.lock().unwrap();
        *response = "first".to_string();
    }

    // wait for the first invocation to finish
    {
        let mut found = false;
        while !found {
            match rx.recv().await {
                Some(Some(event)) => {
                    if stdout_event_matching(&event, "Poll loop finished\n") {
                        found = true;
                    }
                }
                _ => {
                    return Err(anyhow!("Did not receive the expected log events"));
                }
            }
        }
    }

    {
        let mut response = response.lock().unwrap();
        *response = "second".to_string();
    }

    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(20))
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    http_server.abort();

    assert!(!values1.is_empty());
    // first running
    assert!(values2.is_empty());
    // first interrupted
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn long_running_poll_loop_connection_breaks_on_interrupt(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let response = Arc::new(Mutex::new("initial".to_string()));
    let response_clone = response.clone();

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();

    let host_http_port = listener.local_addr().unwrap().port();

    let http_server = tokio::spawn(
        async move {
            let route = Router::new().route(
                "/poll",
                get(move || async move {
                    let body = response_clone.lock().unwrap();
                    body.clone()
                }),
            );

            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span(),
    );

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient2");
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let (mut rx, _abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("first"))
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(10))
        .await?;

    {
        let mut found1 = false;
        let mut found2 = false;
        while !(found1 && found2) {
            match rx.recv().await {
                Some(Some(event)) => {
                    if stdout_event_matching(&event, "Calling the poll endpoint\n") {
                        found1 = true;
                    } else if stdout_event_matching(&event, "Received initial\n") {
                        found2 = true;
                    }
                }
                _ => {
                    return Err(anyhow!("Did not receive the expected log events"));
                }
            }
        }
    }

    executor.interrupt(&worker_id).await?;

    drain_connection(rx).await;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    http_server.abort();
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn long_running_poll_loop_connection_retry_does_not_resume_interrupted_worker(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let response = Arc::new(Mutex::new("initial".to_string()));
    let response_clone = response.clone();

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();

    let host_http_port = listener.local_addr().unwrap().port();

    let http_server = tokio::spawn(
        async move {
            let route = Router::new().route(
                "/poll",
                get(move || async move {
                    let body = response_clone.lock().unwrap();
                    body.clone()
                }),
            );

            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span(),
    );

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient2");
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let (mut rx, _abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("first"))
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(30))
        .await?;

    // Wait for the poll loop to actually start before interrupting
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut saw_call = false;
        let mut saw_initial = false;
        while !(saw_call && saw_initial) {
            match rx.recv().await {
                Some(Some(event)) => {
                    if stdout_event_matching(&event, "Calling the poll endpoint\n") {
                        saw_call = true;
                    } else if stdout_event_matching(&event, "Received initial\n") {
                        saw_initial = true;
                    }
                }
                _ => {
                    return Err(anyhow!("Did not receive expected poll-loop log events"));
                }
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| anyhow!("Timed out waiting for poll loop to start"))??;

    executor.interrupt(&worker_id).await?;

    // Drain the log stream with a timeout to verify it terminates naturally after interrupt
    tokio::time::timeout(Duration::from_secs(30), drain_connection(rx))
        .await
        .map_err(|_| anyhow!("Timed out waiting for log stream termination after interrupt"))?;

    let status1 = executor.get_worker_metadata(&worker_id).await?;

    {
        let result = executor.capture_output_with_termination(&worker_id).await;
        assert!(result.is_err());
    };

    sleep(Duration::from_secs(2)).await;
    let status2 = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    http_server.abort();

    assert_eq!(status1.status, AgentStatus::Interrupted);
    assert_eq!(status2.status, AgentStatus::Interrupted);

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn long_running_poll_loop_connection_can_be_restored_after_resume(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let response = Arc::new(Mutex::new("initial".to_string()));
    let response_clone = response.clone();

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();

    let host_http_port = listener.local_addr().unwrap().port();

    let http_server = tokio::spawn(
        async move {
            let route = Router::new().route(
                "/poll",
                get(move || async move {
                    let body = response_clone.lock().unwrap();
                    body.clone()
                }),
            );

            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span(),
    );

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient2");
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let (mut rx, _abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("first"))
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(10))
        .await?;

    // AgentStatus::Running is set when the invocation is recorded, before the guest
    // reaches the poll loop. Wait for the first loop iteration so interrupting this
    // worker reliably exercises the interrupted-connection path instead of racing a
    // not-yet-started invocation.
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut saw_call = false;
        let mut saw_initial = false;
        while !(saw_call && saw_initial) {
            match rx.recv().await {
                Some(Some(event)) => {
                    if stdout_event_matching(&event, "Calling the poll endpoint\n") {
                        saw_call = true;
                    } else if stdout_event_matching(&event, "Received initial\n") {
                        saw_initial = true;
                    }
                }
                _ => {
                    return Err(anyhow!("Did not receive expected poll-loop log events"));
                }
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| anyhow!("Timed out waiting for poll loop to start"))??;

    executor.interrupt(&worker_id).await?;

    tokio::time::timeout(Duration::from_secs(30), drain_connection(rx))
        .await
        .map_err(|_| anyhow!("Timed out waiting for log stream termination after interrupt"))?;
    let status2 = executor.get_worker_metadata(&worker_id).await?;

    executor.resume(&worker_id, false).await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(10))
        .await?;

    let (mut rx, _abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    // wait for one loop to finish
    {
        let mut found1 = false;
        let mut found2 = false;
        while !(found1 && found2) {
            match rx.recv().await {
                Some(Some(event)) => {
                    if stdout_event_matching(&event, "Calling the poll endpoint\n") {
                        found1 = true;
                    } else if stdout_event_matching(&event, "Received initial\n") {
                        found2 = true;
                    }
                }
                _ => {
                    return Err(anyhow!("Did not receive the expected log events"));
                }
            }
        }
    }

    // check we are getting the full last loop
    {
        let mut found1 = false;
        let mut found2 = false;
        let mut found3 = false;
        while !(found1 && found2 && found3) {
            match rx.recv().await {
                Some(Some(event)) => {
                    if stdout_event_matching(&event, "Calling the poll endpoint\n") {
                        found1 = true;
                    } else if stdout_event_matching(&event, "Received first\n") {
                        found2 = true;
                    } else if stdout_event_matching(&event, "Poll loop finished\n") {
                        found3 = true;
                    }

                    if found1 && !found2 {
                        // change the response. Next loop will be the last
                        {
                            let mut response = response.lock().unwrap();
                            *response = "first".to_string();
                        }
                    }
                }
                _ => {
                    return Err(anyhow!("Did not receive the expected log events"));
                }
            }
        }
    }

    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(5))
        .await?;

    let status4 = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    http_server.abort();

    assert_eq!(status2.status, AgentStatus::Interrupted);
    assert_eq!(status4.status, AgentStatus::Idle);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn long_running_poll_loop_worker_can_be_deleted_after_interrupt(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let response = Arc::new(Mutex::new("initial".to_string()));
    let response_clone = response.clone();

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();

    let host_http_port = listener.local_addr().unwrap().port();

    let http_server = tokio::spawn(
        async move {
            let route = Router::new().route(
                "/poll",
                get(move || async move {
                    let body = response_clone.lock().unwrap();
                    body.clone()
                }),
            );

            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span(),
    );

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient2");
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let (mut rx, _abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("first"))
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(10))
        .await?;

    // Running can describe initialization before the poll invocation starts.
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut saw_call = false;
        let mut saw_initial = false;
        while !(saw_call && saw_initial) {
            match rx.recv().await {
                Some(Some(event)) => {
                    if stdout_event_matching(&event, "Calling the poll endpoint\n") {
                        saw_call = true;
                    } else if stdout_event_matching(&event, "Received initial\n") {
                        saw_initial = true;
                    }
                }
                _ => {
                    return Err(anyhow!("Did not receive expected poll-loop log events"));
                }
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| anyhow!("Timed out waiting for poll loop to start"))??;

    tokio::time::timeout(Duration::from_secs(30), executor.interrupt(&worker_id))
        .await
        .map_err(|_| anyhow!("Timed out interrupting poll-loop worker"))??;

    tokio::time::timeout(Duration::from_secs(30), drain_connection(rx))
        .await
        .map_err(|_| anyhow!("Timed out waiting for log stream termination after interrupt"))?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    executor.delete_worker(&worker_id).await?;
    let metadata = executor.get_worker_metadata(&worker_id).await;

    drop(executor);
    http_server.abort();

    assert!(metadata.is_err());
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn counter_resource_test_1(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let agent_id = agent_key!("RpcCounter", "counter1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    executor
        .invoke_and_await_agent(&component, &agent_id, "inc_by", data_value!(5u64))
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "get_value", data_value!())
        .await?;

    let result_value = result.into_typed::<u64>()?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    assert_eq!(result_value, 5);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn reconstruct_interrupted_state(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[dimension(durable_storage)] durable_storage: &Arc<PersistentStorage>,
) -> anyhow::Result<()> {
    use futures::StreamExt;

    let context = TestContext::new(last_unique_id);
    let executor = durable_storage.start(deps, &context, None).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Clocks", "interruption-2");
    let warmup_key = IdempotencyKey::fresh();
    let interrupted_key = IdempotencyKey::fresh();
    let fresh_key = IdempotencyKey::fresh();
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // Warmup: ensure the agent constructor has completed before we invoke the
    // long-running function we intend to interrupt.
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &warmup_key,
            "sleep_for",
            data_value!(0.0f64),
        )
        .await?;

    let output = tokio_stream::wrappers::UnboundedReceiverStream::new(
        executor.capture_output(&worker_id).await?,
    );
    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let invocation_key = interrupted_key.clone();
    let fiber = tokio::spawn(
        async move {
            executor_clone
                .invoke_and_await_agent_with_key(
                    &component_clone,
                    &agent_id_clone,
                    &invocation_key,
                    "interruption",
                    data_value!(),
                )
                .await
        }
        .in_current_span(),
    );

    assert!(
        tokio::time::timeout(
            Duration::from_secs(30),
            output.any(|event| futures::future::ready(stdout_event_matching(
                &event,
                "Starting interruption test\n"
            )))
        )
        .await?,
        "the interrupted method must enter the guest before the interrupt"
    );

    executor.interrupt(&worker_id).await?;
    let result = fiber.await?;

    let before = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let expected_keys = [
        constructor_key(&before),
        executor
            .external_invocation_key(&worker_id.agent_id, &warmup_key, "sleep_for")
            .await?,
        executor
            .external_invocation_key(&worker_id.agent_id, &interrupted_key, "interruption")
            .await?,
        executor
            .external_invocation_key(&worker_id.agent_id, &fresh_key, "sleep_for")
            .await?,
    ];
    executor.shutdown_and_wait_for_invocation_loops().await?;
    executor.remove_cached_status(&worker_id.agent_id).await?;
    drop(executor);
    let executor = durable_storage.start(deps, &context, None).await?;

    let status = executor.get_worker_metadata(&worker_id).await?.status;

    assert!(result.is_err());
    let err_msg = format!("{}", result.err().unwrap());
    assert!(err_msg.contains("Interrupted via the Golem API"));
    assert_eq!(status, AgentStatus::Interrupted);

    let after = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(after, before);

    executor.resume(&worker_id, false).await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(30))
        .await?;
    let completed = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &interrupted_key,
            "interruption",
            data_value!(),
        )
        .await?;
    assert_eq!(completed.into_typed::<String>()?, "done");
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &fresh_key,
            "sleep_for",
            data_value!(0.0f64),
        )
        .await?;
    let recovered = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_settled_history(&recovered, &expected_keys);
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn losing_redis_ends_cached_sessions_but_preserves_agent_state(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[dimension(durable_storage)] durable_storage: &Arc<PersistentStorage>,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = durable_storage.start_with_cache(deps, &context).await?;
    let entered = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let _http_server = AbortOnDropHandle::new(tokio::spawn({
        let entered = entered.clone();
        let release = release.clone();
        let requests = requests.clone();
        async move {
            let route = Router::new().route(
                "/post-example",
                axum::routing::post(move || {
                    let entered = entered.clone();
                    let release = release.clone();
                    let requests = requests.clone();
                    async move {
                        requests.fetch_add(1, Ordering::SeqCst);
                        entered.add_permits(1);
                        release.acquire().await.unwrap().forget();
                        axum::Json(serde_json::json!({
                            "percentage": 17.5,
                            "message": "cache loss did not interrupt the request"
                        }))
                    }
                }),
            );
            axum::serve(listener, route).await.unwrap();
        }
    }));
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("GolemWasiHttp", "cache-loss");
    let keys = [(); 6].map(|()| IdempotencyKey::fresh());
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), port.to_string())]),
            Vec::new(),
        )
        .await?;
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &keys[0],
            "increment",
            data_value!(),
        )
        .await?;
    let before = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let expected_keys = futures::future::try_join_all(
        keys.iter()
            .zip([
                "increment",
                "run",
                "get_count",
                "get_count",
                "increment",
                "get_count",
            ])
            .map(|(key, method)| {
                executor.external_invocation_key(&worker_id.agent_id, key, method)
            }),
    )
    .await?;
    let expected_keys = expected_keys
        .into_iter()
        .chain([constructor_key(&before)])
        .collect::<Box<[_]>>();

    let redis_pool = RedisPool::configured(&RedisConfig {
        host: deps.redis.public_host(),
        port: deps.redis.public_port(),
        key_prefix: context.redis_prefix(),
        ..Default::default()
    })
    .await?;
    let oidc = OidcFixture::start().await?;
    let scheme = Arc::new(SecuritySchemeDetails {
        id: SecuritySchemeId::new(),
        revision: SecuritySchemeRevision::INITIAL,
        name: SecuritySchemeName("cache-loss-sign-in".into()),
        provider_type: Provider::custom("fixture".into(), oidc.issuer.to_string())
            .map_err(anyhow::Error::msg)?,
        client_id: ClientId::new("fixture-client".into()),
        client_secret: ClientSecret::new("fixture-secret".into()),
        redirect_url: RedirectUrl::new("http://cache-loss.example.com/oidc/callback".into())?,
        scopes: vec![Scope::new("email".into())],
        login: SecuritySchemeLogin::Cookie(golem_schema::Empty {}),
    });
    let protected_route = ResolvedRouteEntry {
        domain: Domain("cache-loss.example.com".into()),
        public_scheme: "http".into(),
        public_authority: "cache-loss.example.com".into(),
        route: Arc::new(RichCompiledRoute {
            account_id: AccountId::new(),
            account_email: AccountEmail::new("owner@example.com"),
            environment_id: context.default_environment_id,
            deployment_revision: DeploymentRevision::INITIAL,
            route_id: 1,
            route_match: golem_common::model::agent::HttpMethod::Method(
                golem_schema::http::HttpMethod::Get(Default::default()),
            )
            .into(),
            path: vec![PathSegment::Literal {
                value: "protected".into(),
            }],
            behavior: RichRouteBehaviour::WebhookCallback(WebhookCallbackBehaviour {
                component_id: component.id,
            }),
            security: RichRouteSecurity::SecurityScheme(RichSecuritySchemeRouteSecurity {
                security_scheme: scheme.clone(),
            }),
            cors: CorsOptions {
                allowed_patterns: Vec::new(),
            },
        }),
        captured_path_parameters: Vec::new(),
        request_target: golem_schema::http::HttpRequestTarget::parse("/protected")
            .map_err(anyhow::Error::msg)?,
        openapi_inputs: None,
    };
    let oidc_handler = OidcHandler::new(
        Arc::new(RedisSessionStore::new(
            redis_pool.clone(),
            Expiration::EX(300),
        )),
        Arc::new(DefaultIdentityProvider),
    );
    let mut unauthenticated =
        RichRequest::new(poem::Request::builder().uri_str("/protected").finish());
    let redirect = oidc_handler
        .apply_oidc_incoming_middleware(&mut unauthenticated, &protected_route)
        .await?
        .expect("a protected route must require sign-in");
    assert!(unauthenticated.authenticated_session().is_none());
    assert_eq!(redirect.status, http::StatusCode::FOUND);
    let provider = OidcFixture::client_without_redirects()
        .get(redirect.headers[http::header::LOCATION].to_str()?)
        .send()
        .await?;
    let callback_url = url::Url::parse(provider.headers()[http::header::LOCATION].to_str()?)?;
    let mut callback = RichRequest::new(
        poem::Request::builder()
            .uri_str(format!(
                "{}?{}",
                callback_url.path(),
                callback_url.query().unwrap()
            ))
            .finish(),
    );
    let callback = oidc_handler
        .handle_oidc_callback_behaviour(&mut callback, &protected_route, &scheme)
        .await?;
    assert_eq!(callback.status, http::StatusCode::FOUND);
    let cookie = callback.headers[http::header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .expect("sign-in cookie");
    let authenticated_request = || {
        RichRequest::new(
            poem::Request::builder()
                .uri_str("/protected")
                .header(http::header::COOKIE, cookie)
                .finish(),
        )
    };
    let mut authenticated = authenticated_request();
    assert!(
        oidc_handler
            .apply_oidc_incoming_middleware(&mut authenticated, &protected_route)
            .await?
            .is_none()
    );
    assert_eq!(
        authenticated.authenticated_session().unwrap().subject,
        "fixture-user"
    );

    let invocation = AbortOnDropHandle::new(tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let agent_id = agent_id.clone();
        let key = keys[1].clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(&component, &agent_id, &key, "run", data_value!())
                .await
        }
    }));
    tokio::time::timeout(Duration::from_secs(30), entered.acquire())
        .await??
        .forget();

    let mut redis = deps.redis.get_async_connection(0).await;
    let redis_keys: Vec<String> = redis::cmd("KEYS")
        .arg(format!("{}*", context.redis_prefix()))
        .query_async(&mut redis)
        .await?;
    assert!(!redis_keys.is_empty());
    let removed: u64 = redis::cmd("DEL")
        .arg(redis_keys)
        .query_async(&mut redis)
        .await?;
    assert!(removed > 0);
    let mut expired = authenticated_request();
    let sign_in = oidc_handler
        .apply_oidc_incoming_middleware(&mut expired, &protected_route)
        .await?
        .expect("the lost sign-in session must not authenticate the cookie");
    assert_eq!(sign_in.status, http::StatusCode::FOUND);
    assert!(expired.authenticated_session().is_none());
    let sign_in_url = url::Url::parse(sign_in.headers[http::header::LOCATION].to_str()?)?;
    assert_eq!(sign_in_url.origin(), oidc.issuer.origin());
    assert_eq!(sign_in_url.path(), "/authorize");
    release.add_permits(1);
    invocation.await??;
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    let agent = CacheLossAgent {
        component,
        agent_id,
        worker_id,
        keys,
        expected_keys,
    };
    cache_loss_before_restart(executor, &agent).await?;
    let redis_keys: Vec<String> = redis::cmd("KEYS")
        .arg(format!("{}*", context.redis_prefix()))
        .query_async(&mut redis)
        .await?;
    if !redis_keys.is_empty() {
        let _: u64 = redis::cmd("DEL")
            .arg(redis_keys)
            .query_async(&mut redis)
            .await?;
    }
    let executor = durable_storage.start_with_cache(deps, &context).await?;
    cache_loss_after_restart(&executor, &agent).await?;
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    Ok(())
}

struct CacheLossAgent {
    component: ComponentDto,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
    keys: [IdempotencyKey; 6],
    expected_keys: Box<[InvocationId]>,
}

async fn cache_loss_before_restart(
    executor: TestWorkerExecutor,
    agent: &CacheLossAgent,
) -> anyhow::Result<()> {
    let count = executor
        .invoke_and_await_agent_with_key(
            &agent.component,
            &agent.agent_id,
            &agent.keys[2],
            "get_count",
            data_value!(),
        )
        .await?;
    assert_eq!(count.into_typed::<u64>()?, 1);
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(executor);
    Ok(())
}

async fn cache_loss_after_restart(
    executor: &TestWorkerExecutor,
    agent: &CacheLossAgent,
) -> anyhow::Result<()> {
    let count = executor
        .invoke_and_await_agent_with_key(
            &agent.component,
            &agent.agent_id,
            &agent.keys[3],
            "get_count",
            data_value!(),
        )
        .await?;
    assert_eq!(count.into_typed::<u64>()?, 1);
    executor
        .invoke_and_await_agent_with_key(
            &agent.component,
            &agent.agent_id,
            &agent.keys[4],
            "increment",
            data_value!(),
        )
        .await?;
    let count = executor
        .invoke_and_await_agent_with_key(
            &agent.component,
            &agent.agent_id,
            &agent.keys[5],
            "get_count",
            data_value!(),
        )
        .await?;
    assert_eq!(count.into_typed::<u64>()?, 2);
    let entries = executor
        .get_oplog(&agent.worker_id, OplogIndex::INITIAL)
        .await?;
    assert_settled_history(&entries, &agent.expected_keys);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn invocation_queue_is_persistent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let response = Arc::new(Mutex::new("initial".to_string()));
    let response_clone = response.clone();
    let first_poll_release = Arc::new(tokio::sync::Semaphore::new(0));
    let first_poll_release_clone = first_poll_release.clone();
    let (first_poll_entered_tx, first_poll_entered_rx) = tokio::sync::oneshot::channel();
    let first_poll_entered_tx = Arc::new(Mutex::new(Some(first_poll_entered_tx)));

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();

    let host_http_port = listener.local_addr().unwrap().port();

    let http_server = tokio::spawn(
        async move {
            let route = Router::new().route(
                "/poll",
                get(move || {
                    let first_poll_release = first_poll_release_clone.clone();
                    let first_poll_entered_tx = first_poll_entered_tx.clone();
                    async move {
                        let first_poll = first_poll_entered_tx.lock().unwrap().take();
                        if let Some(entered) = first_poll {
                            let _ = entered.send(());
                            let permit = first_poll_release.acquire().await.unwrap();
                            permit.forget();
                        }
                        response_clone.lock().unwrap().clone()
                    }
                }),
            );

            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span(),
    );

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient2");
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    executor.log_output(&worker_id).await?;

    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("done"))
        .await?;

    tokio::time::timeout(Duration::from_secs(10), first_poll_entered_rx).await??;

    executor
        .invoke_agent(&component, &agent_id, "increment", data_value!())
        .await?;

    executor
        .invoke_agent(&component, &agent_id, "increment", data_value!())
        .await?;

    executor
        .invoke_agent(&component, &agent_id, "increment", data_value!())
        .await?;

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let metadata = executor.get_worker_metadata(&worker_id).await?;
            if metadata.pending_invocation_count == 3 {
                break Ok::<(), WorkerExecutorError>(());
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await??;

    executor.interrupt(&worker_id).await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Interrupted, Duration::from_secs(5))
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    {
        let mut response = response.lock().unwrap();
        *response = "done".to_string();
    }
    first_poll_release.add_permits(1);

    drop(executor);
    let executor = start(deps, &context).await?;

    executor
        .invoke_agent(&component, &agent_id, "increment", data_value!())
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
        .await?;

    http_server.abort();

    assert_eq!(result.into_typed::<u64>()?, 4u64);

    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn invalid_fresh_invocations_leave_no_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::agent::{AgentMethodInput, JsonMethodInput};

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let counter = agent_key!("Counter", "invalid-fresh-call");
    let worker_id = executor.keyed_agent_id(component.environment_id, &counter)?;
    for (method, params) in [
        ("WRONG", data_value!()),
        ("increment", data_value!("unexpected")),
    ] {
        assert!(
            executor
                .invoke_and_await_agent(&component, &counter, method, params)
                .await
                .is_err()
        );
        assert!(executor.get_worker_metadata(&worker_id).await.is_err());
        assert!(executor.stored_oplog(&worker_id.agent_id).await.is_empty());
        assert_eq!(executor.instance_load_count(&worker_id.agent_id), 0);
    }
    let json =
        AgentMethodInput::PublicJson(JsonMethodInput::capture(br#"{"unexpected":7}"#).unwrap());
    let start = golem_api_grpc::proto::golem::worker::InvocationStart {
        target: Some(golem_api_grpc::proto::golem::worker::AgentTarget {
            target: Some(
                golem_api_grpc::proto::golem::worker::agent_target::Target::Key(
                    counter.clone().try_into().map_err(anyhow::Error::msg)?,
                ),
            ),
        }),
        method_name: Some("increment".into()),
        captured_method_input: Some(
            golem_common::serialization::serialize(&json).map_err(anyhow::Error::msg)?,
        ),
        component_id: Some(component.id.into()),
        environment_id: Some(component.environment_id.into()),
        component_owner_account_id: Some(component.account_id.into()),
        auth_ctx: Some(executor.auth_ctx().into()),
        caller: Some(golem_common::model::caller::Caller::anonymous().into()),
        request_key: Some(golem_common::model::InvocationRequestKey::external(None, None).into()),
        mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
        ..Default::default()
    };
    assert!(executor.invoke_agent_session(start).await.is_err());
    assert!(executor.get_worker_metadata(&worker_id).await.is_err());
    assert!(executor.stored_oplog(&worker_id.agent_id).await.is_empty());
    assert_eq!(executor.instance_load_count(&worker_id.agent_id), 0);

    let (valid, invalid) = tokio::join!(
        executor.invoke_and_await_agent(&component, &counter, "increment", data_value!()),
        executor.invoke_and_await_agent(&component, &counter, "WRONG", data_value!()),
    );
    assert_eq!(valid?.into_typed::<u32>()?, 1);
    assert!(invalid.is_err());
    assert_eq!(executor.instance_load_count(&worker_id.agent_id), 1);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn fenced_pre_guest_rejection_does_not_publish_a_recorded_rejection(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::OplogEntry;

    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.oplog.max_operations_before_commit = 100_000;
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let name = agent_key!("Counter", "fenced-pre-guest-rejection");
    executor
        .invoke_and_await_agent(&component, &name, "count", data_value!())
        .await?;
    let id = executor.keyed_agent_id(component.environment_id, &name)?;
    let mut rejection = executor
        .gate_before_next_oplog_commit(&id.agent_id, |entry| {
            matches!(
                entry,
                OplogEntry::Error {
                    error: golem_common::model::oplog::AgentError::InvalidRequest(_),
                    ..
                }
            )
        })
        .await;
    let invoke = {
        let executor = executor.clone();
        let component = component.clone();
        let name = name.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(&component, &name, "WRONG", data_value!())
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(20), rejection.entered()).await?;
    take_agent_oplog_over_at_epoch(deps, &context, &id, 1).await?;
    rejection.release();
    let error = tokio::time::timeout(Duration::from_secs(20), invoke)
        .await??
        .expect_err("a refused rejection commit must not succeed");
    let details = format!("{error:#}");
    assert!(
        details.contains("fenced") || details.contains("Sharding not ready"),
        "{details}"
    );
    assert!(
        !executor
            .stored_oplog(&id.agent_id)
            .await
            .iter()
            .any(|entry| matches!(
                entry,
                OplogEntry::Error {
                    error: golem_common::model::oplog::AgentError::InvalidRequest(_),
                    ..
                }
            ))
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn invoke_with_non_existing_function(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::AgentInvocation;
    use golem_common::model::caller::Caller;
    use golem_common::model::oplog::{AgentError, OplogEntry};
    use golem_worker_executor::model::LookupResult;

    let context = TestContext::new(last_unique_id);
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.invocation_results.recent_capacity = 1;
            config.invocation_results.hydrated_cache_capacity = 0;
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let counter_id = agent_key!("Counter", "invoke-with-non-existing-function");
    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;

    executor
        .invoke_and_await_agent(&component, &counter_id, "count", data_value!())
        .await?;
    let loads = executor.instance_load_count(&worker_id.agent_id);

    // Queue directly so the selected Store rejects this method.
    let rejected_key = InvocationId(uuid::Uuid::new_v4());
    let cancelled_key = InvocationId(uuid::Uuid::new_v4());
    let invocation = |key, method_name: &str| AgentInvocation::AgentMethod {
        idempotency_key: key,
        method_name: method_name.to_string(),
        allow_streams: false,
        input: SchemaValue::Record { fields: vec![] }.try_into().unwrap(),
        invocation_context: InvocationContextStack::fresh(),
        caller: Caller::anonymous(),
        scope_card: None,
    };
    let worker = executor.active_agent(&worker_id).await.unwrap().primary();
    let rejection = worker
        .clone()
        .invoke_and_await(invocation(rejected_key, "WRONG"))
        .await
        .unwrap_err();
    assert!(
        matches!(&rejection, WorkerExecutorError::InvalidRequest { details }
        if details.contains("WRONG") && details.contains("not found"))
    );
    let oplog = executor.stored_oplog(&worker_id.agent_id).await;
    assert!(oplog.windows(2).any(|pair| matches!(
        (&pair[0], &pair[1]),
        (
            OplogEntry::CancelPendingInvocation { invocation_id: cancelled, .. },
            OplogEntry::Error {
                kind: OplogErrorKind::Invocation,
                invocation_id: Some(rejected),
                error: AgentError::InvalidRequest(details),
                ..
            }
        ) if *cancelled == rejected_key && *rejected == rejected_key && details.contains("WRONG")
    )));
    worker
        .schedule_invocation(
            invocation(cancelled_key, "increment"),
            jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1),
        )
        .await?;
    worker.cancel_invocation(cancelled_key).await?;

    // The public ingress still returns a typed error for the same invalid method.
    let failure = executor
        .invoke_and_await_agent(&component, &counter_id, "WRONG", data_value!())
        .await;

    // Then we invoke an existing function, to prove the worker should not be in failed state
    let success = executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;

    assert!(failure.is_err());
    assert_eq!(success.into_typed::<u32>()?, 1);
    assert_eq!(executor.instance_load_count(&worker_id.agent_id), loads);

    for input in [
        SchemaValue::Record {
            fields: vec![SchemaValue::String("unexpected".into())],
        }
        .try_into()
        .unwrap(),
        golem_common::model::agent::AgentMethodInput::PublicJson(
            golem_common::model::agent::JsonMethodInput::capture(br#"{"unexpected":7}"#).unwrap(),
        ),
    ] {
        let mut rejected = invocation(InvocationId(uuid::Uuid::new_v4()), "increment");
        if let AgentInvocation::AgentMethod { input: value, .. } = &mut rejected {
            *value = input;
        }
        assert!(worker.clone().invoke_and_await(rejected).await.is_err());
    }
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &counter_id, "count", data_value!())
            .await?
            .into_typed::<u32>()?,
        1
    );
    assert_eq!(executor.instance_load_count(&worker_id.agent_id), loads);

    drop(worker);
    executor.release().await?;
    let executor = start_with_overrides(deps, &context, overrides).await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
            .await?
            .into_typed::<u32>()?,
        2
    );
    let worker = executor.active_agent(&worker_id).await.unwrap().primary();
    assert_eq!(
        worker.lookup_invocation_result(&rejected_key).await?,
        LookupResult::Complete(Err(rejection.clone()))
    );
    let rejected_entries = |entries: Vec<OplogEntry>| {
        entries
            .into_iter()
            .filter(|entry| match entry {
                OplogEntry::PendingAgentInvocation { invocation_id, .. }
                | OplogEntry::CancelPendingInvocation { invocation_id, .. } => {
                    *invocation_id == rejected_key
                }
                OplogEntry::Error { invocation_id, .. } => {
                    invocation_id.as_ref() == Some(&rejected_key)
                }
                _ => false,
            })
            .collect::<Vec<_>>()
    };
    let before_retry = rejected_entries(executor.stored_oplog(&worker_id.agent_id).await);
    assert_eq!(
        worker
            .clone()
            .invoke_and_await(invocation(rejected_key, "WRONG"))
            .await,
        Err(rejection)
    );
    assert_eq!(
        rejected_entries(executor.stored_oplog(&worker_id.agent_id).await),
        before_retry
    );
    assert_eq!(
        worker.lookup_invocation_result(&cancelled_key).await?,
        LookupResult::Complete(Err(WorkerExecutorError::InvocationCancelled))
    );
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
#[ignore] // TODO: FIX DURING THE FIRST CLASS AGENT SUPPORT EPIC
async fn invoke_with_wrong_parameters(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let counter_id = agent_key!("Counter", "invoke-with-wrong-parameters");
    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;

    // First we invoke an existing function with wrong parameters
    let failure = executor
        .invoke_and_await_agent(
            &component,
            &counter_id,
            "increment",
            data_value!("unexpected"),
        )
        .await;

    // Then we invoke an existing function to prove the worker should not be in failed state
    let success = executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;

    assert!(failure.is_err());
    assert_eq!(success.into_typed::<u32>()?, 1);

    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn stderr_returned_for_failed_component(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("FailingCounter", "failing-worker-1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    executor
        .invoke_and_await_agent(&component, &agent_id, "add", data_value!(5u64))
        .await?;

    let result2 = executor
        .invoke_and_await_agent(&component, &agent_id, "add", data_value!(50u64))
        .await;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let result3 = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await;

    let metadata = executor.get_worker_metadata(&worker_id).await?;

    let (next, all) = executor
        .get_workers_metadata(
            &component.environment_id,
            &agent_id.agent_type,
            None,
            ScanCursor::default(),
            100,
            true,
        )
        .await?;

    assert!(result2.is_err());
    assert!(result3.is_err());

    let err2 = format!("{}", result2.err().unwrap());
    assert!(
        err2.contains("error log message"),
        "Expected 'error log message' in error: {err2}"
    );
    assert!(
        err2.contains("value is too large"),
        "Expected 'value is too large' in error: {err2}"
    );

    let err3 = format!("{}", result3.err().unwrap());
    assert!(
        err3.contains("error log message"),
        "Expected 'error log message' in error: {err3}"
    );
    assert!(
        err3.contains("value is too large"),
        "Expected 'value is too large' in error: {err3}"
    );

    assert_eq!(metadata.status, AgentStatus::Failed);
    assert!(metadata.last_error.is_some());
    assert_eq!(metadata.last_error_kind, Some(OplogErrorKind::Invocation));
    let last_error = metadata.last_error.unwrap();
    assert!(
        last_error.contains("error log message"),
        "Expected 'error log message' in last_error: {last_error}"
    );
    assert!(
        last_error.contains("value is too large"),
        "Expected 'value is too large' in last_error: {last_error}"
    );

    assert!(next.is_none());
    assert_eq!(all.len(), 1);
    assert!(all[0].last_error.is_some());
    assert_eq!(all[0].last_error_kind, Some(OplogErrorKind::Invocation));
    let all_last_error = all[0].last_error.clone().unwrap();
    assert!(
        all_last_error.contains("error log message"),
        "Expected 'error log message' in all[0].last_error: {all_last_error}"
    );
    assert!(
        all_last_error.contains("value is too large"),
        "Expected 'value is too large' in all[0].last_error: {all_last_error}"
    );

    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn cancelling_pending_invocations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let agent_id = agent_key!("RpcBlockingCounter", "cancel-pending");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let ik1 = IdempotencyKey::fresh();
    let ik2 = IdempotencyKey::fresh();
    let ik3 = IdempotencyKey::fresh();
    let ik4 = IdempotencyKey::fresh();

    // inc_by(5) with ik1 - completes immediately
    executor
        .invoke_and_await_agent_with_key(&component, &agent_id, &ik1, "inc_by", data_value!(5u64))
        .await?;

    // create_promise - returns a PromiseId
    let promise_id_value = executor
        .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    // await_promise (fire-and-forget) - worker suspends
    let ik_await = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent_id,
            &ik_await,
            "await_promise",
            crate::raw_params(vec![promise_id_value.clone()]),
        )
        .await?;
    let stored_ik_await = executor
        .external_invocation_key(&worker_id.agent_id, &ik_await, "await_promise")
        .await?;
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let started = executor
                .get_oplog(&worker_id, OplogIndex::INITIAL)
                .await?
                .into_iter()
                .any(|entry| {
                    matches!(&entry.entry,
                        PublicOplogEntry::AgentInvocationStarted(parameters)
                            if matches!(&parameters.invocation,
                                golem_common::model::oplog::PublicAgentInvocation::AgentMethodInvocation(method)
                                    if method.invocation_id == stored_ik_await))
                });
            if started {
                break anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;

    // Queue inc_by(6) with ik2 and inc_by(7) with ik3 while suspended
    executor
        .invoke_agent_with_key(&component, &agent_id, &ik2, "inc_by", data_value!(6u64))
        .await?;

    executor
        .invoke_agent_with_key(&component, &agent_id, &ik3, "inc_by", data_value!(7u64))
        .await?;

    let stored_ik1 = executor
        .external_invocation_key(&worker_id.agent_id, &ik1, "inc_by")
        .await?;
    let stored_ik2 = executor
        .external_invocation_key(&worker_id.agent_id, &ik2, "inc_by")
        .await?;
    // A caller already waiting for ik2 is woken by its cancellation.
    let waiter = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let agent_id = agent_id.clone();
        let ik2 = ik2.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &agent_id,
                    &ik2,
                    "inc_by",
                    data_value!(6u64),
                )
                .await
        }
    });
    let cancel1 = executor.cancel_invocation(&worker_id, &stored_ik1).await;
    let cancel2 = executor.cancel_invocation(&worker_id, &stored_ik2).await;
    let waited = tokio::time::timeout(Duration::from_secs(60), waiter)
        .await
        .map_err(|_| anyhow!("a waiter of a cancelled invocation must be woken"))??;
    let waited_error = format!(
        "{:?}",
        waited.expect_err("a waiter of a cancelled invocation must not get a result")
    );
    assert!(
        waited_error.contains("InvocationCancelled"),
        "expected a cancelled outcome, got {waited_error}"
    );
    let cancel_running = executor
        .cancel_invocation(&worker_id, &stored_ik_await)
        .await
        .expect_err("the running invocation cannot be cancelled yet");
    assert!(
        format!("{cancel_running:?}").contains("CannotCancelRunningInvocation"),
        "{cancel_running:?}"
    );
    let stored_ik4 = executor
        .external_invocation_key(&worker_id.agent_id, &ik4, "inc_by")
        .await?;
    let cancel4 = executor.cancel_invocation(&worker_id, &stored_ik4).await;

    // Extract oplog_idx from promise value to complete it
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &promise_id_from_value(&promise_id_value),
            vec![42],
        )
        .await?;

    // get_value should be 5 + 7 = 12 (ik1 already done, ik2 cancelled, ik3 goes through)
    let final_result = executor
        .invoke_and_await_agent(&component, &agent_id, "get_value", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let final_value = final_result.into_typed::<u64>()?;

    assert!(cancel1.is_ok() && !cancel1.unwrap()); // cannot cancel a completed invocation
    assert!(cancel2.is_ok() && cancel2.unwrap());
    assert!(cancel4.is_err()); // cannot cancel a non-existing invocation
    assert_eq!(final_value, 12);

    // Reusing the cancelled key answers `cancelled` and does not run the call.
    let reused = executor
        .invoke_and_await_agent_with_key(&component, &agent_id, &ik2, "inc_by", data_value!(6u64))
        .await;
    let reused_error = format!(
        "{:?}",
        reused.expect_err("a cancelled key must not run again")
    );
    assert!(
        reused_error.contains("InvocationCancelled"),
        "expected a cancelled outcome, got {reused_error}"
    );
    // A second cancel of the same key reports that it is no longer pending.
    assert!(!executor.cancel_invocation(&worker_id, &stored_ik2).await?);

    let lookup_status = |executor: &TestWorkerExecutor| {
        let start = golem_api_grpc::proto::golem::worker::InvocationStart {
            target: Some(crate::agent::id_target(&worker_id)),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Lookup as i32,
            idempotency_key: Some(IdempotencyKey::new(stored_ik2.to_string()).into()),
            component_owner_account_id: Some(component.account_id.into()),
            environment_id: Some(component.environment_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        };
        let executor = executor.clone();
        async move {
            executor
                .invoke_agent_session(start)
                .await
                .map(|result| result.status)
        }
    };
    assert_eq!(
        lookup_status(&executor).await?,
        Some(golem_api_grpc::proto::golem::worker::InvocationStatus::Cancelled as i32)
    );

    drop(executor);
    let executor = start(deps, &context).await?;

    assert_eq!(
        lookup_status(&executor).await?,
        Some(golem_api_grpc::proto::golem::worker::InvocationStatus::Cancelled as i32)
    );

    let reused = executor
        .invoke_and_await_agent_with_key(&component, &agent_id, &ik2, "inc_by", data_value!(6u64))
        .await;
    let reused_error = format!(
        "{:?}",
        reused.expect_err("a cancelled key must stay cancelled after a restart")
    );
    assert!(
        reused_error.contains("InvocationCancelled"),
        "expected a cancelled outcome after restart, got {reused_error}"
    );
    let value_after_restart = executor
        .invoke_and_await_agent(&component, &agent_id, "get_value", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(value_after_restart, 12);
    let cancelled_starts = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter(|entry| {
            matches!(&entry.entry,
                PublicOplogEntry::AgentInvocationStarted(parameters)
                    if matches!(&parameters.invocation,
                        golem_common::model::oplog::PublicAgentInvocation::AgentMethodInvocation(method)
                            if method.invocation_id == stored_ik2))
        })
        .count();
    assert_eq!(
        cancelled_starts, 0,
        "a cancelled invocation must never start"
    );
    Ok(())
}

/// Test resolving a component_id from the name.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn resolve_components_from_name(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_rpc_rust_as_resolve_target")]
    agent_rpc_rust_as_resolve_target: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    // Make sure the name is unique
    let counter_component = executor
        .component_dep(
            &context.default_environment_id,
            agent_rpc_rust_as_resolve_target,
        )
        .store()
        .await?;

    let resolver_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let target_agent_id = agent_key!("RpcCounter", "counter-1");
    executor
        .start_agent(&counter_component.id, target_agent_id)
        .await?;

    let agent_id = agent_key!("GolemHostApi", "resolver-1");
    let resolve_worker = executor
        .start_agent(&resolver_component.id, agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &resolver_component,
            &agent_id,
            "resolve_component",
            data_value!(),
        )
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    assert_eq!(
        result,
        SchemaValue::Record {
            fields: vec![
                SchemaValue::Bool(true),
                SchemaValue::Bool(true),
                SchemaValue::Bool(false),
            ],
        }
    );

    executor.check_oplog_is_queryable(&resolve_worker).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn scheduled_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let server_agent_name = format!("scheduled-server-{}", context.redis_prefix());
    let client_agent_name = format!("scheduled-client-{}", context.redis_prefix());

    let server_agent_id = agent_key!("ScheduledInvocationServer", server_agent_name.clone());
    let client_agent_id = agent_key!("ScheduledInvocationClient", client_agent_name.clone());

    let server_worker = executor
        .start_agent(&component.id, server_agent_id.clone())
        .await?;
    let client_worker = executor
        .start_agent(&component.id, client_agent_id.clone())
        .await?;

    // The account that starts each schedule, and another account that calls the client before the
    // scheduled call runs.
    let scheduling_account = callers::account(AccountId::new());
    let other_account = callers::account(AccountId::new());

    // first invocation: schedule increment in the future and poll
    {
        executor
            .invoke_and_await_agent_as_caller(
                &component,
                &client_agent_id,
                scheduling_account.clone(),
                "test1",
                data_value!(server_agent_name.clone()),
            )
            .await?;
        // The schedule is accepted only after the target committed it.
        assert!(
            executor
                .get_oplog(&server_worker, OplogIndex::INITIAL)
                .await?
                .iter()
                .any(|entry| matches!(&entry.entry,
                    PublicOplogEntry::PendingAgentInvocation(pending)
                        if pending.not_before.is_some())),
            "the scheduled invocation must be in the target oplog when schedule returns"
        );

        let mut done = false;
        while !done {
            let result = executor
                .invoke_and_await_agent(
                    &component,
                    &server_agent_id,
                    "get_global_value",
                    data_value!(),
                )
                .await?;

            if result.into_typed::<u64>()? == 1 {
                done = true;
            } else {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }

    // second invocation: schedule increment in the future and cancel beforehand
    {
        executor
            .invoke_and_await_agent(
                &component,
                &client_agent_id,
                "test2",
                data_value!(server_agent_name.clone()),
            )
            .await?;

        tokio::time::sleep(Duration::from_millis(300)).await;

        let result = executor
            .invoke_and_await_agent(
                &component,
                &server_agent_id,
                "get_global_value",
                data_value!(),
            )
            .await?;

        assert_eq!(result.into_typed::<u64>()?, 1);
    }

    // third invocation: schedule increment on self in the future and poll
    {
        executor
            .invoke_and_await_agent(&component, &client_agent_id, "test3", data_value!())
            .await?;

        let mut done = false;
        while !done {
            let result = executor
                .invoke_and_await_agent(
                    &component,
                    &client_agent_id,
                    "get_global_value",
                    data_value!(),
                )
                .await?;

            if result.into_typed::<u64>()? == 1 {
                done = true;
            } else {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }

    // fourth invocation: a schedule keeps the caller of the invocation that made it, also when
    // another caller invokes the scheduling agent before the scheduled call runs
    {
        let late_server_name = format!("scheduled-late-server-{}", context.redis_prefix());
        let late_server_agent_id =
            agent_key!("ScheduledInvocationServer", late_server_name.clone());
        let late_server = executor
            .start_agent(&component.id, late_server_agent_id.clone())
            .await?;
        let due = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(3);
        executor
            .invoke_and_await_agent_as_caller(
                &component,
                &client_agent_id,
                scheduling_account.clone(),
                "schedule_at",
                data_value!(
                    late_server_name,
                    due.as_second() as u64,
                    due.subsec_nanosecond() as u32
                ),
            )
            .await?;
        executor
            .invoke_and_await_agent_as_caller(
                &component,
                &client_agent_id,
                other_account,
                "get_global_value",
                data_value!(),
            )
            .await?;
        assert!(
            jiff::Timestamp::now() < due,
            "the second caller must reach the client before the scheduled call runs"
        );
        loop {
            let value = executor
                .invoke_and_await_agent(
                    &component,
                    &late_server_agent_id,
                    "get_global_value",
                    data_value!(),
                )
                .await?
                .into_typed::<u64>()?;
            if value == 17 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let client = callers::agent_in(
            client_worker.agent_id,
            client_agent_id.agent_type.clone(),
            executor
                .get_worker_metadata(&client_worker)
                .await?
                .fingerprint,
            component.environment_id,
        )
        .immediate;
        let expected = golem_common::model::caller::Caller {
            immediate: client,
            ..scheduling_account.clone()
        };
        let recorded = executor
            .recorded_callers(&late_server.agent_id)
            .await
            .into_iter()
            .filter(|(name, _)| name.ends_with("inc_global_by"))
            .collect::<Vec<_>>();
        assert_eq!(
            recorded
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["pending inc_global_by", "inc_global_by"]
        );
        for (name, recorded) in recorded {
            assert_eq!(recorded, expected, "{name}");
        }

        // The first schedule recorded the same caller.
        let first = executor
            .recorded_callers(&server_worker.agent_id)
            .await
            .into_iter()
            .filter(|(name, _)| name == "inc_global_by")
            .map(|(_, caller)| caller)
            .collect::<Vec<_>>();
        assert_eq!(first, [expected]);
    }

    executor.check_oplog_is_queryable(&client_worker).await?;
    executor.check_oplog_is_queryable(&server_worker).await?;
    Ok(())
}

#[test]
#[timeout("4m")]
async fn invocation_identity_rejects_changed_payload_and_scope_after_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::AgentInvocation;
    use golem_common::model::oplog::PublicAgentInvocation;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let agent = agent_key!("ScheduledInvocationServer", "request-conflict");
    let target = executor.start_agent(&component.id, agent.clone()).await?;
    let owned = target.clone();
    drop(executor);

    let pending_key = golem_common::model::InvocationId(uuid::Uuid::new_v4());
    let complete_key = golem_common::model::InvocationId(uuid::Uuid::new_v4());
    let raced_key = golem_common::model::InvocationId(uuid::Uuid::new_v4());
    let deadline = jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1);
    let request =
        |key: &golem_common::model::InvocationId, value, scope_card| AgentInvocation::AgentMethod {
            idempotency_key: *key,
            method_name: "inc_global_by".to_string(),
            allow_streams: false,
            input: data_value!(value).into_parts().1.try_into().unwrap(),
            invocation_context: InvocationContextStack::fresh(),
            caller: callers::anonymous(),
            scope_card,
        };
    let changed_card = ScopeCard {
        scope_card_id: CardId::new(),
        root_card_ids: vec![],
        lower_positive: vec![],
        lower_negative: vec![],
        upper_positive: vec![],
        upper_negative: vec![],
        expires_at: None,
    };
    for round in 0..2 {
        let executor = start(deps, &context).await?;
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &agent, "get_global_value", data_value!())
                .await?
                .into_typed::<u64>()?,
            if round == 0 { 0 } else { 23 }
        );
        let worker = executor.active_agent(&owned).await.unwrap().primary();
        let (left, right) = tokio::join!(
            worker.schedule_invocation(request(&raced_key, 31u64, None), deadline),
            worker.schedule_invocation(request(&raced_key, 37u64, None), deadline),
        );
        let conflict = match (left, right) {
            (Ok(_), Err(error)) | (Err(error), Ok(_)) => error,
            other => panic!("concurrent changed requests must accept exactly one: {other:?}"),
        };
        assert!(
            matches!(conflict, WorkerExecutorError::InvalidRequest { details } if details.starts_with("IdempotencyConflict:"))
        );
        let receipt = worker
            .schedule_invocation(request(&pending_key, 17u64, None), deadline)
            .await?;
        assert_eq!(
            worker
                .schedule_invocation(
                    request(&pending_key, 17u64, None),
                    deadline + jiff::SignedDuration::from_hours(1)
                )
                .await?,
            receipt,
        );
        worker
            .clone()
            .invoke_and_await(request(&complete_key, 23u64, None))
            .await?;
        worker
            .clone()
            .invoke_and_await(request(&complete_key, 23u64, None))
            .await?;

        for key in [&pending_key, &complete_key] {
            for changed in [
                request(key, 999u64, None),
                request(
                    key,
                    if key == &pending_key { 17u64 } else { 23 },
                    Some(changed_card.clone()),
                ),
            ] {
                let error = worker
                    .clone()
                    .invoke(changed)
                    .await
                    .err()
                    .expect("changed request must be rejected");
                assert!(
                    matches!(error, WorkerExecutorError::InvalidRequest { details } if details.starts_with("IdempotencyConflict:")),
                    "round {round}"
                );
            }
        }
        let error = worker
            .schedule_invocation(request(&pending_key, 999u64, None), deadline)
            .await
            .unwrap_err();
        assert!(
            matches!(error, WorkerExecutorError::InvalidRequest { details } if details.starts_with("IdempotencyConflict:"))
        );
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &agent, "get_global_value", data_value!())
                .await?
                .into_typed::<u64>()?,
            23
        );
        let entries = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
        let mut pending_count = 0;
        let mut raced_count = 0;
        let mut started_count = 0;
        for entry in entries {
            match entry.entry {
                PublicOplogEntry::PendingAgentInvocation(parameters) => {
                    raced_count += usize::from(
                        matches!(&parameters.invocation, PublicAgentInvocation::AgentMethodInvocation(method) if method.invocation_id == raced_key),
                    );
                    if matches!(&parameters.invocation, PublicAgentInvocation::AgentMethodInvocation(method) if method.invocation_id == pending_key)
                    {
                        pending_count += 1;
                        assert_eq!(
                            parameters.not_before.unwrap().to_millis(),
                            deadline.as_millisecond() as u64
                                + u64::from(
                                    !(deadline.subsec_nanosecond() as u32)
                                        .is_multiple_of(1_000_000)
                                )
                        );
                    }
                }
                PublicOplogEntry::AgentInvocationStarted(parameters) => {
                    if matches!(&parameters.invocation, PublicAgentInvocation::AgentMethodInvocation(method) if method.invocation_id == complete_key)
                    {
                        started_count += 1;
                    }
                }
                _ => {}
            }
        }
        assert_eq!(pending_count, 1);
        assert_eq!(raced_count, 1);
        assert_eq!(started_count, 1);
    }
    Ok(())
}

#[test]
#[timeout("4m")]
async fn grpc_schedule_commits_pending_without_loading_target(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::worker::{
        InvocationRequest, InvocationStart, invocation_request, invocation_response,
    };
    use golem_common::model::oplog::PublicAgentInvocation;
    use golem_common::model::{IdempotencyScope, InvocationRequestKey, OwnedInvocationId};

    let context = TestContext::new(last_unique_id);
    let mut executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let agent = agent_key!("ScheduledInvocationServer", "grpc-scheduled");
    let target = executor.start_agent(&component.id, agent.clone()).await?;
    let owned = target.clone();
    tokio::time::timeout(Duration::from_secs(30), async {
        while executor.worker_is_loaded(&owned).await {
            executor.stop_worker_if_idle(&owned).await?;
            tokio::task::yield_now().await;
        }
        anyhow::Ok(())
    })
    .await??;
    assert!(!executor.worker_is_loaded(&owned).await);
    let fingerprint = executor.get_worker_metadata(&target).await?.fingerprint;
    let raw_key = IdempotencyKey::new("scheduled-key-not-a-uuid".to_string());
    let scope = executor.idempotency_scope().unwrap();
    assert!(matches!(scope, IdempotencyScope::Pair { .. }));
    let request_key = InvocationRequestKey::external(Some(scope.clone()), Some(&raw_key));
    let key = OwnedInvocationId::external(
        target.agent_id,
        fingerprint,
        "inc_global_by",
        Some(scope),
        Some(&raw_key),
    )
    .id();
    assert_ne!(key.to_string(), raw_key.value);
    let future = jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1);

    for round in 0..2 {
        if round == 1 {
            drop(executor);
            executor = start(deps, &context).await?;
        }
        // A repair may change its proposed deadline, but cannot change the accepted input.
        for (at, value) in [
            (future, 101u64),
            (future + jiff::SignedDuration::from_hours(1), 101),
            (future + jiff::SignedDuration::from_hours(1), 999),
        ] {
            let (_, input) = data_value!(value).into_parts();
            let request = InvocationRequest {
                request: Some(invocation_request::Request::Start(InvocationStart {
                    target: Some(crate::agent::id_target(&target)),
                    method_name: Some("inc_global_by".to_string()),
                    input: Some(input.try_into().map_err(anyhow::Error::msg)?),
                    idempotency_key: Some(raw_key.clone().into()),
                    request_key: Some(request_key.clone().into()),
                    expected_callee_fingerprint: Some(fingerprint.0.into()),
                    auth_ctx: Some(executor.auth_ctx().into()),
                    environment_id: Some(component.environment_id.into()),
                    component_owner_account_id: Some(component.account_id.into()),
                    mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Schedule
                        as i32,
                    schedule_at: Some(prost_types::Timestamp {
                        seconds: at.as_second(),
                        nanos: at.subsec_nanosecond() as u32 as i32,
                    }),
                    caller: Some(callers::anonymous().into()),
                    ..Default::default()
                })),
            };
            let (sender, receiver) = tokio::sync::mpsc::channel(1);
            sender.send(request).await?;
            let mut responses = executor
                .client
                .clone()
                .invoke_agent_session(tokio_stream::wrappers::ReceiverStream::new(receiver))
                .await?
                .into_inner();
            let mut accepted = false;
            let mut conflict = false;
            while let Some(response) = responses.message().await? {
                match response.response {
                    Some(invocation_response::Response::Accepted(acceptance)) => {
                        assert_eq!(acceptance.idempotency_key, Some(key.into()));
                        assert_eq!(acceptance.callee_fingerprint, None);
                        accepted = true;
                    }
                    Some(invocation_response::Response::Rejected(error)) => {
                        assert_eq!(value, 999, "unchanged schedule was rejected: {error:?}");
                        assert_eq!(
                        error.reason,
                        golem_api_grpc::proto::golem::worker::InvocationRejectionReason::IdempotencyConflict as i32,
                    );
                        let worker_error: WorkerExecutorError = error
                            .worker_error
                            .expect("conflict must retain its worker error")
                            .try_into()
                            .map_err(anyhow::Error::msg)?;
                        assert!(
                            matches!(worker_error, WorkerExecutorError::InvalidRequest { details } if details.starts_with("IdempotencyConflict:"))
                        );
                        conflict = true;
                    }
                    Some(invocation_response::Response::Finished(completion)) => {
                        assert!(matches!(
                        completion.outcome,
                        Some(golem_api_grpc::proto::golem::worker::invocation_session_completion::Outcome::Success(_))
                    ), "schedule failed: {completion:?}");
                    }
                    _ => {}
                }
            }
            assert_eq!(accepted, value == 101);
            assert_eq!(conflict, value == 999);
            assert!(!executor.worker_is_loaded(&owned).await);
            drop(sender);
        }
        let entries = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
        assert!(!entries.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::PendingAgentInvocation(parameters)
                if matches!(&parameters.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.invocation_id.to_string() == raw_key.value)
        )), "the raw external seed must not become a persisted invocation or alias");
        let pending = entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::PendingAgentInvocation(parameters)
                if matches!(&parameters.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.invocation_id == key) => Some(parameters),
            _ => None,
        })
        .collect::<Vec<_>>();
        assert_eq!(pending.len(), 1);
        let expected_millis = future.as_millisecond() as u64
            + u64::from(!(future.subsec_nanosecond() as u32).is_multiple_of(1_000_000));
        assert_eq!(pending[0].not_before.unwrap().to_millis(), expected_millis);
        let PublicAgentInvocation::AgentMethodInvocation(method) = &pending[0].invocation else {
            unreachable!()
        };
        assert_eq!(
            golem_test_framework::dsl::original_native_method_input(&method.function_input)?,
            data_value!(101u64).into_parts().1
        );
    }
    assert_eq!(
        executor.get_worker_metadata(&target).await?.fingerprint,
        fingerprint
    );
    let value = executor
        .invoke_and_await_agent(&component, &agent, "get_global_value", data_value!())
        .await?;
    assert_eq!(value.into_typed::<u64>()?, 0);
    let status = executor.attached_agent_status(&target.agent_id).await?;
    assert!(
        status
            .pending_invocations
            .iter()
            .any(|pending| pending.has_idempotency_key(&key) && pending.not_before.is_some())
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn due_wake_runs_scheduled_invocation_on_unloaded_target(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use anyhow::Context;
    use golem_common::model::oplog::PublicAgentInvocation;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let server_name = "unloaded-due-wake";
    let server = agent_key!("ScheduledInvocationServer", server_name);
    let caller = agent_key!("ScheduledInvocationClient", "unloaded-due-wake-owner");
    let target = executor.start_agent(&component.id, server.clone()).await?;
    executor.start_agent(&component.id, caller.clone()).await?;
    let owned = target.clone();
    tokio::time::timeout(Duration::from_secs(30), async {
        while executor.worker_is_loaded(&owned).await {
            executor.stop_worker_if_idle(&owned).await?;
            tokio::task::yield_now().await;
        }
        anyhow::Ok(())
    })
    .await??;

    let due = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(3);
    executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "schedule_at",
            data_value!(
                server_name.to_string(),
                due.as_second() as u64,
                due.subsec_nanosecond() as u32
            ),
        )
        .await?;
    assert!(!executor.worker_is_loaded(&owned).await);

    // Only the wake can start the target: nothing invokes it until the scheduled work finished.
    let (key, finished) = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let mut key = None;
            let mut not_before = None;
            let mut started_at = Vec::new();
            let mut started = 0;
            let mut finished = 0;
            let mut current = false;
            for entry in executor.get_oplog(&target, OplogIndex::INITIAL).await? {
                match entry.entry {
                    PublicOplogEntry::PendingAgentInvocation(parameters)
                        if parameters.not_before.is_some() =>
                    {
                        if let PublicAgentInvocation::AgentMethodInvocation(method) =
                            parameters.invocation
                        {
                            key = Some(method.invocation_id);
                            not_before = parameters.not_before;
                        }
                    }
                    PublicOplogEntry::AgentInvocationStarted(parameters) => {
                        current = matches!(&parameters.invocation,
                            PublicAgentInvocation::AgentMethodInvocation(method)
                                if Some(&method.invocation_id) == key.as_ref());
                        if current {
                            started += 1;
                            started_at.push(parameters.timestamp);
                        }
                    }
                    PublicOplogEntry::AgentInvocationFinished(_) if current => {
                        finished += 1;
                        current = false;
                    }
                    _ => {}
                }
            }
            if finished > 0 {
                assert_eq!(started, 1);
                assert!(
                    started_at[0].to_millis() >= not_before.unwrap().to_millis(),
                    "the scheduled invocation must not start before its deadline"
                );
                break anyhow::Ok((key.unwrap(), finished));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .context("the due wake did not run the scheduled invocation on the unloaded target")??;
    assert_eq!(finished, 1);
    assert!(
        executor
            .attached_agent_status(&target.agent_id)
            .await?
            .pending_invocations
            .iter()
            .all(|pending| !pending.has_idempotency_key(&key))
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &server, "get_global_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        17
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn owner_load_restores_lost_invocation_wake(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use anyhow::Context;
    use golem_common::model::oplog::PublicAgentInvocation;
    use golem_common::model::{ScheduleId, ScheduledAction, ShardAssignment, ShardId};
    use golem_common::serialization::deserialize;
    use golem_worker_executor::storage::scheduler::{
        ClaimedScheduledAction, SchedulerStorage, SchedulerStorageError,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Loses the first wake insert, as if the scheduling call failed between the pending
    /// commit and the wake insert.
    #[derive(Debug)]
    struct LoseFirstWake {
        inner: Arc<dyn SchedulerStorage + Send + Sync>,
        lost: Arc<AtomicBool>,
    }

    #[async_trait]
    impl SchedulerStorage for LoseFirstWake {
        async fn reschedule(
            &self,
            id: &ScheduleId,
            owner: uuid::Uuid,
            due: jiff::Timestamp,
            now: jiff::Timestamp,
        ) -> Result<bool, SchedulerStorageError> {
            self.inner.reschedule(id, owner, due, now).await
        }

        async fn insert(
            &self,
            id: ScheduleId,
            due: jiff::Timestamp,
            shard: ShardId,
            action: &[u8],
        ) -> Result<(), SchedulerStorageError> {
            if matches!(
                deserialize::<ScheduledAction>(action).unwrap(),
                ScheduledAction::WakeInvocation { .. }
            ) && !self.lost.swap(true, Ordering::AcqRel)
            {
                return Ok(());
            }
            self.inner.insert(id, due, shard, action).await
        }

        async fn cancel(&self, id: &ScheduleId) -> Result<(), SchedulerStorageError> {
            self.inner.cancel(id).await
        }

        async fn get_action(
            &self,
            id: &ScheduleId,
        ) -> Result<Option<Vec<u8>>, SchedulerStorageError> {
            self.inner.get_action(id).await
        }

        async fn replace_action(
            &self,
            id: &ScheduleId,
            expected: &[u8],
            action: &[u8],
            due: jiff::Timestamp,
        ) -> Result<bool, SchedulerStorageError> {
            self.inner.replace_action(id, expected, action, due).await
        }

        async fn claim_due(
            &self,
            now: jiff::Timestamp,
            assignment: &ShardAssignment,
            limit: u32,
            ttl: Duration,
        ) -> Result<Vec<ClaimedScheduledAction>, SchedulerStorageError> {
            self.inner.claim_due(now, assignment, limit, ttl).await
        }

        async fn count_due(
            &self,
            now: jiff::Timestamp,
            assignment: &ShardAssignment,
        ) -> Result<u64, SchedulerStorageError> {
            self.inner.count_due(now, assignment).await
        }

        async fn extend_lease(
            &self,
            id: &ScheduleId,
            owner: uuid::Uuid,
            until: jiff::Timestamp,
            now: jiff::Timestamp,
        ) -> Result<bool, SchedulerStorageError> {
            self.inner.extend_lease(id, owner, until, now).await
        }

        async fn ack(
            &self,
            id: &ScheduleId,
            owner: uuid::Uuid,
            now: jiff::Timestamp,
        ) -> Result<bool, SchedulerStorageError> {
            self.inner.ack(id, owner, now).await
        }
    }

    let context = TestContext::new(last_unique_id);
    let lost = Arc::new(AtomicBool::new(false));
    let overrides = TestExecutorOverrides {
        wrap_scheduler_storage: Some(Arc::new({
            let lost = lost.clone();
            move |inner| {
                Arc::new(LoseFirstWake {
                    inner,
                    lost: lost.clone(),
                })
            }
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let server_name = "lost-wake-target";
    let server = agent_key!("ScheduledInvocationServer", server_name);
    let caller = agent_key!("ScheduledInvocationClient", "lost-wake-owner");
    let target = executor.start_agent(&component.id, server.clone()).await?;
    executor.start_agent(&component.id, caller.clone()).await?;
    let due = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(20);
    executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "schedule_at",
            data_value!(server_name.to_string(), due.as_second() as u64, 0u32),
        )
        .await?;
    assert!(
        lost.load(Ordering::Acquire),
        "the first wake insert must be lost"
    );
    drop(executor);

    let executor = start_with_overrides(deps, &context, overrides).await?;
    // Loading the owner before the deadline is the only chance to restore the wake: nothing
    // invokes the target after this read.
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &server, "get_global_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        0
    );
    assert!(
        jiff::Timestamp::now() < due,
        "the owner load must precede the scheduled deadline"
    );

    tokio::time::timeout(Duration::from_secs(90), async {
        loop {
            let mut scheduled = None;
            let mut started = 0;
            let mut finished = false;
            let mut current = false;
            for entry in executor.get_oplog(&target, OplogIndex::INITIAL).await? {
                match entry.entry {
                    PublicOplogEntry::PendingAgentInvocation(parameters)
                        if parameters.not_before.is_some() =>
                    {
                        if let PublicAgentInvocation::AgentMethodInvocation(method) =
                            parameters.invocation
                        {
                            scheduled = Some(method.invocation_id);
                        }
                    }
                    PublicOplogEntry::AgentInvocationStarted(parameters) => {
                        current = matches!(&parameters.invocation,
                            PublicAgentInvocation::AgentMethodInvocation(method)
                                if Some(&method.invocation_id) == scheduled.as_ref());
                        started += usize::from(current);
                    }
                    PublicOplogEntry::AgentInvocationFinished(_) if current => finished = true,
                    _ => {}
                }
            }
            if finished {
                assert_eq!(started, 1, "the restored wake must run the invocation once");
                break anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .context("the restored wake did not run the scheduled invocation")??;
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &server, "get_global_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        17
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn local_schedule_rejects_recreated_cached_target(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::AgentInvocation;
    use golem_worker_executor::services::{HasRpc, UsesAllDeps};

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let server = agent_key!("ScheduledInvocationServer", "stale-local-schedule");
    let target = executor.start_agent(&component.id, server.clone()).await?;
    let original = executor.get_worker_metadata(&target).await?.fingerprint;
    executor.delete_worker(&target).await?;
    executor.start_agent(&component.id, server).await?;
    let successor = executor.get_worker_metadata(&target).await?.fingerprint;
    assert_ne!(original, successor);
    let owned = target.clone();
    let worker = executor.active_agent(&owned).await.unwrap().primary();
    let key = IdempotencyKey::new("stale-incarnation-schedule".to_string());
    let accepted_id = golem_common::model::InvocationRequestKey::Internal(key.clone())
        .finalize(target.agent_id, original, "inc_global_by")
        .id();
    let result = worker
        .all()
        .rpc()
        .schedule_invocation(
            &owned,
            original,
            golem_common::model::InvocationRequestKey::Internal(key.clone()),
            AgentInvocation::AgentMethod {
                idempotency_key: accepted_id,
                method_name: "inc_global_by".to_string(),
                allow_streams: false,
                input: data_value!(91u64).into_parts().1.try_into().unwrap(),
                invocation_context: InvocationContextStack::fresh(),
                caller: callers::anonymous(),
                scope_card: None,
            },
            jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1),
            &target.agent_id,
            &AuthCtx::System,
        )
        .await;
    let successor_pending = executor
        .attached_agent_status(&target.agent_id)
        .await?
        .pending_invocations
        .iter()
        .any(|pending| pending.has_idempotency_key(&accepted_id));
    assert!(
        result.is_err() && !successor_pending,
        "an exact-existing schedule for {original:?} must reject its cached successor {successor:?} without pending work; result={result:?}, successor_pending={successor_pending}"
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn scheduled_cancellation_linearizes_with_invocation_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use anyhow::Context;
    use golem_common::model::AgentInvocation;
    use golem_common::model::oplog::PublicAgentInvocation;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let server = agent_key!("ScheduledInvocationServer", "schedule-start-race");
    let target = executor.start_agent(&component.id, server.clone()).await?;
    let owner = executor
        .start_agent(
            &component.id,
            agent_key!("ScheduledInvocationClient", "schedule-race-owner"),
        )
        .await?;
    let owned = target.clone();
    let worker = executor.active_agent(&owned).await.unwrap().primary();
    let cancelled_key = golem_common::model::InvocationId(uuid::Uuid::new_v4());
    let started_key = golem_common::model::InvocationId(uuid::Uuid::new_v4());

    for (key, value, cancel_wins) in [(cancelled_key, 71u64, true), (started_key, 29u64, false)] {
        let due = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(5);
        worker
            .schedule_invocation(
                AgentInvocation::AgentMethod {
                    idempotency_key: key,
                    method_name: "inc_global_by".to_string(),
                    allow_streams: false,
                    input: data_value!(value).into_parts().1.try_into().unwrap(),
                    invocation_context: InvocationContextStack::fresh(),
                    caller: callers::agent(
                        owner.agent_id,
                        golem_common::model::agent::AgentTypeName(
                            "ScheduledInvocationClient".to_string(),
                        ),
                    ),
                    scope_card: None,
                },
                due,
            )
            .await?;
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(30),
                executor.invoke_and_await_agent(
                    &component,
                    &server,
                    "get_global_value",
                    data_value!(),
                ),
            )
            .await
            .context("reading the counter before the scheduled deadline timed out")??
            .into_typed::<u64>()?,
            0,
            "the scheduled mutation must not execute before its deadline"
        );
        let status = executor.attached_agent_status(&target.agent_id).await?;
        let pending = status
            .pending_invocations
            .iter()
            .find(|pending| pending.has_idempotency_key(&key))
            .expect("the future invocation must remain pending");

        if cancel_wins {
            let (selected, release_selection) =
                executor.gate_next_oplog_read(&target.agent_id, pending.oplog_index);
            assert!(
                jiff::Timestamp::now() < due,
                "the selection gate must precede the deadline"
            );
            tokio::time::timeout(Duration::from_secs(30), selected)
                .await
                .context("waiting for selected invocation hydration timed out")??;
            // Hydration has selected the pending item, but cancellation can still remove it.
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(30), worker.cancel_invocation(key))
                    .await
                    .context("cancelling the selected invocation before Started timed out")??,
                golem_worker_executor::worker::CancelInvocationOutcome::Withdrawn
            );
            release_selection.send(()).unwrap();
        } else {
            let mut started = executor
                .gate_next_invocation_started_append(&target.agent_id)
                .await;
            assert!(
                jiff::Timestamp::now() < due,
                "the Started gate must precede the deadline"
            );
            assert!(
                executor.worker_is_loaded(&owned).await,
                "the due wake must start work on a resident target"
            );
            tokio::time::timeout(Duration::from_secs(30), started.entered())
                .await
                .context("waiting for the scheduled invocation's Started append timed out")?;
            let (blocked_tx, blocked_rx) = tokio::sync::oneshot::channel();
            let cancel = tokio::spawn({
                let worker = worker.clone();
                async move {
                    let mut cancellation = Box::pin(worker.cancel_invocation(key));
                    assert!(futures::poll!(&mut cancellation).is_pending());
                    blocked_tx.send(()).unwrap();
                    cancellation.await
                }
            });
            tokio::time::timeout(Duration::from_secs(30), blocked_rx)
                .await
                .context("waiting for cancellation to block behind Started timed out")??;
            // The Started append holds the instance lock; cancellation has already tried it.
            drop(started);
            assert_ne!(
                tokio::time::timeout(Duration::from_secs(30), cancel)
                    .await
                    .context("cancellation did not finish after releasing Started")???,
                golem_worker_executor::worker::CancelInvocationOutcome::Withdrawn
            );
        }

        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(30),
                executor.invoke_and_await_agent(
                    &component,
                    &server,
                    "get_global_value",
                    data_value!(),
                ),
            )
            .await
            .context("reading the counter after cancellation/start arbitration timed out")??
            .into_typed::<u64>()?,
            if cancel_wins { 0 } else { 29 }
        );

        let entries = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
        let mut current_key = None;
        let mut pairs = HashMap::<golem_common::model::InvocationId, (usize, usize)>::new();
        for entry in entries {
            match entry.entry {
                PublicOplogEntry::AgentInvocationStarted(parameters) => {
                    current_key = match parameters.invocation {
                        PublicAgentInvocation::AgentMethodInvocation(method) => {
                            pairs.entry(method.invocation_id).or_default().0 += 1;
                            Some(method.invocation_id)
                        }
                        _ => None,
                    };
                }
                PublicOplogEntry::AgentInvocationFinished(_) => {
                    if let Some(key) = current_key.take() {
                        pairs.entry(key).or_default().1 += 1;
                    }
                }
                _ => {}
            }
        }
        assert_eq!(
            pairs.get(&cancelled_key).copied().unwrap_or_default(),
            (0, 0)
        );
        if !cancel_wins {
            assert_eq!(pairs.get(&started_key), Some(&(1, 1)));
        }
    }
    drop(worker);
    Ok(())
}

#[test]
#[timeout("4m")]
async fn cancelled_schedule_retry_stays_cancelled_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::AgentInvocation;
    use golem_common::model::oplog::OplogEntry;
    use golem_worker_executor::model::LookupResult;

    let context = TestContext::new(last_unique_id);
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.invocation_results.recent_capacity = 1;
            config.invocation_results.hydrated_cache_capacity = 0;
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let server = agent_key!("ScheduledInvocationServer", "cancelled-schedule-retry");
    let target = executor.start_agent(&component.id, server.clone()).await?;
    let owner = executor
        .start_agent(
            &component.id,
            agent_key!("ScheduledInvocationClient", "cancelled-schedule-owner"),
        )
        .await?;
    let invocation =
        |key: &golem_common::model::InvocationId, value: u64| AgentInvocation::AgentMethod {
            idempotency_key: *key,
            method_name: "inc_global_by".to_string(),
            allow_streams: false,
            input: data_value!(value).into_parts().1.try_into().unwrap(),
            invocation_context: InvocationContextStack::fresh(),
            caller: callers::agent(
                owner.agent_id,
                golem_common::model::agent::AgentTypeName("ScheduledInvocationClient".to_string()),
            ),
            scope_card: None,
        };
    let owned = target.clone();
    let key = golem_common::model::InvocationId(uuid::Uuid::new_v4());
    let due = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(5);
    let worker = executor.active_agent(&owned).await.unwrap().primary();
    let receipt = worker
        .schedule_invocation(invocation(&key, 71), due)
        .await?;
    assert_eq!(
        worker.cancel_invocation(key).await?,
        golem_worker_executor::worker::CancelInvocationOutcome::Withdrawn
    );
    assert_eq!(
        worker
            .schedule_invocation(invocation(&key, 71), due)
            .await?,
        receipt
    );
    drop(worker);
    drop(executor);

    let executor = start_with_overrides(deps, &context, overrides).await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &server, "get_global_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        0
    );
    // The read evicts the cancellation from the one-entry recent index. The retry must find it
    // through the persisted index or oplog, not just a resident cancellation cache.
    let worker = executor.active_agent(&owned).await.unwrap().primary();
    assert_eq!(
        worker
            .schedule_invocation(invocation(&key, 71), due)
            .await?,
        receipt
    );
    assert_eq!(
        worker.lookup_invocation_result(&key).await?,
        LookupResult::Complete(Err(WorkerExecutorError::InvocationCancelled))
    );
    let fresh_key = golem_common::model::InvocationId(uuid::Uuid::new_v4());
    worker
        .schedule_invocation(invocation(&fresh_key, 29), due)
        .await?;
    let result = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if let LookupResult::Complete(result) =
                worker.lookup_invocation_result(&fresh_key).await?
            {
                break result;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;
    assert!(jiff::Timestamp::now() >= due);
    assert_eq!(
        worker
            .schedule_invocation(invocation(&key, 71), due)
            .await?,
        receipt
    );
    // A redundant cancellation must not replace a completed invocation's result.
    worker.cancel_invocation(fresh_key).await?;
    assert_eq!(
        worker.lookup_invocation_result(&fresh_key).await?,
        LookupResult::Complete(Ok(result))
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &server, "get_global_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        29
    );
    let history = executor.stored_oplog(&target.agent_id).await;
    assert_eq!(
        history
            .iter()
            .filter(|entry| matches!(entry,
        OplogEntry::PendingAgentInvocation { invocation_id, .. } if invocation_id == &key))
            .count(),
        1
    );
    assert!(!history.iter().any(|entry| matches!(entry,
        OplogEntry::AgentInvocationStarted { invocation_id, .. } if invocation_id == &key)));
    assert_eq!(
        history
            .iter()
            .filter(|entry| matches!(entry,
        OplogEntry::AgentInvocationStarted { invocation_id, .. } if invocation_id == &fresh_key))
            .count(),
        1
    );
    drop(worker);
    Ok(())
}

#[test]
#[timeout("4m")]
async fn scheduled_cancellation_by_another_agent_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::AgentInvocation;
    use golem_worker_executor::model::LookupResult;

    let context = TestContext::new(last_unique_id);
    // Without management permission, only the recorded starter may cancel.
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            create_direct_invocation_auth: Some(Arc::new(|| {
                Arc::new(crate::invocation_reads::HandleManagementAuth::new(
                    Arc::new(AtomicBool::new(false)),
                ))
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let server = agent_key!("ScheduledInvocationServer", "wrong-canceller");
    let target = executor.start_agent(&component.id, server.clone()).await?;
    let owner = executor
        .start_agent(
            &component.id,
            agent_key!("ScheduledInvocationClient", "wrong-canceller-owner"),
        )
        .await?;
    let other = executor
        .start_agent(
            &component.id,
            agent_key!("ScheduledInvocationClient", "wrong-canceller-other"),
        )
        .await?;
    let owned = target.clone();
    let key = golem_common::model::InvocationId(uuid::Uuid::new_v4());
    let due = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(5);
    let worker = executor.active_agent(&owned).await.unwrap().primary();
    worker
        .schedule_invocation(
            AgentInvocation::AgentMethod {
                idempotency_key: key,
                method_name: "inc_global_by".to_string(),
                input: data_value!(37u64).into_parts().1.try_into().unwrap(),
                allow_streams: false,
                invocation_context: InvocationContextStack::fresh(),
                caller: callers::agent(
                    owner.agent_id,
                    golem_common::model::agent::AgentTypeName(
                        "ScheduledInvocationClient".to_string(),
                    ),
                ),
                scope_card: None,
            },
            due,
        )
        .await?;

    // Another agent knows the invocation's ID, but it is not the recorded immediate caller and
    // has no management permission.
    let refused = crate::invocation_reads::handle_operation(
        &executor,
        &target,
        &other.agent_id,
        key,
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation::Cancel,
    )
    .await?;
    assert!(
        matches!(
            &refused,
            golem_api_grpc::proto::golem::workerexecutor::v1::invocation_handle_response::Result::Failure(error)
                if matches!(
                    error.error,
                    Some(golem_api_grpc::proto::golem::worker::v1::worker_execution_error::Error::PermissionDenied(_))
                )
        ),
        "{refused:?}"
    );

    // The call completes with a successful result: it was not cancelled.
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if let LookupResult::Complete(result) = worker.lookup_invocation_result(&key).await? {
                break result;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &server, "get_global_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        37
    );
    drop(worker);
    Ok(())
}

#[test]
#[timeout("4m")]
async fn guest_schedule_cancellation_survives_restart_and_stale_wakes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::{AgentInvocation, ScheduleId};
    use golem_worker_executor::services::worker_activator::ExactExistingDelivery;
    use golem_worker_executor::services::{HasWorkerActivator, UsesAllDeps};

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let server_name = "guest-schedule-cancellation";
    let server = agent_key!("ScheduledInvocationServer", server_name);
    let caller = agent_key!("ScheduledInvocationClient", "schedule-owner");
    let target = executor.start_agent(&component.id, server.clone()).await?;
    let caller_id = executor.start_agent(&component.id, caller.clone()).await?;
    let owned = target.clone();
    tokio::time::timeout(Duration::from_secs(30), async {
        while executor.worker_is_loaded(&owned).await {
            executor.stop_worker_if_idle(&owned).await?;
            tokio::task::yield_now().await;
        }
        anyhow::Ok(())
    })
    .await??;
    let due = jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1);
    executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "schedule_at",
            data_value!(server_name.to_string(), due.as_second() as u64, 0u32),
        )
        .await?;
    assert!(!executor.worker_is_loaded(&owned).await);
    let status = executor.attached_agent_status(&target.agent_id).await?;
    let scheduled = status
        .pending_invocations
        .iter()
        .filter(|pending| pending.not_before.is_some())
        .collect::<Vec<_>>();
    assert_eq!(scheduled.len(), 1);
    let key = *scheduled[0].idempotency_key().unwrap();
    assert_eq!(
        scheduled[0].not_before.unwrap().to_millis(),
        due.as_second() as u64 * 1000
    );
    let fingerprint = executor.get_worker_metadata(&target).await?.fingerprint;
    let receipt = ScheduleId::for_invocation(fingerprint, &key);
    drop(status);
    drop(executor);

    let executor = start(deps, &context).await?;
    executor
        .invoke_and_await_agent(&component, &caller, "cancel_scheduled", data_value!())
        .await?;
    assert!(!executor.worker_is_loaded(&owned).await);
    assert!(
        executor
            .attached_agent_status(&target.agent_id)
            .await?
            .pending_invocations
            .iter()
            .all(|pending| !pending.has_idempotency_key(&key))
    );
    // A wake already fetched before cancellation cannot restore the removed payload.
    {
        let worker = executor.active_agent(&owned).await.unwrap().primary();
        let activator = worker.all().worker_activator();
        for _ in 0..2 {
            assert!(
                !activator
                    .enqueue_exact_existing(
                        &owned,
                        fingerprint,
                        ExactExistingDelivery::WakeInvocation(key),
                    )
                    .await?
            );
        }
    }
    assert!(!executor.worker_is_loaded(&owned).await);
    drop(executor);

    let executor = start(deps, &context).await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &server, "get_global_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        0
    );
    executor.delete_worker(&target).await?;
    drop(executor);

    // Completed caller replay must not look up or recreate the deleted schedule recipient.
    let executor = start(deps, &context).await?;
    executor
        .invoke_and_await_agent(&component, &caller, "get_global_value", data_value!())
        .await?;
    assert!(executor.get_worker_metadata(&target).await.is_err());
    executor.start_agent(&component.id, server.clone()).await?;
    let successor = executor.get_worker_metadata(&target).await?.fingerprint;
    assert_ne!(successor, fingerprint);
    // The successor's invocations get IDs derived from its own fingerprint, so the same request
    // key gives it another ID, and the old ID names nothing there: a cancel through it is not
    // found and leaves the successor's schedule alone.
    let request_key = golem_common::model::InvocationRequestKey::Internal(IdempotencyKey::fresh());
    let derived = |fingerprint| {
        request_key
            .finalize(target.agent_id, fingerprint, "inc_global_by")
            .id()
    };
    let successor_key = derived(successor);
    assert_ne!(successor_key, derived(fingerprint));
    {
        let worker = executor.active_agent(&owned).await.unwrap().primary();
        let successor_receipt = worker
            .schedule_invocation(
                AgentInvocation::AgentMethod {
                    idempotency_key: successor_key,
                    method_name: "inc_global_by".to_string(),
                    allow_streams: false,
                    input: data_value!(91u64).into_parts().1.try_into().unwrap(),
                    invocation_context: InvocationContextStack::fresh(),
                    caller: callers::agent(caller_id.agent_id, caller.agent_type.clone()),
                    scope_card: None,
                },
                due,
            )
            .await?;
        assert_ne!(successor_receipt, receipt);
    }
    let stale = crate::invocation_reads::handle_operation(
        &executor,
        &target,
        &caller_id.agent_id,
        key,
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation::Cancel,
    )
    .await?;
    assert!(
        matches!(
            &stale,
            golem_api_grpc::proto::golem::workerexecutor::v1::invocation_handle_response::Result::Success(success)
                if matches!(
                    success.result,
                    Some(golem_api_grpc::proto::golem::workerexecutor::v1::invocation_handle_success::Result::NotFound(_))
                )
        ),
        "{stale:?}"
    );
    assert!(
        executor
            .attached_agent_status(&target.agent_id)
            .await?
            .pending_invocations
            .iter()
            .any(|pending| pending.has_idempotency_key(&successor_key))
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &server, "get_global_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        0
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn error_handling_when_worker_is_invoked_with_wrong_parameter_type(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let agent_id = agent_key!("FailingCounter", "wrong-parameter-type-1");
    let _worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let failure = executor
        .invoke_and_await_agent(&component, &agent_id, "add", data_value!("not-a-number"))
        .await;

    let success = executor
        .invoke_and_await_agent(&component, &agent_id, "add", data_value!(5u64))
        .await;

    executor.check_oplog_is_queryable(&_worker_id).await?;
    drop(executor);

    assert!(failure.is_err());
    assert!(success.is_ok());
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn delete_worker_during_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let agent_id = agent_key!("Clock", "delete-worker-during-invocation");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    info!("Enqueuing invocations");
    // Enqueuing a large number of invocations, each sleeping for 2 seconds
    for _ in 0..25 {
        executor
            .invoke_agent(&component, &agent_id, "sleep", data_value!(2u64))
            .await?;
    }

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(2))
        .await?;

    info!("Deleting the worker");
    executor.delete_worker(&worker_id).await?;

    info!("Invoking again");
    // Invoke it one more time - it should create a new instance and return successfully
    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "sleep", data_value!(1u64))
        .await?;

    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let result_value = result
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;
    // `sleep` returns `Result<(), String>`; in the schema-native model the unit
    // `()` ok branch carries no payload (`result<_, string>`), so the `Ok`
    // payload is `None`.
    assert_eq!(
        result_value,
        SchemaValue::Result(ResultValuePayload::Ok { value: None })
    );
    assert_eq!(metadata.pending_invocation_count, 0);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("120s")]
async fn invoking_worker_while_its_getting_deleted_works(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let agent_id = agent_key!("RpcGlobalState", "worker");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // Spawns a task that repeatedly invokes inc_global_by(1) and checks the counter.
    // Exits when either:
    // - the counter resets (worker was deleted and recreated), or
    // - an invocation fails (caught the deletion in-flight)
    let invoking_task = {
        let executor = executor.clone();
        let component_clone = component.clone();
        let agent_id = agent_id.clone();
        tokio::spawn(async move {
            let mut expected_counter: u64 = 0;
            let mut iteration: u64 = 0;
            loop {
                iteration += 1;
                match executor
                    .invoke_and_await_agent(
                        &component_clone,
                        &agent_id,
                        "inc_global_by",
                        data_value!(1u64),
                    )
                    .await
                {
                    Ok(_) => {
                        expected_counter += 1;
                    }
                    Err(error) => {
                        break Err(error);
                    }
                }

                match executor
                    .invoke_and_await_agent(
                        &component_clone,
                        &agent_id,
                        "get_global_value",
                        data_value!(),
                    )
                    .await
                {
                    Ok(result) => {
                        let value = result.into_typed::<u64>();
                        match value {
                            Ok(v) => {
                                if v < expected_counter {
                                    break Ok(());
                                }
                                expected_counter = v;
                            }
                            other => {
                                tracing::warn!(iteration, expected_counter, value = ?other, "Unexpected value while checking global counter")
                            }
                        }
                    }
                    Err(error) => {
                        break Err(error);
                    }
                }
            }
        })
    };

    tokio::time::sleep(Duration::from_millis(100)).await;
    let deleting_task_cancel_token = CancellationToken::new();
    {
        let executor = executor.clone();
        let worker_id = worker_id.clone();
        let deleting_task_cancel_token = deleting_task_cancel_token.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = deleting_task_cancel_token.cancelled() => {
                        break
                    },
                    result = executor.delete_worker(&worker_id) => {
                        let _ = result;
                    }
                }
            }
        })
    };

    let _invocation_result = invoking_task.await?;
    deleting_task_cancel_token.cancel();

    // Either the counter reset was detected (Ok) or the invocation failed (Err).
    // Both are valid outcomes of invoking while deleting.
    Ok(())
}

/// Same environment, different account: when account A lazily creates a worker
/// for a component owned by account B (e.g. via cross-account RPC), the newly
/// created worker's `created_by` must be account B (the component owner), not
/// account A (the caller).
///
/// This simulates the `create_worker` gRPC path where `auth_ctx` carries the
/// caller's account (A) but the component is owned by a different account (B).
/// The `get_or_create_worker_metadata` code must use the component's
/// `account_id` for `created_by`, not the caller-provided account.
#[test]
#[tracing::instrument]
async fn worker_created_by_reflects_component_owner_not_caller(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        CreateWorkerRequest, create_worker_response,
    };
    use golem_service_base::model::auth::{AuthCtx, UserAuthCtx};

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    // Store the component in the default environment.
    // The component is owned by context.account_id (= account B, the owner).
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let component_owner_account_id = component.account_id;

    // This is account A — the caller who is lazily creating a worker for
    // account B's component. It must differ from the component owner.
    let caller_account_id = AccountId::new();
    assert_ne!(caller_account_id, component_owner_account_id);

    // Build an auth_ctx that carries the caller's account (A), simulating
    // what happens during cross-account RPC.
    let caller_auth_ctx: golem_api_grpc::proto::golem::auth::AuthCtx = AuthCtx::User(UserAuthCtx {
        account_id: caller_account_id,
        account_email: golem_common::model::account::AccountEmail::new("caller@golem"),
        account_plan_id: context.account_plan_id,
        account_roles: context.account_roles.clone(),
        effective_surface: golem_common::model::card::EffectiveSurface {
            source_card_ids: Vec::new(),
            lower: Vec::new(),
            upper: Vec::new(),
        },
        delegation_surface: None,
        authenticated_by: None,
    })
    .into();

    let agent_key = agent_key!("Clock", "cross-account-attribution-test");
    let agent_id = crate::agent::keyed_agent_id(component.environment_id, &agent_key);

    let response = executor
        .client
        .clone()
        .create_worker(CreateWorkerRequest {
            constructor: Some(crate::agent::proto_agent_key(&agent_key)?),
            unkeyed_id: None,
            component_id: Some(component.id.into()),
            component_owner_account_id: Some(component_owner_account_id.into()),
            environment_id: Some(component.environment_id.into()),
            env: Default::default(),
            config: Vec::new(),
            ignore_already_existing: false,
            auth_ctx: Some(caller_auth_ctx),
            caller: Some(callers::anonymous().into()),
            invocation_context: None,
            idempotency_key: None,
            freshness_disposition: 0,
            invocation: None,
        })
        .await?
        .into_inner();

    match response.result {
        Some(create_worker_response::Result::Success(_)) => {}
        Some(create_worker_response::Result::Failure(error)) => {
            return Err(anyhow!("create_worker failed: {error:?}"));
        }
        None => return Err(anyhow!("No response from create_worker")),
    }

    // Retrieve the worker metadata and verify created_by is the component
    // owner (account B), not the caller (account A).
    let metadata = executor.get_worker_metadata(&agent_id).await?;

    drop(executor);

    assert_eq!(
        metadata.created_by, component_owner_account_id,
        "Worker created_by should be the component owner's account (B), not the caller's (A)"
    );

    Ok(())
}

/// Different environment, different account: an agent lives in the environment of its
/// component, so a create that names the caller's environment A for a component of
/// environment B is rejected, and no agent exists in either environment afterwards.
#[test]
#[tracing::instrument]
async fn create_rejects_an_environment_that_does_not_own_the_component(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        CreateWorkerRequest, create_worker_response,
    };
    use golem_common::model::environment::EnvironmentId;
    use golem_service_base::model::auth::{AuthCtx, UserAuthCtx};

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    // Store the component in the default environment (= environment B).
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let component_owner_account_id = component.account_id;
    let component_environment_id = component.environment_id;

    // These are the caller's values (environment A, account A).
    let caller_account_id = AccountId::new();
    let caller_environment_id = EnvironmentId::new();
    assert_ne!(caller_account_id, component_owner_account_id);
    assert_ne!(caller_environment_id, component_environment_id);

    let caller_auth_ctx: golem_api_grpc::proto::golem::auth::AuthCtx = AuthCtx::User(UserAuthCtx {
        account_id: caller_account_id,
        account_email: golem_common::model::account::AccountEmail::new("caller@golem"),
        account_plan_id: context.account_plan_id,
        account_roles: context.account_roles.clone(),
        effective_surface: golem_common::model::card::EffectiveSurface {
            source_card_ids: Vec::new(),
            lower: Vec::new(),
            upper: Vec::new(),
        },
        delegation_surface: None,
        authenticated_by: None,
    })
    .into();

    let agent_key = agent_key!("Clock", "cross-env-attribution-test");
    let agent_id = crate::agent::keyed_agent_id(component.environment_id, &agent_key);

    // An agent lives in the environment of its component. A create that names the caller's
    // environment for a component of another environment is rejected and stores nothing.
    let response = executor
        .client
        .clone()
        .create_worker(CreateWorkerRequest {
            constructor: Some(crate::agent::proto_agent_key(&agent_key)?),
            unkeyed_id: None,
            component_id: Some(component.id.into()),
            component_owner_account_id: Some(caller_account_id.into()),
            environment_id: Some(caller_environment_id.into()),
            env: Default::default(),
            config: Vec::new(),
            ignore_already_existing: false,
            auth_ctx: Some(caller_auth_ctx),
            caller: Some(callers::anonymous().into()),
            invocation_context: None,
            idempotency_key: None,
            freshness_disposition: 0,
            invocation: None,
        })
        .await?
        .into_inner();

    match response.result {
        Some(create_worker_response::Result::Failure(error)) => {
            let error = WorkerExecutorError::try_from(error).map_err(|error| anyhow!(error))?;
            assert_eq!(
                error,
                WorkerExecutorError::invalid_request(
                    "The component does not belong to the agent's environment"
                )
            );
        }
        other => return Err(anyhow!("create_worker must fail, got {other:?}")),
    }

    let caller_agent_id = OwnedAgentId::new(caller_environment_id, &agent_id.agent_id);
    assert_eq!(executor.get_worker_metadata_opt(&agent_id).await?, None);
    assert_eq!(
        executor.get_worker_metadata_opt(&caller_agent_id).await?,
        None
    );
    drop(executor);

    Ok(())
}

/// When a worker is created with a caller account that differs from the
/// component owner, the resource limits (fuel, storage quotas) must be
/// initialized for the **component owner's** account, not the caller's.
/// Otherwise, all resource consumption is attributed to the wrong account.
#[test]
#[tracing::instrument]
#[timeout("30s")]
async fn resource_limits_initialized_for_component_owner_not_caller(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use async_trait::async_trait;
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        CreateWorkerRequest, create_worker_response,
    };
    use golem_service_base::model::auth::{AuthCtx, UserAuthCtx};
    use golem_worker_executor::services::resource_limits::{AtomicResourceEntry, ResourceLimits};
    use golem_worker_executor_test_utils::start_with_resource_limits;
    use std::collections::HashSet;
    use std::sync::Mutex;

    /// Records every `account_id` passed to `initialize_account`, while
    /// returning unlimited resources so the worker can run normally.
    struct RecordingResourceLimits {
        initialized_accounts: Mutex<Vec<AccountId>>,
    }

    impl RecordingResourceLimits {
        fn new() -> Self {
            Self {
                initialized_accounts: Mutex::new(Vec::new()),
            }
        }

        fn initialized_accounts(&self) -> Vec<AccountId> {
            self.initialized_accounts.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ResourceLimits for RecordingResourceLimits {
        async fn initialize_account(
            &self,
            account_id: AccountId,
        ) -> Result<
            Arc<AtomicResourceEntry>,
            golem_service_base::error::worker_executor::WorkerExecutorError,
        > {
            self.initialized_accounts.lock().unwrap().push(account_id);
            Ok(Arc::new(AtomicResourceEntry::new(
                u64::MAX,
                usize::MAX,
                usize::MAX,
                u64::MAX,
                u64::MAX,
            )))
        }
    }

    let context = TestContext::new(last_unique_id);
    let recording = Arc::new(RecordingResourceLimits::new());
    let executor = start_with_resource_limits(deps, &context, recording.clone()).await?;

    // Store the component — it is owned by context.account_id (= account B).
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let component_owner_account_id = component.account_id;

    // This is account A — the "caller" who creates the worker on behalf of
    // account B's component.
    let caller_account_id = AccountId::new();
    assert_ne!(caller_account_id, component_owner_account_id);

    let caller_auth_ctx: golem_api_grpc::proto::golem::auth::AuthCtx = AuthCtx::User(UserAuthCtx {
        account_id: caller_account_id,
        account_email: golem_common::model::account::AccountEmail::new("caller@golem"),
        account_plan_id: context.account_plan_id,
        account_roles: context.account_roles.clone(),
        effective_surface: golem_common::model::card::EffectiveSurface {
            source_card_ids: Vec::new(),
            lower: Vec::new(),
            upper: Vec::new(),
        },
        delegation_surface: None,
        authenticated_by: None,
    })
    .into();

    let agent_key = agent_key!("Clock", "resource-limits-attribution-test");

    // Create the worker with the CALLER's auth_ctx (account A).
    let response = executor
        .client
        .clone()
        .create_worker(CreateWorkerRequest {
            constructor: Some(crate::agent::proto_agent_key(&agent_key)?),
            unkeyed_id: None,
            component_id: Some(component.id.into()),
            component_owner_account_id: Some(component_owner_account_id.into()),
            environment_id: Some(component.environment_id.into()),
            env: Default::default(),
            config: Vec::new(),
            ignore_already_existing: false,
            auth_ctx: Some(caller_auth_ctx),
            caller: Some(callers::anonymous().into()),
            invocation_context: None,
            idempotency_key: None,
            freshness_disposition: 0,
            invocation: None,
        })
        .await?
        .into_inner();

    match response.result {
        Some(create_worker_response::Result::Success(_)) => {}
        Some(create_worker_response::Result::Failure(error)) => {
            return Err(anyhow!("create_worker failed: {error:?}"));
        }
        None => return Err(anyhow!("No response from create_worker")),
    }

    // The resource limits service must have been initialized for the
    // component owner (account B), not the caller (account A).
    let initialized: HashSet<AccountId> = recording.initialized_accounts().into_iter().collect();

    drop(executor);

    assert_eq!(
        initialized,
        HashSet::from([component_owner_account_id]),
        "Resource limits must be initialized only for the component owner (B), \
         not the caller (A = {caller_account_id})"
    );

    Ok(())
}

/// Control for [`a_caller_is_answered_when_its_agents_shard_is_taken_away`].
///
/// An agent's shard leaves this executor and comes straight back, and the
/// promise it is parked on is then completed here. A revoke gives the agent up
/// rather than restarting it in place - a restart would reopen its oplog at an
/// epoch this executor no longer holds - so the caller is answered at once with
/// an error it can retry, and the shard returning a moment later does not
/// un-answer it. What has to survive the round trip is the work: the agent is
/// this executor's again, the invocation it was running finishes here, and the
/// retry worker-service makes under the same idempotency key is handed that
/// result instead of running it a second time. So the test below is measuring
/// the handoff and not the giving-up.
///
/// It does *not* prove the `select!` is cancel-safe, though it did have to stop
/// claiming that twice. Only the `wait_for` future is dropped on a tick;
/// `EventsSubscription` keeps the same `broadcast::Receiver`, which holds its
/// cursor and buffers anything published while no `recv()` is pending. Nothing
/// is rebuilt, so nothing can be lost, and no test here could tell you
/// otherwise: the promise below is completed at a moment uncorrelated with the
/// tick, so a genuinely lossy variant would pass this almost every time.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_caller_is_answered_when_its_agents_shard_comes_back(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let mut parked = park_a_caller_on_a_promise(
        &executor,
        &context,
        host_api_tests,
        "promise-shard-returned",
    )
    .await?;

    info!("Revoking the shard, then handing it straight back");

    revoke_shard_zero(&executor).await?;
    assign_shard_zero(&executor).await?;

    // Answered by the giving-up, not left to the ownership re-check: the revoke reached this
    // executor, so nothing here waits to find out that the agent moved.
    let answer = parked
        .answer_within(
            Duration::from_secs(20),
            "caller parked in invoke_and_await was never answered, although the revoke had \
             already given its agent up here",
        )
        .await?;
    let error = answer.expect_err(
        "the agent was given up when its shard was revoked, so the parked call cannot have \
         been handed a value",
    );
    let rendered = format!("{error:#}");
    assert!(
        rendered.contains("ShardingNotReady") || rendered.contains("Sharding not ready"),
        "the caller has to be told to retry rather than handed a failure it would surface to \
         the user; instead it got: {rendered}"
    );

    // Sit here long enough for the re-check to have run several times, so the retry below is
    // answered by an agent that survived the window rather than one that happened to be quick.
    sleep(INVOCATION_OWNERSHIP_RECHECK_INTERVAL * 3).await;

    parked.complete_the_promise(&executor, vec![42]).await?;

    let value = parked
        .retry_within(
            &executor,
            Duration::from_secs(60),
            "the retry was never answered even though the shard came back and the promise \
             was completed on this executor",
        )
        .await?;
    assert_eq!(
        value,
        SchemaValue::List {
            elements: vec![SchemaValue::U8(42)]
        }
    );

    // The value alone cannot tell the retry being handed the parked call's own answer apart from
    // a second, independent run of `await_promise` that happened to read the same completed
    // promise: both return `[42]`. Count the method's oplog pair instead - the idempotency key
    // must have deduplicated the retry into the original invocation, so there can only be one.
    use golem_common::model::oplog::{PublicAgentInvocation, PublicOplogEntry};
    let oplog = executor
        .get_oplog(&parked.agent_id, OplogIndex::INITIAL)
        .await?;
    let started = oplog
        .iter()
        .filter(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(params) => matches!(
                &params.invocation,
                PublicAgentInvocation::AgentMethodInvocation(m)
                    if m.method_name.replace('-', "_") == "await_promise"
            ),
            _ => false,
        })
        .count();
    let finished = oplog
        .iter()
        .filter(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationFinished(params) => params
                .method_name
                .as_deref()
                .is_some_and(|name| name.replace('-', "_") == "await_promise"),
            _ => false,
        })
        .count();
    assert_eq!(
        (started, finished),
        (1, 1),
        "the retry under the same idempotency key must be answered from the recorded run, not \
         by executing await_promise a second time"
    );
    Ok(())
}

/// An executor that loses an agent must answer anyone still awaiting it.
///
/// [`Worker::wait_for_invocation_result`] can end in exactly two ways: the
/// result turns up in this `Worker`'s in-memory state, or an
/// `Event::InvocationCompleted` lands on *this executor's* event bus. Once the
/// agent belongs to a different executor, neither can happen here - the work is
/// finished over there, on a bus this caller does not subscribe to. There is no
/// timeout and no ownership re-check, so the caller waits for as long as it is
/// willing to. Chaos scenario S11 measured that as the client's own
/// timeout, 120s, on an executor that was never killed and whose transport was
/// never disturbed, so nothing below the application layer had anything to
/// notice.
///
/// What it should get is an error worker-service answers by invalidating its
/// routing table and retrying against the new owner. Two errors carry that
/// meaning, and which one arrives depends on how the agent was lost: a revoke
/// that reaches this executor gives the agent up and answers its callers with
/// `ShardingNotReady` at once, while a shard that moves without a revoke
/// arriving is caught by the periodic ownership re-check, which reports
/// `InvalidShardId`. Either is a retry; silence is not.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_caller_is_answered_when_its_agents_shard_is_taken_away(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let mut parked =
        park_a_caller_on_a_promise(&executor, &context, host_api_tests, "promise-shard-taken")
            .await?;

    info!("Revoking the shard that owns the suspended agent, for good");

    revoke_shard_zero(&executor).await?;

    // The agent is somebody else's now. Whatever this executor does about that,
    // the caller holding an open invoke_and_await has to be told something: an
    // error it can retry against the new owner is fine, silence is not.
    // Four turns of INVOCATION_OWNERSHIP_RECHECK_INTERVAL, which is 5s. Left
    // absolute on purpose: a bound derived from that constant would stretch
    // along with it, and this test has to stay red when it is neutralised.
    let answer = parked
        .answer_within(
            Duration::from_secs(20),
            "caller parked in invoke_and_await was never answered, although this \
             executor no longer owns the agent and can never finish the call",
        )
        .await?;
    info!(result = ?answer, "caller was answered");

    let error =
        answer.expect_err("nobody completed the promise, so the only honest answer is an error");
    let rendered = format!("{error:#}");
    assert!(
        rendered.contains("ShardingNotReady")
            || rendered.contains("Sharding not ready")
            || rendered.contains("InvalidShardId"),
        "the caller has to be told the shard moved, because that is what makes \
         worker-service invalidate its routing table and retry against the new \
         owner; instead it got: {rendered}"
    );
    Ok(())
}

/// A result that lands while ownership is being checked must still win.
///
/// The check and the completion are not ordered against each other. If the
/// check comes back "not ours" a moment after the invocation finished here, the
/// caller has to be handed its result rather than sent to a new owner that
/// would run the work a second time. Mutation testing is what found this:
/// deleting the re-poll from the timer arm left every other test green.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_result_that_lands_while_ownership_is_being_checked_still_reaches_the_caller(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let (overrides, controls) = fake_ownership();
    let executor = start_with_overrides(deps, &context, overrides).await?;

    let parked =
        park_a_caller_on_a_promise(&executor, &context, host_api_tests, "promise-check-race")
            .await?;

    controls.hold_the_next_check().await?;

    info!("Ownership check is held open; landing the result behind it");

    parked.complete_the_promise(&executor, vec![42]).await?;
    executor
        .wait_for_status(&parked.agent_id, AgentStatus::Idle, Duration::from_secs(20))
        .await?;

    // Only now does the held check report that the agent is not ours. The
    // result is already sitting in the agent's invocation results.
    controls.release_the_held_check()?;

    let value = parked
        .value_within(
            Duration::from_secs(20),
            "caller was never answered, although its result had already landed",
        )
        .await?;
    assert_eq!(
        value,
        SchemaValue::List {
            elements: vec![SchemaValue::U8(42)]
        }
    );

    // Without this the test also passes when the held check reports that the
    // agent is still ours, which exercises none of the code it is aimed at.
    assert_eq!(
        controls.agent_moved_reports(),
        1,
        "the caller's re-check should have been told exactly once that the agent had moved"
    );
    Ok(())
}

/// An executor that does not know its shards yet has not lost the agent.
///
/// `check_worker` fails in that state too, with the `Unknown` that
/// `sharding_not_ready_error` produces, and only `InvalidShardId` means the
/// agent has moved. Treating any failure as a move would fail callers during
/// startup and rebalance windows, when an assignment is simply on its way.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_caller_is_not_given_up_on_while_the_shard_assignment_is_missing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let (overrides, controls) = fake_ownership();
    let executor = start_with_overrides(deps, &context, overrides).await?;

    let parked =
        park_a_caller_on_a_promise(&executor, &context, host_api_tests, "promise-not-ready")
            .await?;

    info!("Reporting no shard assignment for long enough to span several re-checks");

    controls.pretend_the_assignment_is_missing();
    sleep(INVOCATION_OWNERSHIP_RECHECK_INTERVAL * 2 + Duration::from_secs(1)).await;
    controls.stop_pretending();

    // Both bounds earn their place. Without the lower one this passes against an
    // executor that never had the fake installed and reported nothing at all.
    // Without the upper one it passes just as happily when the re-check stops
    // being paced and spins: dropping the deadline reset in
    // `wait_for_invocation_result` turns these two checks into millions, and
    // every other assertion in this file is blind to that.
    let checks = controls.assignment_missing_reports();
    assert!(
        (2..=5).contains(&checks),
        "expected a handful of re-checks across an 11s window while the assignment \
         was missing, got {checks}"
    );

    parked.complete_the_promise(&executor, vec![42]).await?;

    let value = parked
        .value_within(
            Duration::from_secs(30),
            "caller was given up on while this executor merely did not know its \
             shards yet",
        )
        .await?;
    assert_eq!(
        value,
        SchemaValue::List {
            elements: vec![SchemaValue::U8(42)]
        }
    );
    Ok(())
}

/// The ownership re-check has to run while the event bus is lagging, too.
///
/// A subscriber that has fallen `invocation_result_broadcast_capacity` events
/// behind is handed `Lagged` the instant it is polled, and the wait backs off
/// 100ms and starts over. When unrelated events keep overflowing the buffer
/// inside that 100ms, every restart is handed `Lagged` at once. A `select!`
/// that polls the subscription ahead of the deadline then takes that arm every
/// time and never reaches the deadline, so the caller whose agent moved is
/// back to waiting out its own timeout, which is the one thing the re-check
/// exists to prevent.
///
/// The buffer is shrunk to 16 so a burst of 64 every 50ms is enough to keep
/// the receiver behind; with the default 100000 the flood would have to be
/// that much larger to say the same thing.
///
/// The agent is moved by [`fake_ownership`] rather than by a real revoke. A
/// revoke that reaches this executor gives the agent up and answers its callers
/// itself, so the re-check this test exists for would never run and the flood
/// would prove nothing.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_caller_is_answered_when_its_agents_shard_is_taken_away_while_the_event_bus_lags(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let (mut overrides, controls) = fake_ownership();
    overrides.configure = Some(Arc::new(|config| {
        config.limits.invocation_result_broadcast_capacity = 16;
    }));
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let mut parked = park_a_caller_on_a_promise(
        &executor,
        &context,
        host_api_tests,
        "promise-shard-taken-bus-lagging",
    )
    .await?;

    let events = executor.event_bus(&parked.agent_id.agent_id).await?;

    info!("Reporting the agent as moved, then flooding the event bus with somebody else's news");

    controls.pretend_the_agent_moved();

    let somebody_else = crate::agent::keyed_agent_id(
        context.default_environment_id,
        &agent_key!("GolemHostApi", "somebody-else-entirely"),
    )
    .agent_id;
    // A probe that is never read, on the same bus. A quiet bus answers the
    // caller too, so without this the assertion below passes whether or not
    // the flood reaches the buffer at all.
    let mut probe = events.subscribe();
    let flood = tokio::spawn(async move {
        loop {
            for _ in 0..64 {
                events.publish(Event::WorkerLoaded {
                    agent_id: somebody_else,
                    start_attempt: uuid::Uuid::new_v4(),
                    result: Ok(()),
                });
            }
            sleep(Duration::from_millis(50)).await;
        }
    });

    // Left unread while the flood runs, so the buffer overflows under it however
    // the runtime schedules the two. Reading it straight away races the flood:
    // a reader on another worker thread can keep pace with it and never lag.
    sleep(Duration::from_millis(200)).await;
    let overflowed =
        tokio::time::timeout(Duration::from_secs(2), probe.wait_for(|_| None::<()>)).await;
    if !matches!(overflowed, Ok(Err(RecvError::Lagged(_)))) {
        flood.abort();
        bail!(
            "the flood did not overflow the event bus (probe saw {overflowed:?}), so this \
             test would say nothing about a lagging subscription"
        );
    }

    // Same absolute bound as the quiet-bus test, for the same reason.
    let answer = parked
        .answer_within(
            Duration::from_secs(20),
            "caller parked in invoke_and_await was never answered: this executor no \
             longer owns the agent, and the lagging event bus kept the ownership \
             re-check from ever running",
        )
        .await;
    flood.abort();
    let answer = answer?;
    info!(result = ?answer, "caller was answered");

    let error =
        answer.expect_err("nobody completed the promise, so the only honest answer is an error");
    let rendered = format!("{error:#}");
    assert!(
        rendered.contains("InvalidShardId"),
        "the caller has to be told the shard moved; instead it got: {rendered}"
    );
    // Without this the test also passes when the answer came from somewhere other than the
    // re-check, which is the one path the flood is here to starve.
    assert!(
        controls.agent_moved_reports() >= 1,
        "the ownership re-check never ran while the bus was lagging, so nothing here says the \
         deadline arm survives a starved subscription"
    );
    Ok(())
}

/// A stop that reaches a generation already given up must leave the generation that replaced it
/// alone.
///
/// A given-up agent passes through the stop's removal more than once - from its own loop and
/// again from the give-up that waited for it - and a handle kept past its generation can stop it
/// once more. Removal keyed by agent id alone would let any of those passes evict whatever was
/// cached under that id by then: here, the newer generation the shard's return created.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_stop_through_a_given_up_generation_leaves_the_next_generation_cached(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Clocks", "stale-generation-stop");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let owned_agent_id = OwnedAgentId::new(context.default_environment_id, &worker_id.agent_id);

    executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await?;
    let stale = executor
        .active_agent(&owned_agent_id)
        .await
        .ok_or_else(|| anyhow!("the agent is not cached after its first invocation"))?
        .primary();

    revoke_shard_zero(&executor).await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.worker_is_cached(&owned_agent_id).await {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the agent stayed cached after its shard was revoked"))?;

    assign_shard_zero(&executor).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await?;
    let fresh = executor
        .active_agent(&owned_agent_id)
        .await
        .ok_or_else(|| anyhow!("the agent is not cached after the shard came back"))?
        .primary();
    assert!(
        !Arc::ptr_eq(&stale, &fresh),
        "the shard's return must have created a new generation, or this test proves nothing"
    );

    // The stale generation is already unloaded and given up, so this goes straight to the
    // removal.
    stale.test_stop().await;

    assert!(
        executor.worker_is_cached(&owned_agent_id).await,
        "a stop through the given-up generation evicted the generation that replaced it"
    );
    let cached = executor
        .active_agent(&owned_agent_id)
        .await
        .ok_or_else(|| anyhow!("the agent is no longer cached"))?
        .primary();
    assert!(
        Arc::ptr_eq(&cached, &fresh),
        "the cached generation changed under a stop through a stale handle"
    );
    executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await?;
    Ok(())
}

/// A retry scheduled before the shard moved must not resume the agent afterwards.
///
/// A crash schedules the loop's own restart. If the shard is revoked in that window, the agent is
/// retired, and the loop's gate on the retirement token (invocation_loop.rs, ahead of any new
/// generation) has to stop it instead: no restart here, no `Resumed` written to an oplog the new
/// owner is taking over, and the caller told to reroute. Without the gate the retry would win the
/// race and resume an agent this executor no longer owns.
#[test]
#[tracing::instrument]
#[timeout(120000)]
async fn a_retry_scheduled_before_a_revoke_does_not_resume_the_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Clocks", "retry-after-revoke");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let owned_agent_id = worker_id.clone();

    let invocation = {
        let executor = executor.clone();
        let component = component.clone();
        let agent_id = agent_id.clone();
        tokio::spawn(
            async move {
                executor
                    .invoke_and_await_agent(&component, &agent_id, "interruption", data_value!())
                    .await
            }
            .in_current_span(),
        )
    };
    tokio::time::sleep(Duration::from_secs(5)).await;

    // The crash schedules the loop's restart; the revoke lands while it is pending.
    let _ = executor.simulated_crash(&worker_id).await;
    revoke_shard_zero(&executor).await?;

    // Given up, so the pending retry must not bring it back: the agent leaves the cache and stays
    // out of it.
    tokio::time::timeout(Duration::from_secs(30), async {
        while executor.worker_is_cached(&owned_agent_id).await {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the agent stayed cached after its shard was revoked"))?;

    let result = tokio::time::timeout(Duration::from_secs(30), invocation)
        .await
        .map_err(|_| anyhow!("the caller was never answered after the revoke"))??;
    assert!(
        result.is_err(),
        "the invocation must be handed back to the caller to reroute, not completed by an \
         executor that no longer owns the shard"
    );

    sleep(Duration::from_secs(2)).await;
    assert!(
        !executor.worker_is_cached(&owned_agent_id).await,
        "a retry scheduled before the revoke resumed an agent this executor had given up"
    );

    // The shard coming back is what may start it again, from the oplog, as a new generation.
    assign_shard_zero(&executor).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await?;
    Ok(())
}

/// The other half of the stale-handle contract: a handle kept past its generation must not be able
/// to *start* it either.
///
/// The stop-side test above pins that a stale handle cannot evict the generation that replaced it.
/// This one pins the guard at the other end (`start_if_needed_internal`, worker/mod.rs): a start
/// through a given-up generation would take permits, could append `Resumed` to an oplog the new
/// owner is now writing, and would publish its failures, by agent id, to the waiters of the
/// generation that replaced it. The caller gets a retriable error instead, and the live generation
/// is untouched.
#[test]
#[tracing::instrument]
async fn a_start_through_a_given_up_generation_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Clocks", "stale-generation-start");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let owned_agent_id = worker_id.clone();

    executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await?;
    let stale = executor
        .active_agent(&owned_agent_id)
        .await
        .ok_or_else(|| anyhow!("the agent is not cached after its first invocation"))?
        .primary();

    revoke_shard_zero(&executor).await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.worker_is_cached(&owned_agent_id).await {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the agent stayed cached after its shard was revoked"))?;

    assign_shard_zero(&executor).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await?;
    let fresh = executor
        .active_agent(&owned_agent_id)
        .await
        .ok_or_else(|| anyhow!("the agent is not cached after the shard came back"))?
        .primary();
    assert!(
        !Arc::ptr_eq(&stale, &fresh),
        "the shard's return must have created a new generation, or this test proves nothing"
    );

    let refused = Worker::start_if_needed(stale.clone()).await;
    match refused {
        Err(WorkerExecutorError::ShardingNotReady | WorkerExecutorError::OplogFenced { .. }) => {}
        Err(other) => panic!(
            "a start through a given-up generation must be answered with something the caller can \
             retry on the new owner, got {other}"
        ),
        Ok(_) => panic!("a start through a given-up generation was allowed"),
    }

    let cached = executor
        .active_agent(&owned_agent_id)
        .await
        .ok_or_else(|| anyhow!("the agent is no longer cached"))?
        .primary();
    assert!(
        Arc::ptr_eq(&cached, &fresh),
        "the cached generation changed under a start through a stale handle"
    );
    executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await?;
    Ok(())
}

/// A caller awaiting an invocation whose oplog write was refused inside a host call must be told
/// to reroute.
///
/// A fence found in a host call surfaces as a `ShardLost` trap: the agent marks itself
/// given up and its loop stops without failing anyone. The executor's own assignment still
/// names the shard - this is the zombie, and nobody has told it - so the waiter's ownership
/// re-check keeps passing. Two things can answer the caller: the give-up spawned when the loop's
/// exit commit is refused, and the loop's own stop. The spawned one misses the caller whenever the
/// loop removes the agent before it looks, and nothing in a test can hold it back, so this pins
/// the outcome rather than that ordering.
///
/// The takeover lands while the guest is parked in `poll` inside `sleep_for`, after
/// `subscribe_duration` has committed through the status actor. The first write after it is then
/// the gated monotonic-clock hook's own commit when the guest reads the elapsed time: a refusal in
/// the host call, not in the status actor.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_caller_waiting_on_an_invocation_fenced_inside_a_host_call_is_told_to_reroute(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::PublicOplogEntry;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Clocks", "fenced-inside-a-host-call");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let owned_agent_id = worker_id.clone();

    let mut caller = {
        let executor = executor.clone();
        let component = component.clone();
        let agent_id = agent_id.clone();
        tokio::spawn(
            async move {
                executor
                    .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(6.0f64))
                    .await
            }
            .in_current_span(),
        )
    };
    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(10))
        .await?;

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            let subscribed = oplog.iter().any(|entry| match &entry.entry {
                PublicOplogEntry::End(end) => oplog.iter().any(|start| {
                    start.oplog_index == end.start_index
                        && matches!(
                            &start.entry,
                            PublicOplogEntry::Start(params)
                                if params.function_name == "monotonic_clock::subscribe_duration"
                        )
                }),
                _ => false,
            });
            if subscribed {
                return anyhow::Ok(());
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the guest never subscribed to its sleep"))??;
    // Lets `subscribe_duration`'s own commit finish, so the guest is parked in `poll` with about
    // five seconds of sleep left and nothing else is due to write.
    sleep(Duration::from_secs(1)).await;
    // Baseline for the no-further-progress check below: from here on, the guest's only next
    // durable operation is the monotonic-clock read that must be refused.
    let oplog_before_takeover = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;

    let mut clock = executor
        .gate_next_monotonic_clock_start(&owned_agent_id)
        .await?;
    take_agent_oplog_over_at_epoch(deps, &context, &owned_agent_id, 1).await?;

    let answer = match tokio::time::timeout(Duration::from_secs(30), &mut caller).await {
        Ok(joined) => joined?,
        Err(_) => {
            caller.abort();
            bail!(
                "the caller was never answered, although its agent's oplog has a new owner and \
                 this executor gave the agent up"
            );
        }
    };
    info!(result = ?answer, "caller was answered");
    let error =
        answer.expect_err("the invocation's writes were refused, so it cannot have a value");
    let rendered = format!("{error:#}");
    assert!(
        rendered.contains("ShardingNotReady") || rendered.contains("Sharding not ready"),
        "the caller has to be given the error worker-service reroutes on; instead it got: \
         {rendered}"
    );

    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.worker_is_cached(&owned_agent_id).await {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the fenced agent stayed cached on this executor"))?;

    // `entered()` only fires once the gated commit *succeeds* (`OwnerExecution::
    // test_after_monotonic_clock_start` sends it after the commit, not before), so its timing out
    // here does not by itself prove the guest ever reached the gate: the same timeout would be
    // observed if the agent had been interrupted by something else first, well before the
    // monotonic-clock read. Prove reachability directly from the oplog instead: nothing may follow
    // `subscribe_duration`'s `End` on this executor once the shard is taken away, since the
    // guest's only next durable operation is the monotonic-clock read the fence must have refused.
    let oplog_after = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog_after.len(),
        oplog_before_takeover.len(),
        "no oplog entries may follow `subscribe_duration`'s `End` once the shard is taken away; \
         the guest's next durable call is the monotonic-clock read the fence must have refused"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(500), clock.entered())
            .await
            .is_err(),
        "the gated clock commit went through, so the refusal was not the host call's"
    );
    Ok(())
}

/// An invocation enqueued onto an oplog that has a new owner must be refused, not accepted.
///
/// Enqueueing buffers the pending-invocation entry and commits it through the status actor, and
/// that commit is where the takeover is found. A refusal folded into "status unchanged" would
/// report the enqueue a success for a key that never reached the status, and neither the give-up
/// the refusal spawns nor the stop's removal fails keys the status does not hold - so nothing
/// would ever answer the caller.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn an_invocation_enqueued_onto_a_fenced_oplog_is_refused_rather_than_accepted(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Clocks", "fenced-enqueue");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let owned_agent_id = worker_id.clone();

    executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await?;
    let idle = executor
        .active_agent(&owned_agent_id)
        .await
        .ok_or_else(|| anyhow!("the agent is not cached after its first invocation"))?
        .primary();

    take_agent_oplog_over_at_epoch(deps, &context, &owned_agent_id, 1).await?;

    // The refusal has to come from the enqueue's own commit. Had anything written to the idle
    // agent first, the give-up that write spawned could evict it, and the invocation would then
    // be refused at a fresh generation's open instead, which proves nothing about the enqueue.
    let cached = executor
        .active_agent(&owned_agent_id)
        .await
        .ok_or_else(|| anyhow!("the idle agent left the cache before the enqueue reached it"))?
        .primary();
    assert!(
        Arc::ptr_eq(&idle, &cached),
        "the generation that opened the oplog at the old epoch is no longer the cached one"
    );

    let answer = tokio::time::timeout(
        Duration::from_secs(10),
        executor.invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64)),
    )
    .await
    .map_err(|_| {
        anyhow!(
            "the caller was never answered: the invocation was accepted onto an oplog whose \
             pending entry the storage refused"
        )
    })?;
    info!(result = ?answer, "caller was answered");
    let error = answer.expect_err("the pending entry was never committed, so there is no value");
    let rendered = format!("{error:#}");
    assert!(
        // Refused before acceptance, the fence arrives as a rejection carrying the error the
        // worker service reroutes on.
        rendered.contains("Sharding not ready") || rendered.contains("fenced"),
        "the caller has to be given the error worker-service reroutes on; instead it got: \
         {rendered}"
    );

    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.worker_is_cached(&owned_agent_id).await {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the fenced agent stayed cached on this executor"))?;
    Ok(())
}

#[test]
#[tracing::instrument]
async fn a_deletion_that_outlived_the_shard_leaves_the_agent_to_its_new_owner(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let name = agent_key!("Clocks", "deleted-after-its-shard-moved");
    let worker_id = executor.start_agent(&component.id, name.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &name, "sleep_for", data_value!(0.0f64))
        .await?;
    let owned = worker_id.clone();

    let hook = Arc::new(DeletionStageHook::new(
        owned.clone(),
        Some(WorkerDeletionStage::DurableStateRemoved),
        None,
    ));
    executor.set_worker_deletion_hook(hook.clone());
    let deleting = tokio::spawn({
        let executor = executor.clone();
        let worker_id = worker_id.clone();
        async move { executor.delete_worker(&worker_id).await }.in_current_span()
    });
    tokio::time::timeout(Duration::from_secs(10), hook.wait_until_gated())
        .await
        .map_err(|_| anyhow!("the deletion never reached the removal of the durable state"))?;

    // The deletion was accepted while this executor owned the shard. Before it gets to the agent's
    // state the shard moves on, and the new owner takes the oplog over.
    take_agent_oplog_over_at_epoch(deps, &context, &owned, 1).await?;
    let entries = agent_oplog_length(deps, &context, &owned).await?;
    assert!(entries > 0);
    hook.release();

    let result = tokio::time::timeout(Duration::from_secs(30), deleting).await??;
    let rendered = format!(
        "{:#}",
        result.expect_err("the deletion belongs to the shard's new owner now")
    );
    assert!(
        rendered.contains("ShardingNotReady")
            || rendered.contains("Sharding not ready")
            || rendered.contains("fenced"),
        "the caller has to be sent to the new owner; instead it got: {rendered}"
    );
    assert_eq!(
        agent_oplog_length(deps, &context, &owned).await?,
        entries,
        "a deletion that lost the shard removes nothing from the new owner's oplog"
    );

    // The failed deletion stays cached with the stages it completed, so a retry here meets the
    // fence again instead of repeating them. It leaves once the shard leaves this executor.
    assert!(
        executor.worker_is_cached(&owned).await,
        "the failed deletion left the cache before its shard left this executor"
    );
    revoke_shard_zero(&executor).await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.worker_is_cached(&owned).await {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the failed deletion stayed cached after its shard was revoked"))?;
    Ok(())
}

/// A deletion removes the agent's derived state first and its oplog last. When a removal before
/// the oplog fails, the oplog is still there, and the retry finishes the job from it.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_deletion_that_fails_before_the_oplog_is_finished_by_its_retry(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_worker_executor::storage::keyvalue::KeyValueStorageError;
    use golem_worker_executor::storage::keyvalue::fault_injecting::{
        FaultInjectingKeyValueStorage, KeyValueStorageFaults,
    };

    let context = TestContext::new(last_unique_id);
    let faults = KeyValueStorageFaults::default();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_key_value_storage: Some(Arc::new({
                let faults = faults.clone();
                move |storage| Arc::new(FaultInjectingKeyValueStorage::new(storage, faults.clone()))
            })),
            ..TestExecutorOverrides::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let name = agent_key!("Clocks", "deletion-retried-before-the-oplog-went");
    let worker_id = executor.start_agent(&component.id, name.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &name, "sleep_for", data_value!(0.0f64))
        .await?;
    let owned = worker_id.clone();

    // Armed once the deletion reaches the durable state, so the failure lands in the removal of the
    // derived state, before the oplog delete, rather than in an earlier stage.
    let hook = Arc::new(DeletionStageHook::new(
        owned.clone(),
        Some(WorkerDeletionStage::DurableStateRemoved),
        None,
    ));
    executor.set_worker_deletion_hook(hook.clone());
    let deleting = tokio::spawn({
        let executor = executor.clone();
        let worker_id = worker_id.clone();
        async move { executor.delete_worker(&worker_id).await }.in_current_span()
    });
    tokio::time::timeout(Duration::from_secs(10), hook.wait_until_gated())
        .await
        .map_err(|_| anyhow!("the deletion never reached the removal of the durable state"))?;
    faults.fail(
        "remove",
        1,
        KeyValueStorageError::Other("injected: key-value storage unavailable".to_string()),
    );
    hook.release();

    let first = tokio::time::timeout(Duration::from_secs(30), deleting).await??;
    assert!(
        first.is_err(),
        "the injected failure has to fail the first attempt"
    );
    assert!(
        agent_oplog_length(deps, &context, &owned).await? > 0,
        "the first attempt failed before it reached the oplog, which has to still be there"
    );

    executor.delete_worker(&worker_id).await?;
    assert!(executor.get_worker_metadata(&worker_id).await.is_err());
    Ok(())
}

/// A stop can be the first write to find that the shard has a new owner. Its final commit is
/// then refused, and the waiters of the invocations it cuts short have to be told to retry on the
/// new owner - not handed the stop's own error, which is cached as a failure the new owner's run
/// of the invocation never corrects.
///
/// The invocation is paused with its `AgentInvocationStarted` buffered and not yet committed,
/// so the stop's commit is not empty: an empty commit queries nothing and finds no fence.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_stop_that_finds_the_fence_on_its_own_commit_tells_the_caller_to_reroute(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Clocks", "fenced-on-the-stops-commit");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let owned_agent_id = worker_id.clone();
    executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await?;

    let mut started = executor
        .gate_next_invocation_started(&owned_agent_id)
        .await?;
    let idempotency_key = IdempotencyKey::fresh();
    let mut caller = {
        let executor = executor.clone();
        let component = component.clone();
        let agent_id = agent_id.clone();
        let idempotency_key = idempotency_key.clone();
        tokio::spawn(
            async move {
                executor
                    .invoke_and_await_agent_with_key(
                        &component,
                        &agent_id,
                        &idempotency_key,
                        "sleep_for",
                        data_value!(0.0f64),
                    )
                    .await
            }
            .in_current_span(),
        )
    };
    tokio::time::timeout(Duration::from_secs(10), started.entered())
        .await
        .map_err(|_| anyhow!("the invocation never buffered its start entry"))?;

    take_agent_oplog_over_at_epoch(deps, &context, &owned_agent_id, 1).await?;
    // An external stop carrying an error of its own, which the waiters must not be given.
    let deletion = {
        let executor = executor.clone();
        let worker_id = worker_id.clone();
        tokio::spawn(async move { executor.delete_worker(&worker_id).await }.in_current_span())
    };
    // The stop waits for the paused guest; let it go once the stop is under way.
    sleep(Duration::from_millis(500)).await;
    started.release();
    let _ = tokio::time::timeout(Duration::from_secs(30), deletion).await;

    let answer = match tokio::time::timeout(Duration::from_secs(30), &mut caller).await {
        Ok(joined) => joined?,
        Err(_) => {
            caller.abort();
            bail!("the caller was never answered");
        }
    };
    info!(result = ?answer, "caller was answered");
    let error = answer.expect_err("the invocation moved to the shard's new owner");
    let rendered = format!("{error:#}");
    assert!(
        rendered.contains("Sharding not ready") || rendered.contains("fenced"),
        "the caller has to be told to retry on the new owner; instead it got: {rendered}"
    );
    assert!(
        !rendered.contains("deleted"),
        "the stop's own error reached the caller: {rendered}"
    );

    // Nothing was cached for the key. A retry on this executor is turned away at admission - the
    // agent is being deleted here - but never answered from a cached failure, which comes back as
    // an invocation failure rather than a rejection.
    let retried = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &idempotency_key,
            "sleep_for",
            data_value!(0.0f64),
        )
        .await;
    if let Err(error) = &retried {
        let rendered = format!("{error:#}");
        assert!(
            !(rendered.contains("invocation failed") && rendered.contains("deleted")),
            "the retry was answered from a cached failure: {rendered}"
        );
    }
    Ok(())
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

/// Starts an agent, opens an `invoke_and_await` against it, and returns once
/// that call is parked on a promise.
///
/// The returned fiber is the caller. It is deliberately left running: every test
/// using this asks what the executor does to a caller it has stopped being able
/// to answer.
async fn park_a_caller_on_a_promise(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    host_api_tests: &PrecompiledComponent,
    agent_name: &str,
) -> anyhow::Result<ParkedCaller> {
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let agent_id = agent_key!("GolemHostApi", agent_name);
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let promise_id_value = executor
        .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    let promise_data = crate::raw_params(vec![promise_id_value.clone()]);

    // Parked under an explicit key so a test can reissue the call the way worker-service reissues
    // one it was told to reroute: the retry lands on this same invocation instead of starting a
    // second run of it.
    let idempotency_key = IdempotencyKey::fresh();

    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let key_clone = idempotency_key.clone();
    let params = promise_data.clone();
    let fiber = tokio::spawn(
        async move {
            executor_clone
                .invoke_and_await_agent_with_key(
                    &component_clone,
                    &agent_id_clone,
                    &key_clone,
                    "await_promise",
                    params,
                )
                .await
        }
        .in_current_span(),
    );

    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, Duration::from_secs(10))
        .await?;

    Ok(ParkedCaller {
        agent_id: worker_id,
        promise_id: promise_id_value,
        caller: fiber,
        component,
        parsed_agent_id: agent_id,
        idempotency_key,
        promise_data,
    })
}

/// A caller left parked inside `invoke_and_await`, and what a test needs to
/// either answer it or take its agent away.
struct ParkedCaller {
    agent_id: OwnedAgentId,
    promise_id: SchemaValue,
    caller: JoinHandle<anyhow::Result<AgentResult>>,
    /// What it takes to reissue the parked call under its own idempotency key.
    component: ComponentDto,
    parsed_agent_id: golem_common::model::agent::ParsedAgentKey,
    idempotency_key: IdempotencyKey,
    promise_data: golem_common::schema::TypedSchemaValue,
}

impl ParkedCaller {
    /// Waits for the parked call to come back. The outer result says whether it
    /// was answered at all; the inner one is what it was told.
    async fn answer_within(
        &mut self,
        patience: Duration,
        gave_up: &str,
    ) -> anyhow::Result<anyhow::Result<AgentResult>> {
        match tokio::time::timeout(patience, &mut self.caller).await {
            Ok(joined) => Ok(joined?),
            Err(_) => {
                self.caller.abort();
                Err(anyhow!("{gave_up}"))
            }
        }
    }

    /// Completes the promise this caller is parked on, which is what lets the
    /// invocation it is waiting for finish.
    async fn complete_the_promise(
        &self,
        executor: &TestWorkerExecutor,
        payload: Vec<u8>,
    ) -> anyhow::Result<()> {
        executor
            .complete_promise(
                &executor.context.default_environment_id,
                &promise_id_from_value(&self.promise_id),
                payload,
            )
            .await?;
        Ok(())
    }

    /// Reissues the parked call under its original idempotency key, the way
    /// worker-service reissues one an executor told it to reroute, and returns
    /// the value that retry is given.
    ///
    /// The key is what makes this a retry rather than a second run: an
    /// invocation already recorded under it is not executed again, so the answer
    /// here is the answer to the call that was parked.
    async fn retry_within(
        &self,
        executor: &TestWorkerExecutor,
        patience: Duration,
        gave_up: &str,
    ) -> anyhow::Result<SchemaValue> {
        tokio::time::timeout(
            patience,
            executor.invoke_and_await_agent_with_key(
                &self.component,
                &self.parsed_agent_id,
                &self.idempotency_key,
                "await_promise",
                self.promise_data.clone(),
            ),
        )
        .await
        .map_err(|_| anyhow!("{gave_up}"))??
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))
    }

    /// Waits for the parked call and returns the value it was given, failing if
    /// it was not answered in time or was answered with an error.
    async fn value_within(
        mut self,
        patience: Duration,
        gave_up: &str,
    ) -> anyhow::Result<SchemaValue> {
        self.answer_within(patience, gave_up)
            .await??
            .into_return_value()
            .ok_or_else(|| anyhow!("expected return value"))
    }
}

/// Recovery enumerates the running workers of the delivered shards, and only then activates each
/// one. When the shard is revoked in between, the activation is refused (`ShardingNotReady`: the
/// shard is no longer held), and that agent belongs to whoever holds the shard next. It has to be
/// skipped: failing the whole assignment for it would stop every other agent from being resumed,
/// and, at executor startup, fail the start.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn shard_assignment_recovery_skips_an_agent_whose_shard_is_revoked_mid_scan(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::shardmanager::{ShardEpochEntry, ShardId};
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        AssignShardsRequest, RevokeShardsRequest, assign_shards_response, revoke_shards_response,
    };
    use golem_worker_executor::storage::keyvalue::fault_injecting::{
        FaultInjectingKeyValueStorage, KeyValueStorageFaults,
    };

    let context = TestContext::new(last_unique_id);
    let faults = KeyValueStorageFaults::default();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_key_value_storage: Some(Arc::new({
                let faults = faults.clone();
                move |storage| Arc::new(FaultInjectingKeyValueStorage::new(storage, faults.clone()))
            })),
            ..TestExecutorOverrides::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Clocks", "recovery-revoked-mid-scan");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let owned_agent_id = worker_id.clone();

    // A long invocation keeps the worker Running, which is what puts it in the recovery index.
    executor
        .invoke_agent(&component, &agent_id, "sleep_for", data_value!(60.0f64))
        .await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(10))
        .await?;

    let shard = ShardId { value: 0 };
    let mut client = executor.client.clone();
    let revoked = client
        .revoke_shards(RevokeShardsRequest {
            shard_ids: vec![shard],
            revision: 1,
            incarnation_id: TEST_SHARD_MANAGER.to_string(),
            executor_count: 1,
        })
        .await?
        .into_inner();
    assert!(matches!(
        revoked.result,
        Some(revoke_shards_response::Result::Success(_))
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.worker_is_loaded(&owned_agent_id).await {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("worker remained loaded after its shard was revoked"))?;
    executor.retire_unloaded_worker(&owned_agent_id).await?;

    // Pause recovery at its first read, during enumeration, and revoke the shard again while it
    // waits: enumeration has already listed the agent, activation will find the shard gone.
    let gate = faults.pause_next("read_cached_agent_mode");
    let assigning = {
        let mut client = client.clone();
        tokio::spawn(
            async move {
                client
                    .assign_shards(AssignShardsRequest {
                        executor_count: 1,
                        shard_epochs: vec![ShardEpochEntry {
                            shard_id: Some(shard),
                            epoch: 0,
                        }],
                        number_of_shards: 1,
                        revision: 2,
                        incarnation_id: TEST_SHARD_MANAGER.to_string(),
                    })
                    .await
            }
            .in_current_span(),
        )
    };
    tokio::time::timeout(Duration::from_secs(10), gate.entered())
        .await
        .map_err(|_| anyhow!("recovery never reached its enumeration read"))?;
    let revoked = client
        .revoke_shards(RevokeShardsRequest {
            shard_ids: vec![shard],
            revision: 3,
            incarnation_id: TEST_SHARD_MANAGER.to_string(),
            executor_count: 1,
        })
        .await?
        .into_inner();
    assert!(matches!(
        revoked.result,
        Some(revoke_shards_response::Result::Success(_))
    ));
    gate.release();

    let assigned = tokio::time::timeout(Duration::from_secs(30), assigning)
        .await
        .map_err(|_| anyhow!("the assignment never answered"))???
        .into_inner();
    assert!(
        matches!(
            assigned.result,
            Some(assign_shards_response::Result::Success(_))
        ),
        "an agent whose shard left mid-recovery failed the whole assignment: {:?}",
        assigned.result
    );
    assert!(!executor.worker_is_loaded(&owned_agent_id).await);

    drop(client);
    drop(executor);
    Ok(())
}

// Sends an `increment` in `mode`, scheduled an hour ahead when `delayed`, that names the
// incarnation by `fingerprint` when one is given, and describes how it was answered.
async fn send_increment(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    worker_id: &OwnedAgentId,
    fingerprint: Option<AgentFingerprint>,
    mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode,
    delayed: bool,
) -> anyhow::Result<String> {
    let start = golem_api_grpc::proto::golem::worker::InvocationStart {
        target: Some(crate::agent::id_target(worker_id)),
        method_name: Some("increment".to_string()),
        input: Some(
            SchemaValue::Record { fields: vec![] }
                .try_into()
                .map_err(anyhow::Error::msg)?,
        ),
        mode: mode as i32,
        schedule_at: delayed.then(|| prost_types::Timestamp {
            seconds: jiff::Timestamp::now().as_second() + 3600,
            nanos: 0,
        }),
        idempotency_key: Some(IdempotencyKey::fresh().into()),
        component_owner_account_id: Some(component.account_id.into()),
        environment_id: Some(component.environment_id.into()),
        auth_ctx: Some(executor.auth_ctx().into()),
        freshness_disposition:
            golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist as i32,
        expected_callee_fingerprint: fingerprint.map(|fingerprint| fingerprint.0.into()),
        request_key: Some(golem_common::model::InvocationRequestKey::external(None, None).into()),
        caller: Some(callers::anonymous().into()),
        ..Default::default()
    };
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        executor.invoke_agent_session(start),
    )
    .await;
    let pinned = fingerprint.is_some();
    Ok(match result {
        Err(_) => format!("{mode:?} delayed={delayed} pinned={pinned}: timed out"),
        Ok(Ok(_)) => format!("{mode:?} delayed={delayed} pinned={pinned}: admitted"),
        Ok(Err(error)) => format!("{mode:?} delayed={delayed} pinned={pinned}: {error:#}"),
    })
}

// Sends an `increment` with the incarnation's expected fingerprint while a deletion of that
// incarnation is held before `stage`, and returns how each mode was answered.
async fn fingerprinted_calls_during_deletion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_counters: &PrecompiledComponent,
    stage: WorkerDeletionStage,
) -> anyhow::Result<Vec<String>> {
    use golem_api_grpc::proto::golem::worker::AgentInvocationMode as Mode;
    let mut report = Vec::new();
    for (mode, delayed) in [
        (Mode::Await, false),
        (Mode::Schedule, false),
        (Mode::Schedule, true),
    ] {
        let context = TestContext::new(last_unique_id);
        let executor = start(deps, &context).await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_counters)
            .store()
            .await?;
        let name = agent_key!("Counter", "fingerprinted-deleting");
        let worker_id = executor.start_agent(&component.id, name.clone()).await?;
        let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
        let owned = worker_id.clone();
        let hook = Arc::new(DeletionStageHook::new(owned.clone(), Some(stage), None));
        executor.set_worker_deletion_hook(hook.clone());
        let deleting = tokio::spawn({
            let executor = executor.clone();
            let worker_id = worker_id.clone();
            async move { executor.delete_worker(&worker_id).await }
        });
        hook.wait_until_gated().await;
        let answer = send_increment(
            &executor,
            &component,
            &worker_id,
            Some(fingerprint),
            mode,
            delayed,
        )
        .await?;
        report.push(format!("{stage:?} {answer}"));
        hook.release();
        let _ = tokio::time::timeout(Duration::from_secs(20), deleting).await;
        drop(executor);
    }
    Ok(report)
}

// A caller that names an incarnation by its fingerprint gets the deletion's refusal while a
// deletion of that incarnation runs, because the deletion can still fail and leave the agent in
// place, and not found once the deletion has removed its durable state.
#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn expected_fingerprint_of_a_deleting_incarnation_is_not_found_once_removed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let mut failures = Vec::new();
    for (stage, expected) in [
        (WorkerDeletionStage::ExecutionFenced, "VALIDATION"),
        (WorkerDeletionStage::StreamsCleaned, "VALIDATION"),
        (WorkerDeletionStage::DurableStateRemoved, "VALIDATION"),
        (WorkerDeletionStage::CacheRemoved, "NOT_FOUND"),
    ] {
        failures.extend(
            fingerprinted_calls_during_deletion(last_unique_id, deps, agent_counters, stage)
                .await?
                .into_iter()
                .filter(|line| !line.contains(expected)),
        );
    }
    assert!(failures.is_empty(), "{failures:#?}");
    Ok(())
}

// A deletion that fails after stopping the incarnation's runtime leaves the agent in place, with
// the stopped generation still resident. A caller gets the deletion's refusal, as reads do,
// whether or not it names that incarnation by its fingerprint, and the executor keeps serving:
// the retried deletion succeeds.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn expected_fingerprint_after_a_failed_deletion_gets_the_deletion_refusal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::worker::AgentInvocationMode as Mode;
    use golem_worker_executor::storage::keyvalue::KeyValueStorageError;
    use golem_worker_executor::storage::keyvalue::fault_injecting::{
        FaultInjectingKeyValueStorage, KeyValueStorageFaults,
    };

    let context = TestContext::new(last_unique_id);
    let faults = KeyValueStorageFaults::default();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_key_value_storage: Some(Arc::new({
                let faults = faults.clone();
                move |storage| Arc::new(FaultInjectingKeyValueStorage::new(storage, faults.clone()))
            })),
            ..TestExecutorOverrides::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let worker_id = executor
        .start_agent(
            &component.id,
            agent_key!("Counter", "fingerprinted-failed-delete"),
        )
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let owned = worker_id.clone();

    // Armed once the delete reaches the durable state, so the failure lands after the runtime
    // and its status actor stopped and before the oplog is deleted.
    let hook = Arc::new(DeletionStageHook::new(
        owned,
        Some(WorkerDeletionStage::DurableStateRemoved),
        None,
    ));
    executor.set_worker_deletion_hook(hook.clone());
    let deleting = tokio::spawn({
        let executor = executor.clone();
        let worker_id = worker_id.clone();
        async move { executor.delete_worker(&worker_id).await }
    });
    tokio::time::timeout(Duration::from_secs(10), hook.wait_until_gated()).await?;
    faults.fail(
        "remove",
        1,
        KeyValueStorageError::Other("injected: key-value storage unavailable".to_string()),
    );
    hook.release();
    assert!(
        tokio::time::timeout(Duration::from_secs(30), deleting)
            .await??
            .is_err(),
        "the injected failure has to fail the first delete"
    );
    assert!(
        executor
            .get_worker_metadata_opt(&worker_id)
            .await?
            .is_some()
    );

    let mut failures = Vec::new();
    for (mode, delayed, fingerprint) in [
        (Mode::Await, false, Some(fingerprint)),
        (Mode::Schedule, false, Some(fingerprint)),
        (Mode::Schedule, true, Some(fingerprint)),
        (Mode::Await, false, None),
        (Mode::Schedule, false, None),
        (Mode::Schedule, true, None),
    ] {
        let answer = send_increment(
            &executor,
            &component,
            &worker_id,
            fingerprint,
            mode,
            delayed,
        )
        .await?;
        // The deletion's refusal is a validation error, not the runtime error of a refused bind.
        if !(answer.contains("VALIDATION") && answer.contains("being deleted")) {
            failures.push(answer);
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");

    executor.delete_worker(&worker_id).await?;
    assert!(
        executor
            .get_worker_metadata_opt(&worker_id)
            .await?
            .is_none()
    );
    Ok(())
}

// A deletion that fails after stopping the incarnation's state actor leaves the stopped generation
// resident. The management calls, a create that waits for initialization, and the scheduler's wake
// of a delayed invocation resolve it and read its status before any deletion check. Each must get
// the deletion's refusal instead of panicking on the stopped actor, which aborts an executor built
// with panic = "abort". A cancel of a key that only the Bloom filter of the result index may contain
// is the one that reads the status. The executor keeps serving: the retried deletion succeeds.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn calls_after_a_failed_deletion_get_the_deletion_refusal_without_a_panic(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        ActivatePluginRequest, CreateWorkerRequest, InterruptWorkerRequest,
        activate_plugin_response, create_worker_response, interrupt_worker_response,
    };
    use golem_common::model::{
        OwnedInvocationId, ScheduleId, ScheduledAction, ShardAssignment, ShardId,
    };
    use golem_worker_executor::storage::keyvalue::KeyValueStorageError;
    use golem_worker_executor::storage::keyvalue::fault_injecting::{
        FaultInjectingKeyValueStorage, KeyValueStorageFaults,
    };
    use golem_worker_executor::storage::scheduler::{
        ClaimedScheduledAction, SchedulerStorage, SchedulerStorageError,
    };

    /// Claims nothing until armed, so a wake is delivered only to the generation the failed
    /// deletion left. Counts the claims that follow the claim of the wake of `target`: the
    /// scheduler processes what it claimed before it claims again. Records whether that wake was
    /// acknowledged, which only a delivery to a live generation does.
    #[derive(Debug)]
    struct WakeAfterArming {
        inner: Arc<dyn SchedulerStorage + Send + Sync>,
        target: std::sync::OnceLock<AgentId>,
        armed: AtomicBool,
        wakes: std::sync::Mutex<Vec<ScheduleId>>,
        wake_acked: AtomicBool,
        processed: tokio::sync::Semaphore,
    }

    #[async_trait]
    impl SchedulerStorage for WakeAfterArming {
        async fn reschedule(
            &self,
            id: &ScheduleId,
            owner: uuid::Uuid,
            due: jiff::Timestamp,
            now: jiff::Timestamp,
        ) -> Result<bool, SchedulerStorageError> {
            self.inner.reschedule(id, owner, due, now).await
        }

        async fn insert(
            &self,
            id: ScheduleId,
            due: jiff::Timestamp,
            shard: ShardId,
            action: &[u8],
        ) -> Result<(), SchedulerStorageError> {
            self.inner.insert(id, due, shard, action).await
        }

        async fn cancel(&self, id: &ScheduleId) -> Result<(), SchedulerStorageError> {
            self.inner.cancel(id).await
        }

        async fn get_action(
            &self,
            id: &ScheduleId,
        ) -> Result<Option<Vec<u8>>, SchedulerStorageError> {
            self.inner.get_action(id).await
        }

        async fn replace_action(
            &self,
            id: &ScheduleId,
            expected: &[u8],
            action: &[u8],
            due: jiff::Timestamp,
        ) -> Result<bool, SchedulerStorageError> {
            self.inner.replace_action(id, expected, action, due).await
        }

        async fn claim_due(
            &self,
            now: jiff::Timestamp,
            assignment: &ShardAssignment,
            limit: u32,
            ttl: Duration,
        ) -> Result<Vec<ClaimedScheduledAction>, SchedulerStorageError> {
            if !self.armed.load(Ordering::Acquire) {
                return Ok(Vec::new());
            }
            if !self.wakes.lock().unwrap().is_empty() {
                self.processed.add_permits(1);
            }
            let claimed = self.inner.claim_due(now, assignment, limit, ttl).await?;
            self.wakes
                .lock()
                .unwrap()
                .extend(claimed.iter().filter_map(|claimed| {
                    matches!(&claimed.action, ScheduledAction::WakeInvocation { owned_agent_id, .. }
                    if self.target.get() == Some(&owned_agent_id.agent_id))
                    .then_some(claimed.schedule_id)
                }));
            Ok(claimed)
        }

        async fn count_due(
            &self,
            now: jiff::Timestamp,
            assignment: &ShardAssignment,
        ) -> Result<u64, SchedulerStorageError> {
            self.inner.count_due(now, assignment).await
        }

        async fn extend_lease(
            &self,
            id: &ScheduleId,
            owner: uuid::Uuid,
            until: jiff::Timestamp,
            now: jiff::Timestamp,
        ) -> Result<bool, SchedulerStorageError> {
            self.inner.extend_lease(id, owner, until, now).await
        }

        async fn ack(
            &self,
            id: &ScheduleId,
            owner: uuid::Uuid,
            now: jiff::Timestamp,
        ) -> Result<bool, SchedulerStorageError> {
            if self.wakes.lock().unwrap().contains(id) {
                self.wake_acked.store(true, Ordering::Release);
            }
            self.inner.ack(id, owner, now).await
        }
    }

    let name = "failed-delete-management";
    crate::panic_watch::watch_panics_naming(name);
    let context = TestContext::new(last_unique_id);
    let faults = KeyValueStorageFaults::default();
    let scheduler = Arc::new(std::sync::OnceLock::<Arc<WakeAfterArming>>::new());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            // The oldest results leave the exact index and stay only in its Bloom filter.
            configure: Some(Arc::new(|config| {
                config.invocation_results.recent_capacity = 1;
                config.invocation_results.bloom_bits = 64;
            })),
            wrap_key_value_storage: Some(Arc::new({
                let faults = faults.clone();
                move |storage| Arc::new(FaultInjectingKeyValueStorage::new(storage, faults.clone()))
            })),
            wrap_scheduler_storage: Some(Arc::new({
                let scheduler = scheduler.clone();
                move |inner| {
                    scheduler
                        .get_or_init(|| {
                            Arc::new(WakeAfterArming {
                                inner,
                                target: std::sync::OnceLock::new(),
                                armed: AtomicBool::new(false),
                                wakes: std::sync::Mutex::new(Vec::new()),
                                wake_acked: AtomicBool::new(false),
                                processed: tokio::sync::Semaphore::new(0),
                            })
                        })
                        .clone()
                }
            })),
            ..TestExecutorOverrides::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("Counter", name);
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let mut oldest_key = None;
    for _ in 0..8 {
        let key = IdempotencyKey::fresh();
        executor
            .invoke_and_await_agent_with_key(
                &component,
                &agent_id,
                &key,
                "increment",
                data_value!(),
            )
            .await?;
        oldest_key.get_or_insert(key);
    }
    let oldest_invocation = OwnedInvocationId::external(
        worker_id.agent_id,
        fingerprint,
        "increment",
        executor.idempotency_scope(),
        oldest_key.as_ref(),
    )
    .id();

    // Due before the deletion fails, and woken only once the scheduler is armed after it.
    let scheduler = scheduler
        .get()
        .expect("the executor wraps its scheduler storage");
    scheduler.target.set(worker_id.agent_id).unwrap();
    executor
        .invoke_agent_session(golem_api_grpc::proto::golem::worker::InvocationStart {
            target: Some(crate::agent::id_target(&worker_id)),
            method_name: Some("increment".to_string()),
            input: Some(
                SchemaValue::Record { fields: vec![] }
                    .try_into()
                    .map_err(anyhow::Error::msg)?,
            ),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Schedule as i32,
            schedule_at: Some(prost_types::Timestamp {
                seconds: jiff::Timestamp::now().as_second() + 1,
                nanos: 0,
            }),
            idempotency_key: Some(IdempotencyKey::fresh().into()),
            component_owner_account_id: Some(component.account_id.into()),
            environment_id: Some(component.environment_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            request_key: Some(
                golem_common::model::InvocationRequestKey::external(None, None).into(),
            ),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        })
        .await?;

    let hook = Arc::new(DeletionStageHook::new(
        worker_id.clone(),
        Some(WorkerDeletionStage::DurableStateRemoved),
        None,
    ));
    executor.set_worker_deletion_hook(hook.clone());
    let deleting = tokio::spawn({
        let executor = executor.clone();
        let worker_id = worker_id.clone();
        async move { executor.delete_worker(&worker_id).await }
    });
    tokio::time::timeout(Duration::from_secs(10), hook.wait_until_gated()).await?;
    faults.fail(
        "remove",
        1,
        KeyValueStorageError::Other("injected: key-value storage unavailable".to_string()),
    );
    hook.release();
    assert!(
        tokio::time::timeout(Duration::from_secs(30), deleting)
            .await??
            .is_err(),
        "the injected failure has to fail the first delete"
    );

    // Called on the client, because the test DSL panics on a refused interrupt.
    let interrupt = |worker_id: AgentId| {
        let mut client = executor.client.clone();
        let request = InterruptWorkerRequest {
            agent_id: Some(worker_id.into()),
            recover_immediately: false,
            environment_id: Some(component.environment_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            caller: Some(callers::anonymous().into()),
            expected_fingerprint: None,
        };
        async move {
            let response = client.interrupt_worker(request).await?.into_inner();
            match response.result {
                Some(interrupt_worker_response::Result::Success(_)) => Ok(()),
                Some(interrupt_worker_response::Result::Failure(error)) => {
                    Err(anyhow!("{error:?}"))
                }
                None => Err(anyhow!("no result")),
            }
        }
    };
    let activate_plugin = |worker_id: AgentId| {
        let mut client = executor.client.clone();
        let request = ActivatePluginRequest {
            agent_id: Some(worker_id.into()),
            plugin_priority: 0,
            environment_id: Some(component.environment_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            caller: Some(callers::anonymous().into()),
            expected_fingerprint: None,
        };
        async move {
            let response = client.activate_plugin(request).await?.into_inner();
            match response.result {
                Some(activate_plugin_response::Result::Success(_)) => Ok(()),
                Some(activate_plugin_response::Result::Failure(error)) => Err(anyhow!("{error:?}")),
                None => Err(anyhow!("no result")),
            }
        }
    };
    let create = async {
        let response = executor
            .client
            .clone()
            .create_worker(CreateWorkerRequest {
                constructor: Some(crate::agent::proto_agent_key(&agent_id)?),
                component_id: Some(component.id.into()),
                component_owner_account_id: Some(component.account_id.into()),
                environment_id: Some(component.environment_id.into()),
                ignore_already_existing: true,
                auth_ctx: Some(executor.auth_ctx().into()),
                caller: Some(callers::anonymous().into()),
                ..Default::default()
            })
            .await?
            .into_inner();
        match response.result {
            Some(create_worker_response::Result::Success(_)) => Ok(()),
            Some(create_worker_response::Result::Failure(error)) => Err(anyhow!("{error:?}")),
            None => Err(anyhow!("no result")),
        }
    };
    let answers = [
        ("create", format!("{:?}", create.await)),
        (
            "interrupt",
            format!("{:?}", interrupt(worker_id.agent_id).await),
        ),
        (
            "resume",
            format!("{:?}", executor.resume(&worker_id, false).await),
        ),
        (
            "update",
            format!(
                "{:?}",
                executor
                    .auto_update_worker(&worker_id, component.revision, false)
                    .await
            ),
        ),
        (
            "activate plugin",
            format!("{:?}", activate_plugin(worker_id.agent_id).await),
        ),
        (
            "cancel",
            format!(
                "{:?}",
                executor
                    .cancel_invocation(&worker_id, &oldest_invocation)
                    .await
            ),
        ),
    ];
    let failures: Vec<_> = answers
        .iter()
        .filter(|(operation, answer)| {
            let refusal = if *operation == "cancel" {
                "Cannot cancel invocation on a deleting worker"
            } else {
                "being deleted"
            };
            !answer.starts_with("Err(") || !answer.contains(refusal)
        })
        .collect();
    assert!(failures.is_empty(), "{failures:#?}");

    scheduler.armed.store(true, Ordering::Release);
    let woken = tokio::time::timeout(Duration::from_secs(30), scheduler.processed.acquire()).await;
    let panics = crate::panic_watch::panics_naming(name);
    assert!(panics.is_empty(), "{panics:#?}");
    woken
        .map_err(|_| anyhow!("the scheduler did not process the wake of the agent"))?
        .unwrap()
        .forget();
    assert!(
        !scheduler.wake_acked.load(Ordering::Acquire),
        "the wake must reach the generation the failed deletion left, which refuses it"
    );

    executor.delete_worker(&worker_id).await?;
    assert!(
        executor
            .get_worker_metadata_opt(&worker_id)
            .await?
            .is_none()
    );

    // A deletion that fails before it stops the state actor gets the same refusal.
    let early_worker_id = executor
        .start_agent(
            &component.id,
            agent_key!("Counter", "failed-delete-management-early"),
        )
        .await?;
    executor.set_worker_deletion_hook(Arc::new(DeletionStageHook::new(
        early_worker_id.clone(),
        None,
        Some(WorkerDeletionStage::StreamsCleaned),
    )));
    assert!(
        executor.delete_worker(&early_worker_id).await.is_err(),
        "the injected failure has to fail the first delete"
    );
    let answers = [
        (
            "interrupt",
            format!("{:?}", interrupt(early_worker_id.agent_id).await),
        ),
        (
            "resume",
            format!("{:?}", executor.resume(&early_worker_id, false).await),
        ),
        (
            "update",
            format!(
                "{:?}",
                executor
                    .auto_update_worker(&early_worker_id, component.revision, false)
                    .await
            ),
        ),
        (
            "activate plugin",
            format!("{:?}", activate_plugin(early_worker_id.agent_id).await),
        ),
    ];
    let failures: Vec<_> = answers
        .iter()
        .filter(|(_, answer)| !answer.contains("being deleted"))
        .collect();
    assert!(failures.is_empty(), "{failures:#?}");
    executor.delete_worker(&early_worker_id).await?;
    assert!(
        executor
            .get_worker_metadata_opt(&early_worker_id)
            .await?
            .is_none()
    );
    let panics = crate::panic_watch::panics_naming(name);
    assert!(panics.is_empty(), "{panics:#?}");
    Ok(())
}

// A wallet read holds the worker without a task-scope bind. Once the invocation loop has taken
// the read off the queue it answers it, and a deletion that stops the state actor before the
// caller reads the status gets the deletion's refusal rather than a panic.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn wallet_read_answered_before_a_deletion_gets_the_deletion_refusal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let name = "wallet-read-before-delete";
    crate::panic_watch::watch_panics_naming(name);
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("Counter", name);
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;
    let worker = executor
        .active_agents()
        .try_get(&worker_id)
        .await
        .expect("the agent is resident");

    let mut wallet = Box::pin(worker.get_wallet_cards());
    assert!(futures::poll!(&mut wallet).is_pending());
    // Taken off the queue, so the loop answers it before any stop does.
    tokio::time::timeout(Duration::from_secs(10), async {
        while worker.queued_command_count_for_test().await > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    executor.delete_worker(&worker_id).await?;

    let wallet = wallet.await;
    let panics = crate::panic_watch::panics_naming(name);
    assert!(panics.is_empty(), "{panics:#?}");
    let error = wallet.expect_err("the deletion stopped the state actor before the status read");
    assert!(error.to_string().contains("being deleted"), "{error}");
    Ok(())
}

// An external-tool lookup that names an incarnation is answered by the existing-only guard for
// that incarnation: the matching incarnation is looked up, another one is not found, and one whose
// deletion is running gets the deletion's refusal, for a lookup and for a call, rather than an
// answer from the deleting generation. A virtual receipt can be looked up without a fingerprint,
// but that lookup never creates an owner. A fresh owner cannot be named by a fingerprint.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn expected_fingerprint_external_tool_lookup_is_guarded(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let worker_id = executor
        .start_agent(&component.id, agent_key!("Counter", "tool-lookup"))
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let lookup =
        |fingerprint: AgentFingerprint| golem_api_grpc::proto::golem::worker::InvocationStart {
            target: Some(crate::agent::id_target(&worker_id)),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Lookup as i32,
            idempotency_key: Some(IdempotencyKey::fresh().into()),
            component_owner_account_id: Some(component.account_id.into()),
            environment_id: Some(component.environment_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            expected_callee_fingerprint: Some(fingerprint.0.into()),
            external_tool: Some(
                golem_api_grpc::proto::golem::worker::ExternalToolInvocation {
                    tool_name: "tool".into(),
                    command_path: vec!["run".into()],
                    fresh_owner: false,
                    ..Default::default()
                },
            ),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        };
    let answer = |result: anyhow::Result<_>| match result {
        Ok(_) => "admitted".to_string(),
        Err(error) => format!("{error:#}"),
    };

    let matching = answer(executor.invoke_agent_session(lookup(fingerprint)).await);
    assert_eq!(matching, "admitted");
    let stale = answer(
        executor
            .invoke_agent_session(lookup(AgentFingerprint::new()))
            .await,
    );
    assert!(stale.contains("NOT_FOUND"), "{stale}");
    // A fresh owner is created for the call, so a fingerprint cannot name it in any mode.
    for mode in [
        golem_api_grpc::proto::golem::worker::AgentInvocationMode::Lookup,
        golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await,
    ] {
        let mut fresh = lookup(fingerprint);
        fresh.mode = mode as i32;
        fresh.component_id = Some(component.id.into());
        if let Some(tool) = fresh.external_tool.as_mut() {
            tool.fresh_owner = true;
        }
        let fresh = answer(executor.invoke_agent_session(fresh).await);
        assert!(
            fresh.contains("VALIDATION")
                && fresh.contains(
                    "a fresh external tool owner cannot have an expected agent fingerprint",
                ),
            "{mode:?}: {fresh}"
        );
    }
    let mut unnamed = lookup(fingerprint);
    unnamed.expected_callee_fingerprint = None;
    let unnamed = answer(executor.invoke_agent_session(unnamed).await);
    assert!(
        unnamed.contains("VALIDATION")
            && unnamed.contains("requires its expected agent fingerprint"),
        "{unnamed}"
    );

    let virtual_owner = OwnedAgentId::new(
        context.default_environment_id,
        &AgentId::external_tool_owner(
            context.default_environment_id,
            component.id,
            &IdempotencyKey::fresh(),
        ),
    );
    assert!(
        executor
            .get_worker_metadata_opt(&virtual_owner)
            .await?
            .is_none()
    );
    let mut virtual_lookup = lookup(fingerprint);
    virtual_lookup.target = Some(crate::agent::id_target(&virtual_owner));
    virtual_lookup.expected_callee_fingerprint = None;
    for _ in 0..2 {
        let result = executor
            .invoke_agent_session(virtual_lookup.clone())
            .await?;
        assert_eq!(
            result.status,
            Some(golem_api_grpc::proto::golem::worker::InvocationStatus::Unknown as i32)
        );
        assert!(
            executor
                .get_worker_metadata_opt(&virtual_owner)
                .await?
                .is_none()
        );
    }
    virtual_lookup.mode = golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32;
    let virtual_call = answer(executor.invoke_agent_session(virtual_lookup).await);
    assert!(
        virtual_call.contains("VALIDATION")
            && virtual_call.contains("existing tool target must be a real agent"),
        "{virtual_call}"
    );
    assert!(
        executor
            .get_worker_metadata_opt(&virtual_owner)
            .await?
            .is_none()
    );

    let owned = worker_id.clone();
    let hook = Arc::new(DeletionStageHook::new(
        owned,
        Some(WorkerDeletionStage::ExecutionFenced),
        None,
    ));
    executor.set_worker_deletion_hook(hook.clone());
    let deleting = tokio::spawn({
        let executor = executor.clone();
        let worker_id = worker_id.clone();
        async move { executor.delete_worker(&worker_id).await }
    });
    hook.wait_until_gated().await;
    let during_deletion = answer(
        tokio::time::timeout(
            Duration::from_secs(10),
            executor.invoke_agent_session(lookup(fingerprint)),
        )
        .await?,
    );
    // A call, not only a lookup, is refused before it is resolved against the deleting generation.
    let mut call = lookup(fingerprint);
    call.mode = golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32;
    call.request_key = Some(golem_common::model::InvocationRequestKey::external(None, None).into());
    if let Some(tool) = call.external_tool.as_mut() {
        tool.input = Some(
            golem_common::schema::TypedSchemaValue::new(
                golem_common::schema::SchemaGraph::anonymous(
                    golem_common::schema::SchemaType::record(vec![]),
                ),
                SchemaValue::Record { fields: vec![] },
            )
            .try_into()
            .map_err(anyhow::Error::msg)?,
        );
    }
    let call_during_deletion = answer(
        tokio::time::timeout(Duration::from_secs(10), executor.invoke_agent_session(call)).await?,
    );
    hook.release();
    let _ = tokio::time::timeout(Duration::from_secs(20), deleting).await;
    assert!(
        during_deletion.contains("VALIDATION") && during_deletion.contains("being deleted"),
        "{during_deletion}"
    );
    assert!(
        call_during_deletion.contains("VALIDATION")
            && call_during_deletion.contains("being deleted"),
        "{call_during_deletion}"
    );
    drop(executor);
    Ok(())
}

/// A duplicate request is compared with the accepted one by reading the request entry that the
/// status or the result index points at. It must not search the oplog for it, so the reads of a
/// duplicate check do not grow with the body of the invocation: while it runs, after it
/// completed and left the in-memory result index, and after a restart.
#[test]
#[timeout("4m")]
async fn duplicate_request_checks_do_not_read_more_for_longer_invocations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            // A suspension while the invocation waits would replay it, which reads the oplog.
            config.suspend.wait_suspend_grace = Duration::from_secs(300);
            // Every entry of the running body is committed, so the test sees it grow.
            config.oplog.max_operations_before_commit = 1;
            // Completed results leave the exact in-memory index after a few more results and
            // are found through the persisted index instead.
            config.invocation_results.recent_capacity = 1;
            config.invocation_results.bloom_bits = 64;
            config.invocation_results.hydrated_cache_capacity = 0;
            // A search of the oplog would read it in many small chunks.
            config.invocation_results.physical_index_catch_up_chunk_size = 16;
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let request = |calls: u64, promise_id: &SchemaValue| {
        crate::raw_params(vec![SchemaValue::U64(calls), promise_id.clone()])
    };

    let mut agents = Vec::new();
    let mut reads = Vec::new();
    for calls in [5u64, 400] {
        let agent_id = agent_key!("GolemHostApi", format!("duplicate-reads-{calls}"));
        let worker_id = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;
        let promise_id = executor
            .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
            .await?
            .into_return_value()
            .expect("create_promise must return an id");
        let key = IdempotencyKey::fresh();
        let started = executor.oplog_max_index(&worker_id).await?;
        executor
            .invoke_agent_with_key(
                &component,
                &agent_id,
                &key,
                "local_calls_then_await_promise",
                request(calls, &promise_id),
            )
            .await?;
        tokio::time::timeout(Duration::from_secs(30), async {
            while executor.oplog_max_index(&worker_id).await?.as_u64() < started.as_u64() + calls {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;

        let before = executor.oplog_entries_read(&worker_id.agent_id);
        executor
            .invoke_agent_with_key(
                &component,
                &agent_id,
                &key,
                "local_calls_then_await_promise",
                request(calls, &promise_id),
            )
            .await?;
        let running = executor.oplog_entries_read(&worker_id.agent_id) - before;
        let conflict = executor
            .invoke_agent_with_key(
                &component,
                &agent_id,
                &key,
                "local_calls_then_await_promise",
                request(calls + 1, &promise_id),
            )
            .await
            .expect_err("a changed request must conflict while the invocation runs");
        assert!(
            conflict.to_string().contains("IdempotencyConflict"),
            "{conflict}"
        );

        executor
            .complete_promise(
                &executor.context.default_environment_id,
                &promise_id_from_value(&promise_id),
                vec![5],
            )
            .await?;
        let result = executor
            .invoke_and_await_agent_with_key(
                &component,
                &agent_id,
                &key,
                "local_calls_then_await_promise",
                request(calls, &promise_id),
            )
            .await?;
        assert_eq!(result.into_typed::<Vec<u8>>()?, vec![5]);
        // Later results move this one out of the exact in-memory index.
        for _ in 0..3 {
            executor
                .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
                .await?;
        }
        let completed = measured_duplicate_reads(
            &executor,
            &component,
            (&agent_id, &worker_id.agent_id),
            &key,
            calls,
            &promise_id,
        )
        .await?;
        reads.push((running, completed));
        agents.push((agent_id, worker_id, key, calls, promise_id));
    }
    assert_eq!(reads[0], reads[1], "running and completed duplicate reads");

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let mut restarted = Vec::new();
    for (agent_id, worker_id, key, calls, promise_id) in &agents {
        restarted.push(
            measured_duplicate_reads(
                &executor,
                &component,
                (agent_id, &worker_id.agent_id),
                key,
                *calls,
                promise_id,
            )
            .await?,
        );
    }
    assert_eq!(
        restarted[0], restarted[1],
        "duplicate reads after a restart"
    );
    Ok(())
}

/// The oplog entries one duplicate of a completed invocation reads. A first duplicate loads the
/// agent and may fold the oplog into the persisted result index; only the second is measured. A
/// changed request must still conflict.
async fn measured_duplicate_reads(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    (agent_id, worker_id): (
        &golem_common::model::agent::ParsedAgentKey,
        &golem_common::model::AgentId,
    ),
    key: &IdempotencyKey,
    calls: u64,
    promise_id: &SchemaValue,
) -> anyhow::Result<u64> {
    let duplicate = async |calls: u64| {
        executor
            .invoke_and_await_agent_with_key(
                component,
                agent_id,
                key,
                "local_calls_then_await_promise",
                crate::raw_params(vec![SchemaValue::U64(calls), promise_id.clone()]),
            )
            .await
    };
    duplicate(calls).await?;
    let before = executor.oplog_entries_read(worker_id);
    assert_eq!(duplicate(calls).await?.into_typed::<Vec<u8>>()?, vec![5]);
    let reads = executor.oplog_entries_read(worker_id) - before;
    let conflict = duplicate(calls + 1)
        .await
        .expect_err("a changed request must conflict after the invocation completed");
    assert!(
        conflict.to_string().contains("IdempotencyConflict"),
        "{conflict}"
    );
    Ok(reads)
}

// A wallet read that the invocation loop answered before the executor shut down finds the status
// actor stopped. It answers with the routing miss, which the worker service retries on the
// agent's next owner, rather than with an error it would pass to the user.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn wallet_read_answered_before_an_executor_shutdown_is_retried_elsewhere(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let name = "wallet-read-before-shutdown";
    crate::panic_watch::watch_panics_naming(name);
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("Counter", name);
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;
    let worker = executor
        .active_agents()
        .try_get(&worker_id)
        .await
        .expect("the agent is resident");
    let mut wallet = Box::pin(worker.get_wallet_cards());
    assert!(futures::poll!(&mut wallet).is_pending());
    tokio::time::timeout(Duration::from_secs(10), async {
        while worker.queued_command_count_for_test().await > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    executor.shutdown_and_wait_for_invocation_loops().await?;
    let wallet = wallet.await;
    let panics = crate::panic_watch::panics_naming(name);
    assert!(panics.is_empty(), "{panics:#?}");
    assert!(
        matches!(wallet, Err(WorkerExecutorError::ShardingNotReady)),
        "{wallet:?}"
    );
    Ok(())
}

#[cfg(unix)]
mod unix;

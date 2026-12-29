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

use crate::clients::registry_subscription::{
    RegistrySubscriptionRequests, RegistrySubscriptionResponses, run_registry_subscription,
};
use crate::custom_api::CompiledRoutes;
use crate::grpc::client::{GrpcClient, GrpcClientConfig};
use crate::mcp::CompiledMcp;
use crate::model::agent_secret::AgentSecret;
use crate::model::auth::AuthCtx;
use crate::model::auth::audit::{AuditRecord, AuditSink, AuditSinkError};
use crate::model::auth::tool_invocation::{ImportedToolInvocation, ToolTypeIdAllocation};
use crate::model::component::Component;
use crate::model::environment::EnvironmentState;
use crate::model::mcp_import::McpImportObservation;
use crate::model::registry_lease::{
    RegistryFreshness, RegistrySubscriptionRequest, RegistrySubscriptionResponse,
};
use crate::model::{AccountResourceLimits, ResourceLimits};
use async_trait::async_trait;
use golem_api_grpc::proto::golem::registry::ResourceUsageUpdate as GrpcResourceUsageUpdate;
use golem_api_grpc::proto::golem::registry::v1::registry_service_client::RegistryServiceClient;
use golem_api_grpc::proto::golem::registry::v1::{
    AuthenticateTokenRequest, AuthorizeEnvironmentRequest, BatchGetCardsRequest,
    BatchGetExistingCardsRequest, BatchUpdateResourceUsageRequest, CreateRuntimeCardRequest,
    DownloadComponentRequest, GetActiveMcpForDomainRequest, GetActiveRoutesForDomainRequest,
    GetAgentSecretRevisionRequest, GetAgentTypeRequest, GetAllAgentTypesRequest,
    GetAllDeployedComponentRevisionsRequest, GetComponentMetadataRequest,
    GetCurrentEnvironmentStateRequest, GetDeployedAgentTypeRequest,
    GetDeployedComponentMetadataRequest, GetMcpRuntimeCredentialRequest,
    GetResourceDefinitionByIdRequest, GetResourceDefinitionByNameRequest, GetResourceLimitsRequest,
    GetToolDeploymentStateAtRevisionRequest, GetToolDeploymentStateRequest,
    ReportMcpResourceUnauthorizedRequest, ResolveAgentTypeByNamesRequest, ResolveComponentRequest,
    ResolveMcpImportRequest, ResolveTypeIdRequest, RevokeCardRequest, RuntimeCardData,
    UpdateWorkerConnectionLimitRequest, authenticate_token_response,
    authorize_environment_response, batch_get_cards_response, batch_get_existing_cards_response,
    batch_update_resource_usage_response, create_runtime_card_response,
    download_component_response, get_active_mcp_for_domain_response,
    get_active_routes_for_domain_response, get_agent_secret_revision_response,
    get_agent_type_response, get_all_agent_types_response,
    get_all_deployed_component_revisions_response, get_component_metadata_response,
    get_current_environment_state_response, get_deployed_agent_type_response,
    get_deployed_component_metadata_response, get_mcp_runtime_credential_response,
    get_resource_definition_by_id_response, get_resource_definition_by_name_response,
    get_resource_limits_response, get_tool_deployment_state_response, mcp_runtime_credential,
    report_mcp_resource_unauthorized_response, resolve_agent_type_by_names_response,
    resolve_component_response, resolve_mcp_import_response, resolve_type_id_response,
    revoke_card_response, update_worker_connection_limit_response,
};
use golem_api_grpc::proto::golem::registry::v1::{
    GetEnvironmentOwnerRequest, get_environment_owner_response,
};
use golem_api_grpc::proto::golem::registry::v1::{
    GetGolemIssuerRequest, ResolveAgentTypeNameRequest, ResolveToolTypeIdRequest,
    get_golem_issuer_response, resolve_agent_type_name_response, resolve_tool_type_id_response,
};
use golem_api_grpc::proto::golem::registry::v1::{RecordAuditRequest, record_audit_response};
use golem_common::model::AgentId;
use golem_common::model::account::AccountId;
use golem_common::model::agent::{
    AgentTypeName, RegisteredAgentType, RegisteredAgentTypeImplementer, RegistryInvalidationEvent,
    ResolvedAgentType,
};
use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretOwner, AgentSecretReadMode, AgentSecretRevisionSelector,
    CanonicalAgentSecretPath,
};
use golem_common::model::application::{ApplicationId, ApplicationName};
use golem_common::model::auth::TokenSecret;
use golem_common::model::card::{CardId, CardManagedByRuntimeDerived, StoredCard};
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::deployment::{CurrentDeploymentRevision, DeploymentRevision};
use golem_common::model::domain_registration::Domain;
use golem_common::model::environment::{EnvironmentId, EnvironmentIdentity, EnvironmentName};
use golem_common::model::golem_issuer::GolemIssuer;
use golem_common::model::mcp_import::{McpImportCredential, McpImportSource};
use golem_common::model::quota::{ResourceDefinition, ResourceDefinitionId, ResourceName};
use golem_common::model::tool::{ToolDeploymentState, ToolName};
use golem_common::model::type_id::{TypeId, TypeIdKind};
use golem_common::{IntoAnyhow, SafeDisplay, grpc_uri};
use golem_service_support::config::{ConfigExample, HasConfigExamples};
use http::Uri;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt::Write;
use std::fmt::{Debug, Formatter};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tonic::codec::CompressionEncoding;
use tonic::transport::Channel;
use tonic_tracing_opentelemetry::middleware::client::OtelGrpcService;

/// Applies registry changes to one subscriber's caches. The subscription loop calls one method
/// at a time and counts an event as applied only after `on_event` returns `Ok`.
#[async_trait]
pub trait RegistryInvalidationHandler: Send + Sync {
    /// Applies one event. An event that the subscriber does not cache is a successful no-op.
    async fn on_event(&self, event: RegistryInvalidationEvent) -> anyhow::Result<()>;

    /// Clears every cache that depends on registry state. Afterwards the subscriber counts every
    /// event up to `through_event_id` as applied.
    async fn on_reload(&self, through_event_id: u64) -> anyhow::Result<()>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResourceUsageMetering {
    pub compute: bool,
    pub memory: bool,
    pub filesystem: bool,
}

impl ResourceUsageMetering {
    pub const fn any_enabled(self) -> bool {
        self.compute || self.memory || self.filesystem
    }

    pub const fn all_enabled() -> Self {
        Self {
            compute: true,
            memory: true,
            filesystem: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResourceUsageUpdate {
    pub period: golem_common::model::account_usage::AccountUsagePeriod,
    pub monthly_usage_mode_revision: u64,
    pub monthly_policy_revision: u64,
    pub memory_byte_nanoseconds_remainder: u64,
    pub durable_storage_byte_nanoseconds_remainder: u64,
    pub ephemeral_storage_byte_nanoseconds_remainder: u64,
    pub fuel_delta: i64,
    pub http_call_count_delta: u64,
    pub rpc_call_count_delta: u64,
    pub durable_storage_byte_seconds_delta: i64,
    pub ephemeral_storage_byte_seconds_delta: i64,
    pub memory_gb_seconds_delta: i64,
    pub blob_storage_bytes_delta: i64,
    pub metering: ResourceUsageMetering,
}

#[derive(Clone)]
pub struct McpRuntimeCredential {
    pub credential: Option<McpImportCredential>,
    pub oauth_grant_generation: Option<uuid::Uuid>,
}

/// What a type ID in an environment names.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedTypeId {
    pub kind: TypeIdKind,
    /// The agent type or tool name. A name never changes its type ID.
    pub name: String,
    /// The component that implements the agent type in the current deployment. `None`
    /// when the type is not deployed, and always `None` for a tool.
    pub implemented_by: Option<RegisteredAgentTypeImplementer>,
}

impl TryFrom<golem_api_grpc::proto::golem::registry::v1::ResolvedTypeId> for ResolvedTypeId {
    type Error = RegistryServiceError;

    fn try_from(
        resolved: golem_api_grpc::proto::golem::registry::v1::ResolvedTypeId,
    ) -> Result<Self, Self::Error> {
        let kind = resolved.kind().try_into()?;
        let implemented_by = resolved
            .implemented_by
            .map(RegisteredAgentTypeImplementer::try_from)
            .transpose()?;
        if kind == TypeIdKind::Tool && implemented_by.is_some() {
            return Err(RegistryServiceError::internal_client_error(
                "a tool type ID has no implementing component",
            ));
        }
        Ok(Self {
            kind,
            name: resolved.name,
            implemented_by,
        })
    }
}

impl Debug for McpRuntimeCredential {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("McpRuntimeCredential { ..redacted.. }")
    }
}

#[async_trait]
// mirrors golem-api-grpc/proto/golem/registry/v1/registry_service.proto
pub trait RegistryService: Send + Sync {
    // auth api
    async fn authenticate_token(
        &self,
        token: &TokenSecret,
    ) -> Result<AuthCtx, RegistryServiceError>;

    // installation api

    /// The Golem issuer of the installation, which the registry keeps in its database.
    async fn get_golem_issuer(&self) -> Result<GolemIssuer, RegistryServiceError> {
        Err(RegistryServiceError::internal_client_error(
            "get_golem_issuer is not supported by this registry service",
        ))
    }

    // limits api
    async fn get_resource_limits(
        &self,
        account_id: AccountId,
        metering: ResourceUsageMetering,
    ) -> Result<ResourceLimits, RegistryServiceError>;

    async fn update_worker_connection_limit(
        &self,
        account_id: AccountId,
        agent_id: &AgentId,
        added: bool,
    ) -> Result<(), RegistryServiceError>;

    // will be a noop if the account no longer exists
    // will return all current limits of updated accounts
    async fn batch_update_resource_usage(
        &self,
        updates: HashMap<AccountId, ResourceUsageUpdate>,
    ) -> Result<AccountResourceLimits, RegistryServiceError>;

    async fn batch_get_existing_cards(
        &self,
        card_ids: Vec<CardId>,
    ) -> Result<Vec<CardId>, RegistryServiceError> {
        Ok(card_ids)
    }

    async fn batch_get_cards(
        &self,
        _card_ids: Vec<CardId>,
    ) -> Result<Vec<StoredCard>, RegistryServiceError> {
        Ok(Vec::new())
    }

    async fn create_runtime_card(
        &self,
        _card: StoredCard,
        _provenance: CardManagedByRuntimeDerived,
    ) -> Result<StoredCard, RegistryServiceError> {
        Err(RegistryServiceError::internal_client_error(
            "create_runtime_card is not supported by this registry service",
        ))
    }

    async fn revoke_card(&self, _card_id: CardId) -> Result<Vec<CardId>, RegistryServiceError> {
        Err(RegistryServiceError::internal_client_error(
            "revoke_card is not supported by this registry service",
        ))
    }

    // components api
    // will return the component even if it is deleted
    async fn download_component(
        &self,
        component_id: ComponentId,
        component_revision: ComponentRevision,
    ) -> Result<Vec<u8>, RegistryServiceError>;

    // will also return metadata for deleted components
    async fn get_component_metadata(
        &self,
        component_id: ComponentId,
        component_revision: ComponentRevision,
    ) -> Result<Component, RegistryServiceError>;

    // will only return non-deleted components
    async fn get_deployed_component_metadata(
        &self,
        component_id: ComponentId,
    ) -> Result<Component, RegistryServiceError>;

    // will only return non-deleted components
    async fn get_all_deployed_component_revisions(
        &self,
        component_id: ComponentId,
    ) -> Result<Vec<Component>, RegistryServiceError>;

    // will only return non-deleted components
    async fn resolve_component(
        &self,
        resolving_account_id: AccountId,
        resolving_application_id: ApplicationId,
        resolving_environment_id: EnvironmentId,
        component_slug: &str,
    ) -> Result<Component, RegistryServiceError>;

    // agent types api
    async fn get_all_agent_types(
        &self,
        environment_id: EnvironmentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
    ) -> Result<Vec<RegisteredAgentType>, RegistryServiceError>;

    async fn get_agent_type(
        &self,
        environment_id: EnvironmentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
        name: &AgentTypeName,
    ) -> Result<RegisteredAgentType, RegistryServiceError>;

    async fn get_tool_deployment_state(
        &self,
        _environment_id: EnvironmentId,
        _component_id: ComponentId,
        _component_revision: ComponentRevision,
    ) -> Result<Option<ToolDeploymentState>, RegistryServiceError> {
        Err(RegistryServiceError::internal_client_error(
            "get_tool_deployment_state is not supported by this registry service",
        ))
    }

    async fn get_tool_deployment_state_at_revision(
        &self,
        _environment_id: EnvironmentId,
        _deployment_revision: DeploymentRevision,
    ) -> Result<Option<ToolDeploymentState>, RegistryServiceError> {
        Err(RegistryServiceError::internal_client_error(
            "get_tool_deployment_state_at_revision is not supported by this registry service",
        ))
    }

    async fn get_mcp_runtime_credential(
        &self,
        source: &McpImportSource,
        auth_ctx: &AuthCtx,
    ) -> Result<McpRuntimeCredential, RegistryServiceError>;

    async fn report_mcp_resource_unauthorized(
        &self,
        source: &McpImportSource,
        auth_ctx: &AuthCtx,
        oauth_grant_generation: Option<uuid::Uuid>,
    ) -> Result<(), RegistryServiceError>;

    async fn resolve_mcp_import(
        &self,
        source: &McpImportSource,
        auth_ctx: &AuthCtx,
        refresh: bool,
    ) -> Result<McpImportObservation, RegistryServiceError>;

    async fn resolve_agent_type_by_names(
        &self,
        app_name: &ApplicationName,
        environment_name: &EnvironmentName,
        agent_type_name: &AgentTypeName,
        deployment_revision: Option<DeploymentRevision>,
        owner_account_email: Option<&str>,
        auth_ctx: &AuthCtx,
    ) -> Result<ResolvedAgentType, RegistryServiceError>;

    async fn authorize_environment(
        &self,
        _environment_id: EnvironmentId,
        _auth_ctx: &AuthCtx,
    ) -> Result<(), RegistryServiceError> {
        Err(RegistryServiceError::internal_client_error(
            "authorize_environment is not supported by this registry service",
        ))
    }

    /// Resolves the type ID in an agent ID's tag. `None` when the environment never
    /// assigned it. Also resolves types that are no longer deployed.
    async fn resolve_type_id(
        &self,
        _environment_id: EnvironmentId,
        _type_id: TypeId,
    ) -> Result<Option<ResolvedTypeId>, RegistryServiceError> {
        Err(RegistryServiceError::internal_client_error(
            "resolve_type_id is not supported by this registry service",
        ))
    }

    /// Resolves the retained ID of a tool name, including removed tools.
    async fn resolve_tool_type_id(
        &self,
        _environment_id: EnvironmentId,
        _tool_name: &ToolName,
    ) -> Result<Option<TypeId>, RegistryServiceError> {
        Err(RegistryServiceError::internal_client_error(
            "resolve_tool_type_id is not supported by this registry service",
        ))
    }

    /// Allocates only the selected fresh command after its exact-owner admission check.
    async fn allocate_imported_tool_type_id(
        &self,
        _invocation: &ImportedToolInvocation,
        _auth: &AuthCtx,
    ) -> Result<ToolTypeIdAllocation, RegistryServiceError> {
        Err(RegistryServiceError::internal_client_error(
            "allocate_imported_tool_type_id is not supported by this registry service",
        ))
    }

    /// Resolves a retained agent type name on every historical implementing component.
    async fn resolve_agent_type_name(
        &self,
        _environment_id: EnvironmentId,
        _name: &AgentTypeName,
    ) -> Result<Vec<RegisteredAgentType>, RegistryServiceError> {
        Err(RegistryServiceError::internal_client_error(
            "resolve_agent_type_name is not supported by this registry service",
        ))
    }

    /// Resolves an agent type of the environment's current deployment by name. `None` when
    /// the current deployment has no agent type of that name.
    async fn get_deployed_agent_type(
        &self,
        _environment_id: EnvironmentId,
        _agent_type_name: &AgentTypeName,
    ) -> Result<Option<RegisteredAgentType>, RegistryServiceError> {
        Err(RegistryServiceError::internal_client_error(
            "get_deployed_agent_type is not supported by this registry service",
        ))
    }

    async fn get_active_routes_for_domain(
        &self,
        domain: &Domain,
    ) -> Result<CompiledRoutes, RegistryServiceError>;

    async fn get_active_compiled_mcps_for_domain(
        &self,
        domain: &Domain,
    ) -> Result<CompiledMcp, RegistryServiceError>;

    async fn get_current_environment_state(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<EnvironmentState, RegistryServiceError>;

    /// Uncached ownership metadata for subsequent resource-scoped authorization.
    /// A rename may race the authorization, as with other metadata-based permission targets.
    async fn get_environment_owner(
        &self,
        _environment_id: EnvironmentId,
    ) -> Result<EnvironmentIdentity, RegistryServiceError> {
        Err(RegistryServiceError::internal_client_error(
            "get_environment_owner is not supported by this registry service",
        ))
    }

    async fn get_agent_secret_revision(
        &self,
        _environment_id: EnvironmentId,
        _owner: AgentSecretOwner,
        _agent_secret_id: AgentSecretId,
        _path: CanonicalAgentSecretPath,
        _selector: AgentSecretRevisionSelector,
        _mode: AgentSecretReadMode,
    ) -> Result<Option<AgentSecret>, RegistryServiceError> {
        Err(RegistryServiceError::internal_client_error(
            "get_agent_secret_revision is not supported by this registry service",
        ))
    }

    async fn get_resource_definition_by_id(
        &self,
        resource_definition_id: ResourceDefinitionId,
    ) -> Result<ResourceDefinition, RegistryServiceError>;

    async fn get_resource_definition_by_name(
        &self,
        environment_id: EnvironmentId,
        resource_name: ResourceName,
    ) -> Result<ResourceDefinition, RegistryServiceError>;

    /// Opens one subscription stream. The first request must be `Open`.
    async fn subscribe_registry_invalidations(
        &self,
        requests: RegistrySubscriptionRequests,
    ) -> Result<RegistrySubscriptionResponses, RegistryServiceError>;

    /// Runs the subscription until `shutdown_token` is cancelled: applies events through
    /// `handler`, renews the lease and keeps `freshness` open only while the lease holds.
    async fn run_registry_invalidation_event_subscriber(
        &self,
        service_name: &'static str,
        shutdown_token: Option<CancellationToken>,
        freshness: Arc<RegistryFreshness>,
        handler: Arc<dyn RegistryInvalidationHandler>,
    );
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RegistryInvalidationEventSubscriberConfig {
    #[serde(with = "humantime_serde")]
    pub initial_backoff: Duration,
    #[serde(with = "humantime_serde")]
    pub max_backoff: Duration,
}

impl Default for RegistryInvalidationEventSubscriberConfig {
    fn default() -> Self {
        Self {
            initial_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_secs(30),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GrpcRegistryServiceConfig {
    pub host: String,
    pub port: u16,
    #[serde(flatten)]
    pub client_config: GrpcClientConfig,
    #[serde(default)]
    pub invalidation_event_subscriber: RegistryInvalidationEventSubscriberConfig,
}

impl GrpcRegistryServiceConfig {
    pub fn uri(&self) -> Uri {
        grpc_uri(&self.host, self.port, self.client_config.tls_enabled())
    }
}

impl SafeDisplay for GrpcRegistryServiceConfig {
    fn to_safe_string(&self) -> String {
        let mut result = String::new();
        let _ = writeln!(&mut result, "host: {}", self.host);
        let _ = writeln!(&mut result, "port: {}", self.port);
        let _ = writeln!(
            &mut result,
            "invalidation_event_subscriber.initial_backoff: {:?}",
            self.invalidation_event_subscriber.initial_backoff
        );
        let _ = writeln!(
            &mut result,
            "invalidation_event_subscriber.max_backoff: {:?}",
            self.invalidation_event_subscriber.max_backoff
        );
        let _ = writeln!(&mut result, "{}", self.client_config.to_safe_string());
        result
    }
}

impl Default for GrpcRegistryServiceConfig {
    fn default() -> Self {
        Self {
            host: "localhost".to_string(),
            port: 8080,
            invalidation_event_subscriber: RegistryInvalidationEventSubscriberConfig::default(),
            client_config: GrpcClientConfig {
                max_message_size: 50 * 1024 * 1024,
                ..GrpcClientConfig::default()
            },
        }
    }
}

impl HasConfigExamples<GrpcRegistryServiceConfig> for GrpcRegistryServiceConfig {
    fn examples() -> Vec<ConfigExample<GrpcRegistryServiceConfig>> {
        vec![]
    }
}

#[derive(Clone)]
pub struct GrpcRegistryService {
    client: GrpcClient<RegistryServiceClient<OtelGrpcService<Channel>>>,
    config: GrpcRegistryServiceConfig,
}

impl GrpcRegistryService {
    pub fn new(config: &GrpcRegistryServiceConfig) -> Self {
        let client = GrpcClient::new(
            "registry",
            |channel, max_message_size| {
                RegistryServiceClient::new(channel)
                    .send_compressed(CompressionEncoding::Gzip)
                    .accept_compressed(CompressionEncoding::Gzip)
                    .max_decoding_message_size(max_message_size)
                    .max_encoding_message_size(max_message_size)
            },
            config.uri(),
            config.client_config.clone(),
        );
        Self {
            client,
            config: config.clone(),
        }
    }
}

/// The audit sink of a service without a database: it sends each record to the registry, which
/// stores it in its staging table. A record sent again after a lost answer is stored once.
#[async_trait]
impl AuditSink for GrpcRegistryService {
    async fn record(&self, record: AuditRecord) -> Result<(), AuditSinkError> {
        let request = RecordAuditRequest {
            record: serde_json::to_string(&record)
                .map_err(|error| AuditSinkError::Unavailable(error.to_string()))?,
        };
        let response = self
            .client
            .call("record_audit", move |client| {
                Box::pin(client.record_audit(request.clone()))
            })
            .await
            .map_err(|error| {
                AuditSinkError::Unavailable(RegistryServiceError::from(error).to_string())
            })?
            .into_inner();
        match response.result {
            Some(record_audit_response::Result::Success(_)) => Ok(()),
            Some(record_audit_response::Result::Error(error)) => Err(AuditSinkError::Unavailable(
                RegistryServiceError::from(error).to_string(),
            )),
            None => Err(AuditSinkError::Unavailable(
                RegistryServiceError::empty_response().to_string(),
            )),
        }
    }
}

#[async_trait]
impl RegistryService for GrpcRegistryService {
    async fn run_registry_invalidation_event_subscriber(
        &self,
        service_name: &'static str,
        shutdown_token: Option<CancellationToken>,
        freshness: Arc<RegistryFreshness>,
        handler: Arc<dyn RegistryInvalidationHandler>,
    ) {
        run_registry_subscription(
            service_name,
            &self.config.invalidation_event_subscriber,
            shutdown_token,
            freshness,
            handler,
            |requests| self.subscribe_registry_invalidations(requests),
        )
        .await
    }

    async fn authenticate_token(
        &self,
        token: &TokenSecret,
    ) -> Result<AuthCtx, RegistryServiceError> {
        let response = self
            .client
            .call("authenticate_token", move |client| {
                let request = AuthenticateTokenRequest {
                    secret: token.secret().to_string(),
                };
                Box::pin(client.authenticate_token(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(authenticate_token_response::Result::Success(payload)) => {
                let auth_ctx: AuthCtx = payload
                    .auth_ctx
                    .ok_or("missing authctx field")?
                    .try_into()?;
                Ok(auth_ctx)
            }
            Some(authenticate_token_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn get_golem_issuer(&self) -> Result<GolemIssuer, RegistryServiceError> {
        let response = self
            .client
            .call("get_golem_issuer", move |client| {
                Box::pin(client.get_golem_issuer(GetGolemIssuerRequest {}))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(get_golem_issuer_response::Result::Success(payload)) => {
                payload.golem_issuer.parse().map_err(
                    |error: golem_common::model::golem_issuer::GolemIssuerError| {
                        RegistryServiceError::internal_client_error(format!(
                            "the registry returned an invalid Golem issuer: {error}"
                        ))
                    },
                )
            }
            Some(get_golem_issuer_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn get_resource_limits(
        &self,
        account_id: AccountId,
        metering: ResourceUsageMetering,
    ) -> Result<ResourceLimits, RegistryServiceError> {
        let response = self
            .client
            .call("get_resource_limits", move |client| {
                let request = GetResourceLimitsRequest {
                    account_id: Some(account_id.into()),
                    compute_metering_enabled: metering.compute,
                    memory_metering_enabled: metering.memory,
                    filesystem_metering_enabled: metering.filesystem,
                };
                Box::pin(client.get_resource_limits(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(get_resource_limits_response::Result::Success(payload)) => {
                Ok(payload.limits.ok_or("missing limits field")?.try_into()?)
            }
            Some(get_resource_limits_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn update_worker_connection_limit(
        &self,
        account_id: AccountId,
        agent_id: &AgentId,
        added: bool,
    ) -> Result<(), RegistryServiceError> {
        let response = self
            .client
            .call("update_worker_connection_limit", move |client| {
                let request = UpdateWorkerConnectionLimitRequest {
                    account_id: Some(account_id.into()),
                    agent_id: Some((*agent_id).into()),
                    added,
                };

                Box::pin(client.update_worker_connection_limit(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(update_worker_connection_limit_response::Result::Success(_)) => Ok(()),
            Some(update_worker_connection_limit_response::Result::Error(error)) => {
                Err(error.into())
            }
        }
    }

    async fn batch_update_resource_usage(
        &self,
        updates: HashMap<AccountId, ResourceUsageUpdate>,
    ) -> Result<AccountResourceLimits, RegistryServiceError> {
        let updates: Vec<GrpcResourceUsageUpdate> = updates
            .into_iter()
            .map(|(k, v)| GrpcResourceUsageUpdate {
                account_id: Some(k.into()),
                period: Some(golem_api_grpc::proto::golem::common::AccountUsagePeriod {
                    year: v.period.year,
                    month: v.period.month,
                }),
                monthly_usage_mode_revision: v.monthly_usage_mode_revision,
                monthly_policy_revision: v.monthly_policy_revision,
                memory_byte_nanoseconds_remainder: v.memory_byte_nanoseconds_remainder,
                durable_storage_byte_nanoseconds_remainder: v
                    .durable_storage_byte_nanoseconds_remainder,
                ephemeral_storage_byte_nanoseconds_remainder: v
                    .ephemeral_storage_byte_nanoseconds_remainder,
                fuel_delta: v.fuel_delta,
                http_call_count_delta: v.http_call_count_delta,
                rpc_call_count_delta: v.rpc_call_count_delta,
                durable_storage_byte_seconds_delta: v.durable_storage_byte_seconds_delta,
                ephemeral_storage_byte_seconds_delta: v.ephemeral_storage_byte_seconds_delta,
                memory_gb_seconds_delta: v.memory_gb_seconds_delta,
                compute_metering_enabled: v.metering.compute,
                memory_metering_enabled: v.metering.memory,
                filesystem_metering_enabled: v.metering.filesystem,
                blob_storage_bytes_delta: v.blob_storage_bytes_delta,
            })
            .collect();

        let response = self
            .client
            // Every delta in this batch is additive. Retrying after an ambiguous transport failure
            // could double-count fuel, HTTP calls, RPC calls, and storage usage.
            .call_without_retry("batch_update_resource_usage", move |client| {
                let request = BatchUpdateResourceUsageRequest {
                    updates: updates.clone(),
                };

                Box::pin(client.batch_update_resource_usage(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(batch_update_resource_usage_response::Result::Success(payload)) => {
                let converted = payload
                    .account_resource_limits
                    .ok_or("missing account_resource_limits field")?
                    .try_into()?;
                Ok(converted)
            }
            Some(batch_update_resource_usage_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn batch_get_existing_cards(
        &self,
        card_ids: Vec<CardId>,
    ) -> Result<Vec<CardId>, RegistryServiceError> {
        let request_card_ids = card_ids
            .into_iter()
            .map(|id| id.0.into())
            .collect::<Vec<_>>();

        let response = self
            .client
            .call("batch_get_existing_cards", move |client| {
                let request = BatchGetExistingCardsRequest {
                    card_ids: request_card_ids.clone(),
                };

                Box::pin(client.batch_get_existing_cards(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(batch_get_existing_cards_response::Result::Success(payload)) => Ok(payload
                .card_ids
                .into_iter()
                .map(|id| CardId(id.into()))
                .collect()),
            Some(batch_get_existing_cards_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn batch_get_cards(
        &self,
        card_ids: Vec<CardId>,
    ) -> Result<Vec<StoredCard>, RegistryServiceError> {
        let request_card_ids = card_ids
            .into_iter()
            .map(|id| id.0.into())
            .collect::<Vec<_>>();

        let response = self
            .client
            .call("batch_get_cards", move |client| {
                let request = BatchGetCardsRequest {
                    card_ids: request_card_ids.clone(),
                };

                Box::pin(client.batch_get_cards(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(batch_get_cards_response::Result::Success(payload)) => payload
                .cards
                .into_iter()
                .map(|card| {
                    golem_common::serialization::deserialize(&card.card).map_err(|err| {
                        RegistryServiceError::internal_client_error(format!(
                            "failed to deserialize card {}: {err}",
                            card.card_id
                                .map(|id| uuid::Uuid::from(id).to_string())
                                .unwrap_or_else(|| "<missing>".to_string())
                        ))
                    })
                })
                .collect(),
            Some(batch_get_cards_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn create_runtime_card(
        &self,
        card: StoredCard,
        provenance: CardManagedByRuntimeDerived,
    ) -> Result<StoredCard, RegistryServiceError> {
        let card_id = card.card_id();
        let card_json = serde_json::to_vec(&card).map_err(|error| {
            RegistryServiceError::internal_client_error(format!(
                "failed to serialize runtime card {}: {error}",
                card_id.0
            ))
        })?;
        let provenance_json = serde_json::to_vec(&provenance).map_err(|error| {
            RegistryServiceError::internal_client_error(format!(
                "failed to serialize provenance for runtime card {}: {error}",
                card_id.0
            ))
        })?;

        let response = self
            .client
            .call("create_runtime_card", move |client| {
                let request = CreateRuntimeCardRequest {
                    card: Some(RuntimeCardData {
                        card_id: Some(card_id.0.into()),
                        card_json: card_json.clone(),
                    }),
                    provenance_json: provenance_json.clone(),
                };

                Box::pin(client.create_runtime_card(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(create_runtime_card_response::Result::Success(payload)) => {
                let card = payload.card.ok_or_else(|| {
                    RegistryServiceError::internal_client_error(
                        "missing card field in create runtime card response",
                    )
                })?;
                let envelope_card_id =
                    card.card_id.map(|id| CardId(id.into())).ok_or_else(|| {
                        RegistryServiceError::internal_client_error(
                            "missing card ID in create runtime card response",
                        )
                    })?;
                let created: StoredCard =
                    serde_json::from_slice(&card.card_json).map_err(|error| {
                        RegistryServiceError::internal_client_error(format!(
                            "failed to deserialize create runtime card response: {error}"
                        ))
                    })?;
                if created.card_id() != envelope_card_id {
                    return Err(RegistryServiceError::internal_client_error(
                        "card ID in create runtime card response does not match its serialized card",
                    ));
                }
                if created.card_id() != card_id {
                    return Err(RegistryServiceError::internal_client_error(
                        "create runtime card response returned an unexpected card ID",
                    ));
                }
                Ok(created)
            }
            Some(create_runtime_card_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn revoke_card(&self, card_id: CardId) -> Result<Vec<CardId>, RegistryServiceError> {
        let response = self
            .client
            .call("revoke_card", move |client| {
                let request = RevokeCardRequest {
                    card_id: Some(card_id.0.into()),
                };

                Box::pin(client.revoke_card(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(revoke_card_response::Result::Success(payload)) => Ok(payload
                .revoked_card_ids
                .into_iter()
                .map(|id| CardId(id.into()))
                .collect()),
            Some(revoke_card_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn download_component(
        &self,
        component_id: ComponentId,
        component_revision: ComponentRevision,
    ) -> Result<Vec<u8>, RegistryServiceError> {
        let mut response = self
            .client
            .call("download_component", move |client| {
                let request = DownloadComponentRequest {
                    component_id: Some(component_id.into()),
                    revision: component_revision.into(),
                };

                Box::pin(client.download_component(request))
            })
            .await?
            .into_inner();

        let mut bytes = Vec::new();

        while let Some(message) = response.message().await? {
            match message.result {
                None => return Err(RegistryServiceError::empty_response()),
                Some(download_component_response::Result::SuccessChunk(chunk)) => {
                    bytes.extend_from_slice(&chunk)
                }
                Some(download_component_response::Result::Error(error)) => Err(error)?,
            };
        }

        Ok(bytes)
    }

    async fn get_component_metadata(
        &self,
        component_id: ComponentId,
        component_revision: ComponentRevision,
    ) -> Result<Component, RegistryServiceError> {
        let response = self
            .client
            .call("get_component_metadata", move |client| {
                let request = GetComponentMetadataRequest {
                    component_id: Some(component_id.into()),
                    revision: component_revision.into(),
                };

                Box::pin(client.get_component_metadata(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(get_component_metadata_response::Result::Success(payload)) => {
                let converted = payload
                    .component
                    .ok_or("missing component field")?
                    .try_into()?;
                Ok(converted)
            }
            Some(get_component_metadata_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn get_deployed_component_metadata(
        &self,
        component_id: ComponentId,
    ) -> Result<Component, RegistryServiceError> {
        let response = self
            .client
            .call("get_deployed_component_metadata", move |client| {
                let request = GetDeployedComponentMetadataRequest {
                    component_id: Some(component_id.into()),
                };

                Box::pin(client.get_deployed_component_metadata(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(get_deployed_component_metadata_response::Result::Success(payload)) => {
                let converted = payload
                    .component
                    .ok_or("missing component field")?
                    .try_into()?;
                Ok(converted)
            }
            Some(get_deployed_component_metadata_response::Result::Error(error)) => {
                Err(error.into())
            }
        }
    }

    async fn get_all_deployed_component_revisions(
        &self,
        component_id: ComponentId,
    ) -> Result<Vec<Component>, RegistryServiceError> {
        let response = self
            .client
            .call("get_all_deployed_component_revisions", move |client| {
                let request = GetAllDeployedComponentRevisionsRequest {
                    component_id: Some(component_id.into()),
                };

                Box::pin(client.get_all_deployed_component_revisions(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(get_all_deployed_component_revisions_response::Result::Success(payload)) => {
                let converted = payload
                    .components
                    .into_iter()
                    .map(Component::try_from)
                    .collect::<Result<_, _>>()?;
                Ok(converted)
            }
            Some(get_all_deployed_component_revisions_response::Result::Error(error)) => {
                Err(error.into())
            }
        }
    }

    async fn resolve_component(
        &self,
        resolving_account_id: AccountId,
        resolving_application_id: ApplicationId,
        resolving_environment_id: EnvironmentId,
        component_slug: &str,
    ) -> Result<Component, RegistryServiceError> {
        let response = self
            .client
            .call("resolve_component", move |client| {
                let request = ResolveComponentRequest {
                    resolving_account_id: Some(resolving_account_id.into()),
                    resolving_application_id: Some(resolving_application_id.into()),
                    resolving_environment_id: Some(resolving_environment_id.into()),
                    component_slug: component_slug.to_string(),
                };

                Box::pin(client.resolve_component(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(resolve_component_response::Result::Success(payload)) => {
                let converted = payload
                    .component
                    .ok_or("missing component field")?
                    .try_into()?;
                Ok(converted)
            }
            Some(resolve_component_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn get_all_agent_types(
        &self,
        environment_id: EnvironmentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
    ) -> Result<Vec<RegisteredAgentType>, RegistryServiceError> {
        let response = self
            .client
            .call("get_all_agent_types", move |client| {
                let request = GetAllAgentTypesRequest {
                    environment_id: Some(environment_id.into()),
                    component_id: Some(component_id.into()),
                    component_revision: component_revision.into(),
                };

                Box::pin(client.get_all_agent_types(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(get_all_agent_types_response::Result::Success(payload)) => {
                let converted = payload
                    .agent_types
                    .into_iter()
                    .map(RegisteredAgentType::try_from)
                    .collect::<Result<_, _>>()?;
                Ok(converted)
            }
            Some(get_all_agent_types_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn get_agent_type(
        &self,
        environment_id: EnvironmentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
        name: &AgentTypeName,
    ) -> Result<RegisteredAgentType, RegistryServiceError> {
        let response = self
            .client
            .call("get_agent_type", move |client| {
                let request = GetAgentTypeRequest {
                    environment_id: Some(environment_id.into()),
                    component_id: Some(component_id.into()),
                    component_revision: component_revision.into(),
                    agent_type: name.to_string(),
                };
                Box::pin(client.get_agent_type(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(get_agent_type_response::Result::Success(payload)) => {
                let converted = payload
                    .agent_type
                    .ok_or("missing agent_type field")?
                    .try_into()?;
                Ok(converted)
            }
            Some(get_agent_type_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn get_tool_deployment_state(
        &self,
        environment_id: EnvironmentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
    ) -> Result<Option<ToolDeploymentState>, RegistryServiceError> {
        let response = self
            .client
            .call("get_tool_deployment_state", move |client| {
                let request = GetToolDeploymentStateRequest {
                    environment_id: Some(environment_id.into()),
                    component_id: Some(component_id.into()),
                    component_revision: component_revision.into(),
                };
                Box::pin(client.get_tool_deployment_state(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(get_tool_deployment_state_response::Result::Success(payload)) => payload
                .tool_deployment
                .map(TryInto::try_into)
                .transpose()
                .map_err(Into::into),
            Some(get_tool_deployment_state_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn get_tool_deployment_state_at_revision(
        &self,
        environment_id: EnvironmentId,
        deployment_revision: DeploymentRevision,
    ) -> Result<Option<ToolDeploymentState>, RegistryServiceError> {
        let response = self
            .client
            .call("get_tool_deployment_state_at_revision", move |client| {
                let request = GetToolDeploymentStateAtRevisionRequest {
                    environment_id: Some(environment_id.into()),
                    deployment_revision: deployment_revision.into(),
                };
                Box::pin(client.get_tool_deployment_state_at_revision(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(get_tool_deployment_state_response::Result::Success(payload)) => payload
                .tool_deployment
                .map(TryInto::try_into)
                .transpose()
                .map_err(Into::into),
            Some(get_tool_deployment_state_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn get_mcp_runtime_credential(
        &self,
        source: &McpImportSource,
        auth_ctx: &AuthCtx,
    ) -> Result<McpRuntimeCredential, RegistryServiceError> {
        let request = GetMcpRuntimeCredentialRequest {
            source: Some(
                golem_api_grpc::proto::golem::registry::v1::McpImportSource {
                    environment_id: Some(source.environment_id.into()),
                    deployment_revision: source.deployment_revision.into(),
                    import_index: source.import_index,
                    upstream_tool_name: source.upstream_tool_name.clone(),
                },
            ),
            auth_ctx: Some(auth_ctx.clone().into()),
        };
        let response = self
            .client
            .call("get_mcp_runtime_credential", move |client| {
                Box::pin(client.get_mcp_runtime_credential(request.clone()))
            })
            .await?
            .into_inner();
        match response.result {
            Some(get_mcp_runtime_credential_response::Result::Success(value)) => {
                Ok(McpRuntimeCredential {
                    credential: value.credential.map(|credential| match credential {
                        mcp_runtime_credential::Credential::Bearer(token) => {
                            McpImportCredential::Bearer { token }
                        }
                        mcp_runtime_credential::Credential::Basic(basic) => {
                            McpImportCredential::Basic {
                                user: basic.user,
                                password: basic.password,
                            }
                        }
                    }),
                    oauth_grant_generation: value.oauth_grant_generation.map(Into::into),
                })
            }
            Some(get_mcp_runtime_credential_response::Result::Error(error)) => Err(error.into()),
            None => Err(RegistryServiceError::empty_response()),
        }
    }

    async fn resolve_mcp_import(
        &self,
        source: &McpImportSource,
        auth_ctx: &AuthCtx,
        refresh: bool,
    ) -> Result<McpImportObservation, RegistryServiceError> {
        let request = ResolveMcpImportRequest {
            source: Some(
                golem_api_grpc::proto::golem::registry::v1::McpImportSource {
                    environment_id: Some(source.environment_id.into()),
                    deployment_revision: source.deployment_revision.into(),
                    import_index: source.import_index,
                    upstream_tool_name: String::new(),
                },
            ),
            auth_ctx: Some(auth_ctx.clone().into()),
            refresh,
        };
        let response = self
            .client
            .call("resolve_mcp_import", move |client| {
                Box::pin(client.resolve_mcp_import(request.clone()))
            })
            .await?
            .into_inner();
        match response.result {
            Some(resolve_mcp_import_response::Result::ObservationJson(bytes)) => {
                let observation = McpImportObservation::from_json(&bytes).map_err(|_| {
                    RegistryServiceError::internal_client_error("invalid MCP observation")
                })?;
                if observation.source.environment_id != source.environment_id
                    || observation.source.deployment_revision != source.deployment_revision
                    || observation.source.import_index != source.import_index
                    || !observation.source.upstream_tool_name.is_empty()
                {
                    return Err(RegistryServiceError::internal_client_error(
                        "mismatched MCP observation source",
                    ));
                }
                Ok(observation)
            }
            Some(resolve_mcp_import_response::Result::Error(error)) => Err(error.into()),
            None => Err(RegistryServiceError::empty_response()),
        }
    }

    async fn report_mcp_resource_unauthorized(
        &self,
        source: &McpImportSource,
        auth_ctx: &AuthCtx,
        oauth_grant_generation: Option<uuid::Uuid>,
    ) -> Result<(), RegistryServiceError> {
        let request = ReportMcpResourceUnauthorizedRequest {
            source: Some(
                golem_api_grpc::proto::golem::registry::v1::McpImportSource {
                    environment_id: Some(source.environment_id.into()),
                    deployment_revision: source.deployment_revision.into(),
                    import_index: source.import_index,
                    upstream_tool_name: source.upstream_tool_name.clone(),
                },
            ),
            auth_ctx: Some(auth_ctx.clone().into()),
            oauth_grant_generation: oauth_grant_generation.map(Into::into),
        };
        let response = self
            .client
            .call("report_mcp_resource_unauthorized", move |client| {
                Box::pin(client.report_mcp_resource_unauthorized(request.clone()))
            })
            .await?
            .into_inner();
        match response.result {
            Some(report_mcp_resource_unauthorized_response::Result::Success(_)) => Ok(()),
            Some(report_mcp_resource_unauthorized_response::Result::Error(error)) => {
                Err(error.into())
            }
            None => Err(RegistryServiceError::empty_response()),
        }
    }

    async fn resolve_agent_type_by_names(
        &self,
        app_name: &ApplicationName,
        environment_name: &EnvironmentName,
        agent_type_name: &AgentTypeName,
        deployment_revision: Option<DeploymentRevision>,
        owner_account_email: Option<&str>,
        auth_ctx: &AuthCtx,
    ) -> Result<ResolvedAgentType, RegistryServiceError> {
        let response = self
            .client
            .call("resolve_agent_type_by_names", move |client| {
                let request = ResolveAgentTypeByNamesRequest {
                    app_name: app_name.0.clone(),
                    environment_name: environment_name.0.clone(),
                    agent_type_name: agent_type_name.0.clone(),
                    deployment_revision: deployment_revision.map(|r| r.get()),
                    owner_account_email: owner_account_email.map(|e| e.to_string()),
                    auth_ctx: Some(auth_ctx.clone().into()),
                };
                Box::pin(client.resolve_agent_type_by_names(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(resolve_agent_type_by_names_response::Result::Success(payload)) => {
                let registered_agent_type = payload
                    .agent_type
                    .ok_or("missing agent_type field")?
                    .try_into()?;
                let environment_id = payload
                    .environment_id
                    .ok_or("missing environment_id field")?
                    .try_into()?;
                let deployment_revision = DeploymentRevision::try_from(payload.deployment_revision)
                    .map_err(|e: String| RegistryServiceError::internal_client_error(e))?;
                let current_deployment_revision = payload
                    .current_deployment_revision
                    .map(CurrentDeploymentRevision::try_from)
                    .transpose()
                    .map_err(|e: String| RegistryServiceError::internal_client_error(e))?;
                Ok(ResolvedAgentType {
                    registered_agent_type,
                    environment_id,
                    deployment_revision,
                    current_deployment_revision,
                })
            }
            Some(resolve_agent_type_by_names_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn authorize_environment(
        &self,
        environment_id: EnvironmentId,
        auth_ctx: &AuthCtx,
    ) -> Result<(), RegistryServiceError> {
        let auth_ctx = auth_ctx.clone();
        let response = self
            .client
            .call("authorize_environment", move |client| {
                Box::pin(client.authorize_environment(AuthorizeEnvironmentRequest {
                    environment_id: Some(environment_id.into()),
                    auth_ctx: Some(auth_ctx.clone().into()),
                }))
            })
            .await?
            .into_inner();
        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(authorize_environment_response::Result::Success(_)) => Ok(()),
            Some(authorize_environment_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn resolve_type_id(
        &self,
        environment_id: EnvironmentId,
        type_id: TypeId,
    ) -> Result<Option<ResolvedTypeId>, RegistryServiceError> {
        let response = self
            .client
            .call("resolve_type_id", move |client| {
                let request = ResolveTypeIdRequest {
                    environment_id: Some(environment_id.into()),
                    type_id: type_id.get(),
                };
                Box::pin(client.resolve_type_id(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(resolve_type_id_response::Result::Success(payload)) => {
                payload.resolved.map(ResolvedTypeId::try_from).transpose()
            }
            Some(resolve_type_id_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn resolve_tool_type_id(
        &self,
        environment_id: EnvironmentId,
        tool_name: &ToolName,
    ) -> Result<Option<TypeId>, RegistryServiceError> {
        let tool_name = tool_name.to_string();
        let response = self
            .client
            .call("resolve_tool_type_id", move |client| {
                Box::pin(client.resolve_tool_type_id(ResolveToolTypeIdRequest {
                    environment_id: Some(environment_id.into()),
                    tool_name: tool_name.clone(),
                }))
            })
            .await?
            .into_inner();
        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(resolve_tool_type_id_response::Result::Success(payload)) => payload
                .type_id
                .map(|id| TypeId::try_from(id).map_err(RegistryServiceError::internal_client_error))
                .transpose(),
            Some(resolve_tool_type_id_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn allocate_imported_tool_type_id(
        &self,
        invocation: &ImportedToolInvocation,
        auth: &AuthCtx,
    ) -> Result<ToolTypeIdAllocation, RegistryServiceError> {
        use golem_api_grpc::proto::golem::registry::v1::{
            AllocateImportedToolTypeIdRequest,
            allocate_imported_tool_type_id_response::Result as Allocation,
        };
        let request = AllocateImportedToolTypeIdRequest {
            environment_id: Some(invocation.environment_id.into()),
            tool_name: invocation.tool_name.to_string(),
            command_path: invocation.command_path.clone(),
            unique: Some(invocation.unique.0.into()),
            input: Some(
                invocation
                    .input
                    .clone()
                    .try_into()
                    .map_err(RegistryServiceError::internal_client_error)?,
            ),
            auth_ctx: Some(auth.clone().into()),
        };
        let response = self
            .client
            .call("allocate_imported_tool_type_id", move |client| {
                Box::pin(client.allocate_imported_tool_type_id(request.clone()))
            })
            .await?
            .into_inner();
        match response.result {
            Some(Allocation::AllowedTypeId(id)) => Ok(ToolTypeIdAllocation::Allowed(
                TypeId::try_from(id).map_err(RegistryServiceError::internal_client_error)?,
            )),
            Some(Allocation::DeniedTypeId(id)) => Ok(ToolTypeIdAllocation::Denied(
                TypeId::try_from(id).map_err(RegistryServiceError::internal_client_error)?,
            )),
            Some(Allocation::Error(error)) => Err(error.into()),
            None => Err(RegistryServiceError::empty_response()),
        }
    }

    async fn resolve_agent_type_name(
        &self,
        environment_id: EnvironmentId,
        name: &AgentTypeName,
    ) -> Result<Vec<RegisteredAgentType>, RegistryServiceError> {
        let name = name.0.clone();
        let response = self
            .client
            .call("resolve_agent_type_name", move |client| {
                Box::pin(client.resolve_agent_type_name(ResolveAgentTypeNameRequest {
                    environment_id: Some(environment_id.into()),
                    agent_type_name: name.clone(),
                }))
            })
            .await?
            .into_inner();
        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(resolve_agent_type_name_response::Result::Success(payload)) => payload
                .agent_types
                .into_iter()
                .map(|agent_type| agent_type.try_into().map_err(Into::into))
                .collect(),
            Some(resolve_agent_type_name_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn get_deployed_agent_type(
        &self,
        environment_id: EnvironmentId,
        agent_type_name: &AgentTypeName,
    ) -> Result<Option<RegisteredAgentType>, RegistryServiceError> {
        let agent_type_name = agent_type_name.0.clone();
        let response = self
            .client
            .call("get_deployed_agent_type", move |client| {
                let request = GetDeployedAgentTypeRequest {
                    environment_id: Some(environment_id.into()),
                    agent_type_name: agent_type_name.clone(),
                };
                Box::pin(client.get_deployed_agent_type(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(get_deployed_agent_type_response::Result::Success(payload)) => payload
                .agent_type
                .map(|agent_type| agent_type.try_into().map_err(RegistryServiceError::from))
                .transpose(),
            Some(get_deployed_agent_type_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn get_active_routes_for_domain(
        &self,
        domain: &Domain,
    ) -> Result<CompiledRoutes, RegistryServiceError> {
        let response = self
            .client
            .call("get_active_routes_for_domain", move |client| {
                let request = GetActiveRoutesForDomainRequest {
                    domain: domain.0.clone(),
                };
                Box::pin(client.get_active_routes_for_domain(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(get_active_routes_for_domain_response::Result::Success(payload)) => {
                let converted = payload
                    .compiled_routes
                    .ok_or("missing compiled_routes field")?
                    .try_into()?;
                Ok(converted)
            }
            Some(get_active_routes_for_domain_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn get_active_compiled_mcps_for_domain(
        &self,
        domain: &Domain,
    ) -> Result<CompiledMcp, RegistryServiceError> {
        let response = self
            .client
            .call("get_active_mcp_for_domain", move |client| {
                let request = GetActiveMcpForDomainRequest {
                    domain: domain.0.clone(),
                };
                Box::pin(client.get_active_mcp_for_domain(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(get_active_mcp_for_domain_response::Result::Success(payload)) => {
                let converted = payload
                    .compiled_mcp
                    .ok_or("missing compiled_mcp field")?
                    .try_into()?;
                Ok(converted)
            }
            Some(get_active_mcp_for_domain_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn get_current_environment_state(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<EnvironmentState, RegistryServiceError> {
        let response = self
            .client
            .call("get_current_environment_state", move |client| {
                let request = GetCurrentEnvironmentStateRequest {
                    environment_id: Some(environment_id.into()),
                };
                Box::pin(client.get_current_environment_state(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(get_current_environment_state_response::Result::Success(payload)) => {
                let converted = payload
                    .environment_state
                    .ok_or("missing environment_state field")?
                    .try_into()?;
                Ok(converted)
            }
            Some(get_current_environment_state_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn get_environment_owner(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<EnvironmentIdentity, RegistryServiceError> {
        let response = self
            .client
            .call("get_environment_owner", move |client| {
                Box::pin(client.get_environment_owner(GetEnvironmentOwnerRequest {
                    environment_id: Some(environment_id.into()),
                }))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(get_environment_owner_response::Result::Success(payload)) => {
                Ok(EnvironmentIdentity {
                    environment_id,
                    account_id: payload
                        .account_id
                        .ok_or("missing account_id field")?
                        .try_into()?,
                    application_id: payload
                        .application_id
                        .ok_or("missing application_id field")?
                        .try_into()?,
                    account_email: payload.account.into(),
                    application_name: payload.application.try_into()?,
                    environment_name: payload.environment.try_into()?,
                })
            }
            Some(get_environment_owner_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn get_agent_secret_revision(
        &self,
        environment_id: EnvironmentId,
        owner: AgentSecretOwner,
        agent_secret_id: AgentSecretId,
        path: CanonicalAgentSecretPath,
        selector: AgentSecretRevisionSelector,
        mode: AgentSecretReadMode,
    ) -> Result<Option<AgentSecret>, RegistryServiceError> {
        use golem_api_grpc::proto::golem::registry::AgentSecretReadMode as ProtoReadMode;
        use golem_api_grpc::proto::golem::registry::v1::get_agent_secret_revision_request::Revision;
        let response = self
            .client
            .call("get_agent_secret_revision", move |client| {
                let request = GetAgentSecretRevisionRequest {
                    environment_id: Some(environment_id.into()),
                    owner: Some(owner.clone().into()),
                    path: path.0.clone(),
                    revision: Some(match selector {
                        AgentSecretRevisionSelector::Current => Revision::Current(()),
                        AgentSecretRevisionSelector::Fixed(revision) => {
                            Revision::Fixed(revision.get())
                        }
                    }),
                    mode: match mode {
                        AgentSecretReadMode::Live => ProtoReadMode::Live,
                        AgentSecretReadMode::Historical => ProtoReadMode::Historical,
                    } as i32,
                    agent_secret_id: Some(agent_secret_id.0.into()),
                };
                Box::pin(client.get_agent_secret_revision(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(get_agent_secret_revision_response::Result::Success(payload)) => payload
                .agent_secret
                .map(TryInto::try_into)
                .transpose()
                .map_err(Into::into),
            Some(get_agent_secret_revision_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn get_resource_definition_by_id(
        &self,
        resource_definition_id: ResourceDefinitionId,
    ) -> Result<ResourceDefinition, RegistryServiceError> {
        let response = self
            .client
            .call("get_resource_definition_by_id", move |client| {
                let request = GetResourceDefinitionByIdRequest {
                    resource_definition_id: Some(resource_definition_id.into()),
                };
                Box::pin(client.get_resource_definition_by_id(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(get_resource_definition_by_id_response::Result::Success(payload)) => {
                let converted = payload
                    .resource_definition
                    .ok_or("missing resource_definition field")?
                    .try_into()?;
                Ok(converted)
            }
            Some(get_resource_definition_by_id_response::Result::Error(error)) => Err(error.into()),
        }
    }

    async fn get_resource_definition_by_name(
        &self,
        environment_id: EnvironmentId,
        resource_name: ResourceName,
    ) -> Result<ResourceDefinition, RegistryServiceError> {
        let response = self
            .client
            .call("get_resource_definition_by_name", move |client| {
                let request = GetResourceDefinitionByNameRequest {
                    environment_id: Some(environment_id.into()),
                    name: resource_name.0.clone(),
                };
                Box::pin(client.get_resource_definition_by_name(request))
            })
            .await?
            .into_inner();

        match response.result {
            None => Err(RegistryServiceError::empty_response()),
            Some(get_resource_definition_by_name_response::Result::Success(payload)) => {
                let converted = payload
                    .resource_definition
                    .ok_or("missing resource_definition field")?
                    .try_into()?;
                Ok(converted)
            }
            Some(get_resource_definition_by_name_response::Result::Error(error)) => {
                Err(error.into())
            }
        }
    }

    async fn subscribe_registry_invalidations(
        &self,
        requests: RegistrySubscriptionRequests,
    ) -> Result<RegistrySubscriptionResponses, RegistryServiceError> {
        use futures::StreamExt;
        use std::sync::Mutex;

        // A bidirectional stream cannot be sent twice, so the call is made once, without retry.
        // tonic needs a concrete stream, so the requests pass through a channel. The forwarder
        // ends when the caller's stream ends or the call drops the channel.
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut requests = requests;
            while let Some(request) = requests.next().await {
                if sender
                    .send(registry_subscription_request_to_proto(request))
                    .is_err()
                {
                    break;
                }
            }
        });
        let receiver = Mutex::new(Some(receiver));
        let response = self
            .client
            .call_without_retry("subscribe_registry_invalidations", move |client| {
                let receiver = receiver.lock().unwrap().take();
                Box::pin(async move {
                    let receiver = receiver.ok_or_else(|| {
                        tonic::Status::internal(
                            "the registry subscription request stream was already sent",
                        )
                    })?;
                    client
                        .subscribe_registry_invalidations(
                            tokio_stream::wrappers::UnboundedReceiverStream::new(receiver),
                        )
                        .await
                })
            })
            .await?
            .into_inner();

        Ok(Box::pin(response.map(|result| match result {
            Ok(frame) => proto_registry_subscription_response_to_model(frame),
            Err(status) => Err(RegistryServiceError::from(status)),
        })))
    }
}

fn proto_registry_event_to_model(
    event: golem_api_grpc::proto::golem::registry::v1::RegistryInvalidationEvent,
) -> Result<golem_common::model::agent::RegistryInvalidationEvent, RegistryServiceError> {
    use golem_api_grpc::proto::golem::registry::v1::registry_invalidation_event::Payload;

    let event_id = event.event_id;
    match event.payload {
        Some(Payload::DeploymentChanged(dc)) => {
            let environment_id = dc
                .environment_id
                .ok_or_else(|| {
                    RegistryServiceError::internal_client_error(
                        "Missing environment_id in DeploymentChanged",
                    )
                })?
                .try_into()
                .map_err(|e: String| RegistryServiceError::internal_client_error(e))?;
            Ok(
                golem_common::model::agent::RegistryInvalidationEvent::DeploymentChanged {
                    event_id,
                    environment_id,
                    deployment_revision: dc.deployment_revision.try_into()?,
                    current_deployment_revision: dc.current_deployment_revision.try_into()?,
                },
            )
        }
        Some(Payload::DomainRegistrationChanged(drc)) => {
            let environment_id = drc
                .environment_id
                .ok_or_else(|| {
                    RegistryServiceError::internal_client_error(
                        "Missing environment_id in DomainRegistrationChanged",
                    )
                })?
                .try_into()
                .map_err(|e: String| RegistryServiceError::internal_client_error(e))?;
            Ok(
                golem_common::model::agent::RegistryInvalidationEvent::DomainRegistrationChanged {
                    event_id,
                    environment_id,
                    domains: drc.domains,
                },
            )
        }
        Some(Payload::AccountTokensInvalidated(at)) => {
            let account_id = at
                .account_id
                .ok_or_else(|| {
                    RegistryServiceError::internal_client_error(
                        "Missing account_id in AccountTokensInvalidated",
                    )
                })?
                .try_into()
                .map_err(|e: String| RegistryServiceError::internal_client_error(e))?;
            Ok(
                golem_common::model::agent::RegistryInvalidationEvent::AccountTokensInvalidated {
                    event_id,
                    account_id,
                },
            )
        }
        Some(Payload::PermissionsChanged(pc)) => {
            let environment_id = pc
                .environment_id
                .ok_or_else(|| {
                    RegistryServiceError::internal_client_error(
                        "Missing environment_id in PermissionsChanged",
                    )
                })?
                .try_into()
                .map_err(|e: String| RegistryServiceError::internal_client_error(e))?;
            let grantee_account_id = pc
                .grantee_account_id
                .ok_or_else(|| {
                    RegistryServiceError::internal_client_error(
                        "Missing grantee_account_id in PermissionsChanged",
                    )
                })?
                .try_into()
                .map_err(|e: String| RegistryServiceError::internal_client_error(e))?;
            Ok(
                golem_common::model::agent::RegistryInvalidationEvent::EnvironmentPermissionsChanged {
                    event_id,
                    environment_id,
                    grantee_account_id,
                },
            )
        }
        Some(Payload::SecuritySchemeChanged(sc)) => {
            let environment_id = sc
                .environment_id
                .ok_or_else(|| {
                    RegistryServiceError::internal_client_error(
                        "Missing environment_id in SecuritySchemeChanged",
                    )
                })?
                .try_into()
                .map_err(|e: String| RegistryServiceError::internal_client_error(e))?;
            Ok(
                golem_common::model::agent::RegistryInvalidationEvent::SecuritySchemeChanged {
                    event_id,
                    environment_id,
                },
            )
        }
        Some(Payload::RetryPolicyChanged(rpc)) => {
            let environment_id = rpc
                .environment_id
                .ok_or_else(|| {
                    RegistryServiceError::internal_client_error(
                        "Missing environment_id in RetryPolicyChanged",
                    )
                })?
                .try_into()
                .map_err(|e: String| RegistryServiceError::internal_client_error(e))?;
            Ok(
                golem_common::model::agent::RegistryInvalidationEvent::RetryPolicyChanged {
                    event_id,
                    environment_id,
                },
            )
        }
        Some(Payload::ResourceDefinitionChanged(rdc)) => {
            let environment_id = rdc
                .environment_id
                .ok_or_else(|| {
                    RegistryServiceError::internal_client_error(
                        "Missing environment_id in ResourceDefinitionChanged",
                    )
                })?
                .try_into()
                .map_err(|e: String| RegistryServiceError::internal_client_error(e))?;
            let resource_definition_id = rdc
                .resource_definition_id
                .ok_or_else(|| {
                    RegistryServiceError::internal_client_error(
                        "Missing resource_definition_id in ResourceDefinitionChanged",
                    )
                })?
                .try_into()
                .map_err(|e: String| RegistryServiceError::internal_client_error(e))?;
            Ok(
                golem_common::model::agent::RegistryInvalidationEvent::ResourceDefinitionChanged {
                    event_id,
                    environment_id,
                    resource_definition_id,
                    resource_name: golem_common::model::quota::ResourceName(rdc.resource_name),
                },
            )
        }
        Some(Payload::ApplicationDeleted(ad)) => {
            let application_id = ad
                .application_id
                .ok_or_else(|| {
                    RegistryServiceError::internal_client_error(
                        "Missing application_id in ApplicationDeleted",
                    )
                })?
                .try_into()
                .map_err(|e: String| RegistryServiceError::internal_client_error(e))?;
            let account_id = ad
                .account_id
                .ok_or_else(|| {
                    RegistryServiceError::internal_client_error(
                        "Missing account_id in ApplicationDeleted",
                    )
                })?
                .try_into()
                .map_err(|e: String| RegistryServiceError::internal_client_error(e))?;
            let environment_ids = ad
                .environment_ids
                .into_iter()
                .map(|id| {
                    id.try_into()
                        .map_err(|e: String| RegistryServiceError::internal_client_error(e))
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(
                golem_common::model::agent::RegistryInvalidationEvent::ApplicationDeleted {
                    event_id,
                    application_id,
                    account_id,
                    app_name: ad.app_name,
                    environment_ids,
                },
            )
        }
        Some(Payload::EnvironmentDeleted(ed)) => {
            let environment_id = ed
                .environment_id
                .ok_or_else(|| {
                    RegistryServiceError::internal_client_error(
                        "Missing environment_id in EnvironmentDeleted",
                    )
                })?
                .try_into()
                .map_err(|e: String| RegistryServiceError::internal_client_error(e))?;
            Ok(
                golem_common::model::agent::RegistryInvalidationEvent::EnvironmentDeleted {
                    event_id,
                    environment_id,
                    app_name: ed.app_name,
                    env_name: ed.env_name,
                },
            )
        }
        Some(Payload::CardRevoked(cr)) => {
            let card_ids = cr.card_ids.into_iter().map(Into::into).collect();
            Ok(
                golem_common::model::agent::RegistryInvalidationEvent::CardRevoked {
                    event_id,
                    card_ids,
                },
            )
        }
        Some(Payload::AgentSecretChanged(rpc)) => {
            let environment_id = rpc
                .environment_id
                .ok_or_else(|| {
                    RegistryServiceError::internal_client_error(
                        "Missing environment_id in AgentSecretChanged",
                    )
                })?
                .try_into()
                .map_err(|e: String| RegistryServiceError::internal_client_error(e))?;
            Ok(
                golem_common::model::agent::RegistryInvalidationEvent::AgentSecretChanged {
                    event_id,
                    environment_id,
                },
            )
        }
        Some(Payload::AccountChanged(ac)) => Ok(RegistryInvalidationEvent::AccountChanged {
            event_id,
            account_id: required_account_id(ac.account_id, "AccountChanged")?,
        }),
        Some(Payload::WalletCardInstalled(wi)) => {
            Ok(RegistryInvalidationEvent::WalletCardInstalled {
                event_id,
                holder: required_holder(wi.holder, "WalletCardInstalled")?,
                card_id: parse_card_id(&wi.card_id, "WalletCardInstalled")?,
            })
        }
        Some(Payload::WalletCardUninstalled(wu)) => {
            Ok(RegistryInvalidationEvent::WalletCardUninstalled {
                event_id,
                holder: required_holder(wu.holder, "WalletCardUninstalled")?,
                card_id: parse_card_id(&wu.card_id, "WalletCardUninstalled")?,
            })
        }
        Some(Payload::CardTombstoned(ct)) => Ok(RegistryInvalidationEvent::CardTombstoned {
            event_id,
            card_id: parse_card_id(&ct.card_id, "CardTombstoned")?,
        }),
        Some(Payload::CardTokenRevoked(tr)) => Ok(RegistryInvalidationEvent::CardTokenRevoked {
            event_id,
            token_id: golem_common::base_model::authority::CardTokenId(required_uuid(
                tr.token_id,
                "CardTokenRevoked",
            )?),
        }),
        Some(Payload::AccountTokenRevoked(tr)) => {
            Ok(RegistryInvalidationEvent::AccountTokenRevoked {
                event_id,
                account_id: required_account_id(tr.account_id, "AccountTokenRevoked")?,
                token_id: golem_common::base_model::auth::TokenId(required_uuid(
                    tr.token_id,
                    "AccountTokenRevoked",
                )?),
            })
        }
        Some(Payload::CardLimitChanged(lc)) => Ok(RegistryInvalidationEvent::CardLimitChanged {
            event_id,
            target: golem_common::serialization::decode(&lc.limit_target).map_err(|error| {
                RegistryServiceError::internal_client_error(format!(
                    "Invalid limit_target in CardLimitChanged: {error}"
                ))
            })?,
        }),
        Some(Payload::CardDeclarationsChanged(_)) => {
            Ok(RegistryInvalidationEvent::CardDeclarationsChanged { event_id })
        }
        None => Err(RegistryServiceError::internal_client_error(
            "Missing payload in RegistryInvalidationEvent",
        )),
    }
}

fn required_account_id(
    account_id: Option<golem_api_grpc::proto::golem::common::AccountId>,
    event: &str,
) -> Result<AccountId, RegistryServiceError> {
    account_id
        .ok_or_else(|| {
            RegistryServiceError::internal_client_error(format!("Missing account_id in {event}"))
        })?
        .try_into()
        .map_err(|e: String| RegistryServiceError::internal_client_error(e))
}

fn required_uuid<T: Into<uuid::Uuid>>(
    token_id: Option<T>,
    event: &str,
) -> Result<uuid::Uuid, RegistryServiceError> {
    token_id.map(Into::into).ok_or_else(|| {
        RegistryServiceError::internal_client_error(format!("Missing token_id in {event}"))
    })
}

fn required_holder(
    holder: Option<golem_api_grpc::proto::golem::component::Pair>,
    event: &str,
) -> Result<golem_common::base_model::caller::Pair, RegistryServiceError> {
    holder.map(Into::into).ok_or_else(|| {
        RegistryServiceError::internal_client_error(format!("Missing holder in {event}"))
    })
}

fn parse_card_id(
    card_id: &str,
    event: &str,
) -> Result<golem_common::base_model::card::v2::CardId, RegistryServiceError> {
    card_id.parse().map_err(|error| {
        RegistryServiceError::internal_client_error(format!("Invalid card_id in {event}: {error}"))
    })
}

pub fn registry_subscription_request_to_proto(
    request: RegistrySubscriptionRequest,
) -> golem_api_grpc::proto::golem::registry::v1::RegistrySubscriptionRequest {
    use golem_api_grpc::proto::golem::registry::v1::{
        RegistryLeaseRenew, RegistrySubscriptionOpen, registry_subscription_request::Frame,
    };

    let frame = match request {
        RegistrySubscriptionRequest::Open {
            last_applied_event_id,
        } => Frame::Open(RegistrySubscriptionOpen {
            last_applied_event_id,
        }),
        RegistrySubscriptionRequest::Renew {
            renewal_id,
            applied_event_id,
        } => Frame::Renew(RegistryLeaseRenew {
            renewal_id,
            applied_event_id,
        }),
    };
    golem_api_grpc::proto::golem::registry::v1::RegistrySubscriptionRequest { frame: Some(frame) }
}

pub fn proto_registry_subscription_response_to_model(
    response: golem_api_grpc::proto::golem::registry::v1::RegistrySubscriptionResponse,
) -> Result<RegistrySubscriptionResponse, RegistryServiceError> {
    use golem_api_grpc::proto::golem::registry::v1::registry_subscription_response::Frame;

    match response.frame {
        Some(Frame::Event(event)) => Ok(RegistrySubscriptionResponse::Event(
            proto_registry_event_to_model(event)?,
        )),
        Some(Frame::Heartbeat(heartbeat)) => Ok(RegistrySubscriptionResponse::Heartbeat {
            committed_event_id: heartbeat.committed_event_id,
            pending_fence_event_id: heartbeat.pending_fence_event_id,
        }),
        Some(Frame::LeaseGranted(granted)) => {
            let ttl = granted.ttl.ok_or_else(|| {
                RegistryServiceError::internal_client_error("Missing ttl in LeaseGranted")
            })?;
            let ttl = Duration::try_from(ttl).map_err(|error| {
                RegistryServiceError::internal_client_error(format!(
                    "Invalid ttl in LeaseGranted: {error}"
                ))
            })?;
            Ok(RegistrySubscriptionResponse::LeaseGranted {
                renewal_id: granted.renewal_id,
                through_event_id: granted.through_event_id,
                ttl,
            })
        }
        Some(Frame::LeaseDenied(denied)) => Ok(RegistrySubscriptionResponse::LeaseDenied {
            renewal_id: denied.renewal_id,
        }),
        Some(Frame::ReloadRequired(reload)) => Ok(RegistrySubscriptionResponse::ReloadRequired {
            committed_event_id: reload.committed_event_id,
        }),
        None => Err(RegistryServiceError::internal_client_error(
            "Missing frame in RegistrySubscriptionResponse",
        )),
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum RegistryServiceError {
    #[error("BadRequest: {0:?}")]
    BadRequest(Vec<String>),
    #[error("Unauthorized: {0}")]
    Unauthorized(String),
    #[error("Forbidden: {0}")]
    LimitExceeded(String),
    #[error("NotFound: {0}")]
    NotFound(String),
    #[error("AlreadyExists: {0}")]
    AlreadyExists(String),
    /// The runtime card was revoked; its id can never be created again.
    #[error("RuntimeCardRevoked: {0}")]
    RuntimeCardRevoked(String),
    #[error("Internal server error: {0}")]
    InternalServerError(String),
    #[error("Cound not authenticate: {0}")]
    CouldNotAuthenticate(String),
    #[error("Internal client error: {0}")]
    InternalClientError(String),
}

impl RegistryServiceError {
    pub fn internal_client_error(error: impl AsRef<str>) -> Self {
        Self::InternalClientError(error.as_ref().to_string())
    }

    pub fn empty_response() -> Self {
        Self::internal_client_error("empty response")
    }
}

impl SafeDisplay for RegistryServiceError {
    fn to_safe_string(&self) -> String {
        match self {
            Self::AlreadyExists(_) => self.to_string(),
            Self::RuntimeCardRevoked(_) => self.to_string(),
            Self::BadRequest(_) => self.to_string(),
            Self::CouldNotAuthenticate(_) => self.to_string(),
            Self::LimitExceeded(_) => self.to_string(),
            Self::NotFound(_) => self.to_string(),
            Self::Unauthorized(_) => self.to_string(),
            Self::InternalClientError(_) => "Internal error".to_string(),
            Self::InternalServerError(_) => "Internal error".to_string(),
        }
    }
}

impl IntoAnyhow for RegistryServiceError {
    fn into_anyhow(self) -> anyhow::Error {
        anyhow::Error::from(self).context("RegistryServiceError")
    }
}

impl From<golem_api_grpc::proto::golem::registry::v1::RegistryServiceError>
    for RegistryServiceError
{
    fn from(value: golem_api_grpc::proto::golem::registry::v1::RegistryServiceError) -> Self {
        use golem_api_grpc::proto::golem::registry::v1::registry_service_error::Error;
        match value.error {
            Some(Error::LimitExceeded(error)) => Self::LimitExceeded(error.error),
            Some(Error::NotFound(error)) => Self::NotFound(error.error),
            Some(Error::AlreadyExists(error))
                if error.code
                    == golem_common::base_model::api::error_code::RUNTIME_CARD_REVOKED =>
            {
                Self::RuntimeCardRevoked(error.error)
            }
            Some(Error::AlreadyExists(error)) => Self::AlreadyExists(error.error),
            Some(Error::BadRequest(errors)) => Self::BadRequest(errors.errors),
            Some(Error::InternalError(error)) => Self::InternalServerError(error.error),
            Some(Error::Unauthorized(error)) => Self::Unauthorized(error.error),
            Some(Error::CouldNotAuthenticate(error)) => Self::CouldNotAuthenticate(error.error),
            None => Self::internal_client_error("Missing error field"),
        }
    }
}

impl From<tonic::transport::Error> for RegistryServiceError {
    fn from(error: tonic::transport::Error) -> Self {
        Self::internal_client_error(format!("Transport error: {error}"))
    }
}

impl From<tonic::Status> for RegistryServiceError {
    fn from(status: tonic::Status) -> Self {
        Self::internal_client_error(format!("Conection error: {status}"))
    }
}

impl From<String> for RegistryServiceError {
    fn from(value: String) -> Self {
        Self::internal_client_error(value)
    }
}

impl From<&'static str> for RegistryServiceError {
    fn from(value: &'static str) -> Self {
        Self::internal_client_error(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_api_grpc::proto::golem::registry::v1::{
        ResolvedTypeId as GrpcResolvedTypeId, TypeIdKind as GrpcTypeIdKind,
    };
    use golem_common::model::account::AccountEmail;
    use test_r::test;
    use uuid::Uuid;

    fn grpc_resolved(
        kind: GrpcTypeIdKind,
        implemented_by: Option<RegisteredAgentTypeImplementer>,
    ) -> GrpcResolvedTypeId {
        GrpcResolvedTypeId {
            kind: kind.into(),
            name: "Cart".to_string(),
            implemented_by: implemented_by.map(Into::into),
        }
    }

    fn implementer() -> RegisteredAgentTypeImplementer {
        RegisteredAgentTypeImplementer {
            component_id: ComponentId(Uuid::from_u128(9)),
            component_revision: ComponentRevision::new(3).unwrap(),
            component_name: "cart".to_string(),
            account_id: AccountId(Uuid::from_u128(8)),
            account_email: AccountEmail::new("owner@golem"),
        }
    }

    #[test]
    fn resolved_type_id_conversion_checks_kind_and_implementer() {
        assert_eq!(
            ResolvedTypeId::try_from(grpc_resolved(
                GrpcTypeIdKind::AgentType,
                Some(implementer())
            ))
            .unwrap(),
            ResolvedTypeId {
                kind: TypeIdKind::AgentType,
                name: "Cart".to_string(),
                implemented_by: Some(implementer()),
            }
        );
        assert_eq!(
            ResolvedTypeId::try_from(grpc_resolved(GrpcTypeIdKind::Tool, None))
                .unwrap()
                .kind,
            TypeIdKind::Tool
        );
        assert!(
            ResolvedTypeId::try_from(grpc_resolved(GrpcTypeIdKind::Tool, Some(implementer())))
                .is_err()
        );
        assert!(
            ResolvedTypeId::try_from(grpc_resolved(GrpcTypeIdKind::Unspecified, None)).is_err()
        );
        let mut unknown_kind = grpc_resolved(GrpcTypeIdKind::AgentType, None);
        unknown_kind.kind = 7;
        assert!(ResolvedTypeId::try_from(unknown_kind).is_err());
    }
}

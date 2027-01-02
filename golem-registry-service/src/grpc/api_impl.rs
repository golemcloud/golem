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

use super::error::GrpcApiError;
use crate::repo::registry_change::RegistryChangeRepo;
use crate::services::account_usage::{AccountUsageService, ResourceUsageUpdate};
use crate::services::auth::AuthService;
use crate::services::card::{CardError, CardService};
use crate::services::component::ComponentService;
use crate::services::component_resolver::ComponentResolverService;
use crate::services::deployment::{
    DeployedMcpService, DeployedRoutesService, DeploymentError, DeploymentService,
};
use crate::services::environment::EnvironmentService;
use crate::services::environment_state::EnvironmentStateService;
use crate::services::mcp_import::{McpImportResolver, McpImportResolverError};
use crate::services::mcp_oauth::McpOAuthService;
use crate::services::registry_change_notifier::RegistryChangeNotifier;
use crate::services::resource_definition::ResourceDefinitionService;
use applying::Apply;
use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use golem_api_grpc::proto::golem::registry::v1::{
    AllocateImportedToolTypeIdRequest, AllocateImportedToolTypeIdResponse,
    ResolveAgentTypeNameRequest, ResolveAgentTypeNameResponse, ResolveAgentTypeNameSuccessResponse,
    ResolveToolTypeIdRequest, ResolveToolTypeIdResponse, ResolveToolTypeIdSuccessResponse,
    allocate_imported_tool_type_id_response, resolve_agent_type_name_response,
    resolve_tool_type_id_response,
};
use golem_api_grpc::proto::golem::registry::v1::{
    AuthenticateTokenRequest, AuthenticateTokenResponse, AuthenticateTokenSuccessResponse,
    AuthorizeEnvironmentRequest, AuthorizeEnvironmentResponse, BatchGetCardsRequest,
    BatchGetCardsResponse, BatchGetCardsSuccessResponse, BatchGetExistingCardsRequest,
    BatchGetExistingCardsResponse, BatchGetExistingCardsSuccessResponse,
    BatchUpdateResourceUsageRequest, BatchUpdateResourceUsageResponse,
    BatchUpdateResourceUsageSuccessResponse, CardData, CreateRuntimeCardRequest,
    CreateRuntimeCardResponse, CreateRuntimeCardSuccessResponse, DownloadComponentRequest,
    DownloadComponentResponse, GetActiveMcpForDomainRequest, GetActiveMcpForDomainResponse,
    GetActiveMcpForDomainSuccessResponse, GetActiveRoutesForDomainRequest,
    GetActiveRoutesForDomainResponse, GetActiveRoutesForDomainSuccessResponse,
    GetAgentSecretRevisionRequest, GetAgentSecretRevisionResponse,
    GetAgentSecretRevisionSuccessResponse, GetAgentTypeRequest, GetAgentTypeResponse,
    GetAgentTypeSuccessResponse, GetAllAgentTypesRequest, GetAllAgentTypesResponse,
    GetAllAgentTypesSuccessResponse, GetAllDeployedComponentRevisionsRequest,
    GetAllDeployedComponentRevisionsResponse, GetAllDeployedComponentRevisionsSuccessResponse,
    GetComponentMetadataRequest, GetComponentMetadataResponse, GetComponentMetadataSuccessResponse,
    GetCurrentEnvironmentStateRequest, GetCurrentEnvironmentStateResponse,
    GetCurrentEnvironmentStateSuccessResponse, GetDeployedAgentTypeRequest,
    GetDeployedAgentTypeResponse, GetDeployedAgentTypeSuccessResponse,
    GetDeployedComponentMetadataRequest, GetDeployedComponentMetadataResponse,
    GetDeployedComponentMetadataSuccessResponse, GetGolemIssuerRequest, GetGolemIssuerResponse,
    GetGolemIssuerSuccessResponse, GetResourceDefinitionByIdRequest,
    GetResourceDefinitionByIdResponse, GetResourceDefinitionByIdSuccessResponse,
    GetResourceDefinitionByNameRequest, GetResourceDefinitionByNameResponse,
    GetResourceDefinitionByNameSuccessResponse, GetResourceLimitsRequest,
    GetResourceLimitsResponse, GetResourceLimitsSuccessResponse,
    GetToolDeploymentStateAtRevisionRequest, GetToolDeploymentStateRequest,
    GetToolDeploymentStateResponse, GetToolDeploymentStateSuccessResponse,
    RegistryInvalidationEvent, RegistryServiceError, ResolveAgentTypeByNamesRequest,
    ResolveAgentTypeByNamesResponse, ResolveAgentTypeByNamesSuccessResponse,
    ResolveComponentRequest, ResolveComponentResponse, ResolveComponentSuccessResponse,
    ResolveTypeIdRequest, ResolveTypeIdResponse, ResolveTypeIdSuccessResponse, ResolvedTypeId,
    RevokeCardRequest, RevokeCardResponse, RevokeCardSuccessResponse, RuntimeCardData,
    SubscribeRegistryInvalidationsRequest, UpdateWorkerConnectionLimitRequest,
    UpdateWorkerConnectionLimitResponse, authenticate_token_response,
    authorize_environment_response, batch_get_cards_response, batch_get_existing_cards_response,
    batch_update_resource_usage_response, create_runtime_card_response,
    download_component_response, get_active_mcp_for_domain_response,
    get_active_routes_for_domain_response, get_agent_secret_revision_response,
    get_agent_type_response, get_all_agent_types_response,
    get_all_deployed_component_revisions_response, get_component_metadata_response,
    get_current_environment_state_response, get_deployed_agent_type_response,
    get_deployed_component_metadata_response, get_golem_issuer_response,
    get_resource_definition_by_id_response, get_resource_definition_by_name_response,
    get_resource_limits_response, get_tool_deployment_state_response, registry_service_error,
    resolve_agent_type_by_names_response, resolve_component_response, resolve_type_id_response,
    revoke_card_response, update_worker_connection_limit_response,
};
use golem_api_grpc::proto::golem::registry::v1::{
    GetEnvironmentOwnerRequest, GetEnvironmentOwnerResponse, GetEnvironmentOwnerSuccessResponse,
    get_environment_owner_response,
};
use golem_api_grpc::proto::golem::registry::v1::{
    GetMcpRuntimeCredentialRequest, GetMcpRuntimeCredentialResponse, McpRuntimeBasicCredential,
    McpRuntimeCredential, ReportAgentSecretUnauthorizedRequest,
    ReportAgentSecretUnauthorizedResponse, ReportMcpResourceUnauthorizedRequest,
    ReportMcpResourceUnauthorizedResponse, ResolveMcpImportRequest, ResolveMcpImportResponse,
    get_mcp_runtime_credential_response, mcp_runtime_credential,
    report_agent_secret_unauthorized_response, report_mcp_resource_unauthorized_response,
    resolve_mcp_import_response,
};
use golem_api_grpc::proto::golem::registry::v1::{
    RecordAuditRequest, RecordAuditResponse, record_audit_response,
};
use golem_common::base_model::api;
use golem_common::model::account::AccountId;
use golem_common::model::agent::{AgentTypeName, RegisteredAgentType};
use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretOwner, AgentSecretReadMode, AgentSecretRevision,
    AgentSecretRevisionSelector, CanonicalAgentSecretPath,
};
use golem_common::model::application::{ApplicationId, ApplicationName};
use golem_common::model::auth::TokenSecret;
use golem_common::model::card::{CardId, CardManagedByRuntimeDerived, StoredCard};
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::domain_registration::Domain;
use golem_common::model::environment::{EnvironmentId, EnvironmentName};
use golem_common::model::error::{ErrorBody, ErrorsBody};
use golem_common::model::golem_issuer::GolemIssuer;
use golem_common::model::mcp_import::{McpImportCredential, McpImportSource};
use golem_common::model::quota::{ResourceDefinitionId, ResourceName};
use golem_common::model::type_id::{TypeId, TypeIdKind};
use golem_schema::proto::golem::common::Empty as EmptySuccessResponse;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::auth::audit::{AuditRecord, AuditSink};
use golem_service_support::recorded_grpc_api_request;
use std::collections::HashMap;
use std::sync::Arc;
use tonic::{Request, Response, Status};
use tracing_futures::Instrument;
use uuid::Uuid;

fn invalid_runtime_card_request(error: impl Into<String>) -> GrpcApiError {
    GrpcApiError::BadRequest(ErrorsBody {
        code: api::error_code::VALIDATION_ERROR.to_string(),
        errors: vec![error.into()],
        cause: None,
    })
}

pub struct RegistryServiceGrpcApi {
    auth_service: Arc<AuthService>,
    account_usage_service: Arc<AccountUsageService>,
    card_service: Arc<CardService>,
    component_service: Arc<ComponentService>,
    component_resolver_service: Arc<ComponentResolverService>,
    deployment_service: Arc<DeploymentService>,
    deployed_routes_service: Arc<DeployedRoutesService>,
    deployed_mcp_service: Arc<DeployedMcpService>,
    environment_service: Arc<EnvironmentService>,
    environment_state_service: Arc<EnvironmentStateService>,
    registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
    registry_change_repo: Arc<dyn RegistryChangeRepo>,
    resource_definition_service: Arc<ResourceDefinitionService>,
    mcp_oauth_service: Arc<McpOAuthService>,
    mcp_import_resolver: Arc<McpImportResolver>,
    golem_issuer: GolemIssuer,
    audit_sink: Arc<dyn AuditSink>,
}

impl RegistryServiceGrpcApi {
    pub fn new(
        auth_service: Arc<AuthService>,
        account_usage_service: Arc<AccountUsageService>,
        card_service: Arc<CardService>,
        component_service: Arc<ComponentService>,
        component_resolver_service: Arc<ComponentResolverService>,
        deployment_service: Arc<DeploymentService>,
        deployed_routes_service: Arc<DeployedRoutesService>,
        deployed_mcp_service: Arc<DeployedMcpService>,
        environment_service: Arc<EnvironmentService>,
        environment_state_service: Arc<EnvironmentStateService>,
        registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
        registry_change_repo: Arc<dyn RegistryChangeRepo>,
        resource_definition_service: Arc<ResourceDefinitionService>,
        mcp_oauth_service: Arc<McpOAuthService>,
        mcp_import_resolver: Arc<McpImportResolver>,
        golem_issuer: GolemIssuer,
        audit_sink: Arc<dyn AuditSink>,
    ) -> Self {
        Self {
            auth_service,
            account_usage_service,
            card_service,
            component_service,
            component_resolver_service,
            deployment_service,
            deployed_routes_service,
            deployed_mcp_service,
            environment_service,
            environment_state_service,
            registry_change_notifier,
            registry_change_repo,
            resource_definition_service,
            mcp_oauth_service,
            mcp_import_resolver,
            golem_issuer,
            audit_sink,
        }
    }

    fn mcp_source(
        source: Option<golem_api_grpc::proto::golem::registry::v1::McpImportSource>,
    ) -> Result<McpImportSource, GrpcApiError> {
        let source = source.ok_or("missing source field")?;
        Ok(McpImportSource {
            environment_id: source
                .environment_id
                .ok_or("missing environment_id field")?
                .try_into()?,
            deployment_revision: source.deployment_revision.try_into()?,
            import_index: source.import_index,
            upstream_tool_name: source.upstream_tool_name,
        })
    }

    async fn get_mcp_runtime_credential_internal(
        &self,
        request: GetMcpRuntimeCredentialRequest,
    ) -> Result<McpRuntimeCredential, GrpcApiError> {
        let source = Self::mcp_source(request.source)?;
        let auth: AuthCtx = request
            .auth_ctx
            .ok_or("missing auth_ctx field")?
            .try_into()?;
        let result = self
            .mcp_oauth_service
            .runtime_credential(&source, auth)
            .await?;
        Ok(McpRuntimeCredential {
            credential: result.credential.map(|credential| match credential {
                McpImportCredential::Bearer { token } => {
                    mcp_runtime_credential::Credential::Bearer(token)
                }
                McpImportCredential::Basic { user, password } => {
                    mcp_runtime_credential::Credential::Basic(McpRuntimeBasicCredential {
                        user,
                        password,
                    })
                }
            }),
            oauth_grant_generation: result.oauth_grant.map(|grant| grant.generation.into()),
        })
    }

    async fn record_audit_internal(
        &self,
        request: RecordAuditRequest,
    ) -> Result<EmptySuccessResponse, GrpcApiError> {
        let record: AuditRecord = serde_json::from_str(&request.record)
            .map_err(|error| format!("Invalid audit record: {error}"))?;
        self.audit_sink
            .record(record)
            .await
            .map_err(|error| error.to_string())?;
        Ok(EmptySuccessResponse {})
    }

    async fn report_mcp_resource_unauthorized_internal(
        &self,
        request: ReportMcpResourceUnauthorizedRequest,
    ) -> Result<EmptySuccessResponse, GrpcApiError> {
        let source = Self::mcp_source(request.source)?;
        let auth: AuthCtx = request
            .auth_ctx
            .ok_or("missing auth_ctx field")?
            .try_into()?;
        self.mcp_import_resolver
            .report_resource_unauthorized(
                &source,
                auth,
                request.oauth_grant_generation.map(Into::into),
            )
            .await?;
        Ok(EmptySuccessResponse {})
    }

    async fn resolve_mcp_import_internal(
        &self,
        request: ResolveMcpImportRequest,
    ) -> Result<Vec<u8>, GrpcApiError> {
        let source = Self::mcp_source(request.source)?;
        let auth: AuthCtx = request
            .auth_ctx
            .ok_or("missing auth_ctx field")?
            .try_into()?;
        let observation = if matches!(auth, AuthCtx::User(_) | AuthCtx::AdminImpersonation(_)) {
            self.mcp_import_resolver
                .inspect(source, auth, request.refresh)
                .await?
        } else if request.refresh {
            self.mcp_import_resolver.refresh(source, auth).await?
        } else {
            self.mcp_import_resolver
                .resolve_observation(source, auth)
                .await?
        };
        let mut observation = Arc::unwrap_or_clone(observation);
        // A projected name that cannot be a tool name removes only that tool, with a
        // diagnostic, as an ambiguous upstream name does. Its siblings stay usable, and
        // discovery allocates no IDs.
        let (tools, unsupported): (Vec<_>, Vec<_>) = std::mem::take(&mut observation.tools)
            .into_iter()
            .map(|tool| {
                let reason = match tool.definition.name() {
                    None => Some("missing projected tool name".to_string()),
                    Some(name) if uuid::Uuid::parse_str(name).is_ok() => {
                        Some("UUID-shaped projected tool name".to_string())
                    }
                    Some(name) => golem_common::model::tool::ToolName::try_from(name).err(),
                };
                (tool, reason)
            })
            .partition(|(_, reason)| reason.is_none());
        observation.tools = tools.into_iter().map(|(tool, _)| tool).collect();
        observation
            .diagnostics
            .extend(unsupported.into_iter().map(|(tool, reason)| {
                golem_mcp_import::tool::Diagnostic {
                    upstream_name: tool.upstream_name,
                    reason: reason.unwrap_or_default(),
                }
            }));
        observation
            .to_json()
            .map_err(|error| GrpcApiError::from(error.to_string()))
    }

    async fn allocate_imported_tool_type_id_internal(
        &self,
        request: AllocateImportedToolTypeIdRequest,
    ) -> Result<golem_service_base::model::auth::tool_invocation::ToolTypeIdAllocation, GrpcApiError>
    {
        use golem_common::model::tool::{ToolBindingOwner, ToolName};
        use golem_service_base::model::auth::tool_invocation::{
            ImportedToolInvocation, tool_invocation,
        };
        use golem_service_base::model::mcp_import::{
            McpImportObservation, tool_activation_from_mcp,
        };
        let invocation = ImportedToolInvocation {
            environment_id: request
                .environment_id
                .ok_or("missing environment_id field")?
                .try_into()?,
            tool_name: ToolName::try_from(request.tool_name)
                .map_err(McpImportResolverError::Projection)?,
            command_path: request.command_path,
            unique: golem_common::model::InvocationId(
                request.unique.ok_or("missing unique field")?.into(),
            ),
            input: request.input.ok_or("missing input field")?.try_into()?,
        };
        if uuid::Uuid::parse_str(invocation.tool_name.as_str()).is_ok() {
            return Err(McpImportResolverError::Projection(
                "UUID-shaped projected tool name".into(),
            )
            .into());
        }
        let auth: AuthCtx = request
            .auth_ctx
            .ok_or("missing auth_ctx field")?
            .try_into()?;
        self.deployment_service
            .authorize_environment(invocation.environment_id, &auth)
            .await?;
        let epoch = self
            .deployment_service
            .imported_tool_allocation_epoch(invocation.environment_id)
            .await?;
        let environment = self
            .environment_service
            .get_unchecked(invocation.environment_id)
            .await?;
        let identity = golem_common::model::environment::EnvironmentIdentity {
            environment_id: environment.id,
            account_id: environment.owner_account_id,
            account_email: environment.owner_account_email,
            application_id: environment.application_id,
            application_name: environment.application_name,
            environment_name: environment.name,
        };
        let state = self
            .deployment_service
            .get_current_tool_deployment_state(invocation.environment_id)
            .await?
            .ok_or_else(|| {
                McpImportResolverError::Projection(
                    "no tool deployment is active for the target".into(),
                )
            })?;
        // Static registrations, including unbound names, never fall through to an import.
        if state.registered_tools.contains_key(&invocation.tool_name) {
            return Err(McpImportResolverError::Projection(
                "tool has a static registration".into(),
            )
            .into());
        }
        for index in 0..state.mcp_imports.len() {
            let source = golem_common::model::mcp_import::McpImportSource {
                environment_id: invocation.environment_id,
                deployment_revision: state.deployment_revision,
                import_index: index.try_into().map_err(|_| "too many MCP imports")?,
                upstream_tool_name: String::new(),
            };
            let observation = self
                .resolve_mcp_import_internal(ResolveMcpImportRequest {
                    source: Some(
                        golem_api_grpc::proto::golem::registry::v1::McpImportSource {
                            environment_id: Some(source.environment_id.into()),
                            deployment_revision: source.deployment_revision.into(),
                            import_index: source.import_index,
                            upstream_tool_name: source.upstream_tool_name.clone(),
                        },
                    ),
                    auth_ctx: Some(auth.clone().into()),
                    refresh: false,
                })
                .await?;
            let observation =
                McpImportObservation::from_json(&observation).map_err(|error| error.to_string())?;
            let Some(tool) = observation
                .tools
                .into_iter()
                .find(|tool| tool.definition.name() == Some(invocation.tool_name.as_str()))
            else {
                continue;
            };
            let activation = tool_activation_from_mcp(
                source,
                observation.protocol_version,
                tool,
                &state,
                &identity,
                &ToolBindingOwner::Declaration,
            )
            .map_err(McpImportResolverError::Projection)?;
            let definition = activation
                .middleware_chain
                .map(|chain| chain.effective_definition)
                .unwrap_or(activation.registered_tool.definition);
            if definition
                .canonical_command_path(&invocation.command_path)
                .as_ref()
                != Some(&invocation.command_path)
            {
                return Err(McpImportResolverError::Projection(
                    "tool command is not canonical or does not exist".into(),
                )
                .into());
            }
            let actual = tool_invocation(&definition, &invocation.command_path, &invocation.input)
                .map_err(McpImportResolverError::Projection)?;
            return Ok(self
                .deployment_service
                .allocate_imported_tool_type_id(&invocation, &identity, &actual, &auth, epoch)
                .await?);
        }
        Err(DeploymentError::ToolNotFound(invocation.tool_name).into())
    }

    async fn authenticate_token_internal(
        &self,
        request: AuthenticateTokenRequest,
    ) -> Result<AuthenticateTokenSuccessResponse, GrpcApiError> {
        let auth_ctx = self
            .auth_service
            .authenticate_token(TokenSecret::trusted(request.secret))
            .await?;
        Ok(AuthenticateTokenSuccessResponse {
            auth_ctx: Some(auth_ctx.into()),
        })
    }

    async fn get_resource_limits_internal(
        &self,
        request: GetResourceLimitsRequest,
    ) -> Result<GetResourceLimitsSuccessResponse, GrpcApiError> {
        let account_id: AccountId = request
            .account_id
            .ok_or("missing account_id field")?
            .try_into()?;
        let limits = self
            .account_usage_service
            .get_resouce_limits(
                account_id,
                golem_service_base::clients::registry::ResourceUsageMetering {
                    compute: request.compute_metering_enabled,
                    memory: request.memory_metering_enabled,
                    filesystem: request.filesystem_metering_enabled,
                },
                &AuthCtx::System,
            )
            .await?;
        Ok(GetResourceLimitsSuccessResponse {
            limits: Some(limits.into()),
        })
    }

    async fn update_worker_connection_limit_internal(
        &self,
        request: UpdateWorkerConnectionLimitRequest,
    ) -> Result<EmptySuccessResponse, GrpcApiError> {
        let account_id: AccountId = request
            .account_id
            .ok_or("missing account_id field")?
            .try_into()?;
        if request.added {
            self.account_usage_service
                .add_worker_connection(account_id, &AuthCtx::System)
                .await?;
        } else {
            self.account_usage_service
                .remove_worker_connection(account_id, &AuthCtx::System)
                .await?;
        }
        Ok(EmptySuccessResponse {})
    }

    async fn batch_update_resource_usage_internal(
        &self,
        request: BatchUpdateResourceUsageRequest,
    ) -> Result<BatchUpdateResourceUsageSuccessResponse, GrpcApiError> {
        let updates: HashMap<AccountId, ResourceUsageUpdate> = request
            .updates
            .into_iter()
            .map(|u| {
                let account_id = u.account_id.ok_or("missing account_id field")?.try_into()?;
                let period = u.period.ok_or("missing period field")?;
                if i16::try_from(period.year)
                    .ok()
                    .zip(i8::try_from(period.month).ok())
                    .and_then(|(year, month)| jiff::civil::Date::new(year, month, 1).ok())
                    .is_none()
                {
                    return Err(GrpcApiError::from(format!(
                        "invalid account usage period: {:04}-{:02}",
                        period.year, period.month
                    )));
                }
                Ok::<_, GrpcApiError>((
                    account_id,
                    ResourceUsageUpdate {
                        period: golem_common::model::account_usage::AccountUsagePeriod {
                            year: period.year,
                            month: period.month,
                        },
                        monthly_usage_mode_revision: u.monthly_usage_mode_revision,
                        monthly_policy_revision: u.monthly_policy_revision,
                        memory_byte_nanoseconds_remainder: u.memory_byte_nanoseconds_remainder,
                        durable_storage_byte_nanoseconds_remainder: u
                            .durable_storage_byte_nanoseconds_remainder,
                        ephemeral_storage_byte_nanoseconds_remainder: u
                            .ephemeral_storage_byte_nanoseconds_remainder,
                        fuel_delta: u.fuel_delta,
                        http_call_count_delta: u.http_call_count_delta,
                        rpc_call_count_delta: u.rpc_call_count_delta,
                        durable_storage_byte_seconds_delta: u.durable_storage_byte_seconds_delta,
                        ephemeral_storage_byte_seconds_delta: u
                            .ephemeral_storage_byte_seconds_delta,
                        memory_gb_seconds_delta: u.memory_gb_seconds_delta,
                        blob_storage_bytes_delta: u.blob_storage_bytes_delta,
                        metering: golem_service_base::clients::registry::ResourceUsageMetering {
                            compute: u.compute_metering_enabled,
                            memory: u.memory_metering_enabled,
                            filesystem: u.filesystem_metering_enabled,
                        },
                    },
                ))
            })
            .collect::<Result<_, _>>()?;

        let account_resource_limits = self
            .account_usage_service
            .update_resource_usage(updates, &AuthCtx::System)
            .await?;

        Ok(BatchUpdateResourceUsageSuccessResponse {
            account_resource_limits: Some(account_resource_limits.into()),
        })
    }

    async fn batch_get_existing_cards_internal(
        &self,
        request: BatchGetExistingCardsRequest,
    ) -> Result<BatchGetExistingCardsSuccessResponse, GrpcApiError> {
        let card_ids = request
            .card_ids
            .into_iter()
            .map(|id| CardId(id.into()))
            .collect::<Vec<_>>();
        let existing = self.card_service.existing(card_ids).await?;

        Ok(BatchGetExistingCardsSuccessResponse {
            card_ids: existing.into_iter().map(|id| id.0.into()).collect(),
        })
    }

    async fn batch_get_cards_internal(
        &self,
        request: BatchGetCardsRequest,
    ) -> Result<BatchGetCardsSuccessResponse, GrpcApiError> {
        let card_ids = request
            .card_ids
            .into_iter()
            .map(|id| CardId(id.into()))
            .collect::<Vec<_>>();
        let cards = self.card_service.get_cards(card_ids).await?;

        Ok(BatchGetCardsSuccessResponse {
            cards: cards
                .into_iter()
                .map(|card| {
                    let card_id = card.card_id();
                    Ok(CardData {
                        card_id: Some(card_id.0.into()),
                        card: golem_common::serialization::serialize(&card)?,
                    })
                })
                .collect::<Result<_, String>>()?,
        })
    }

    async fn create_runtime_card_internal(
        &self,
        request: CreateRuntimeCardRequest,
    ) -> Result<CreateRuntimeCardSuccessResponse, GrpcApiError> {
        let card_data = request
            .card
            .ok_or_else(|| invalid_runtime_card_request("missing card field"))?;
        let envelope_card_id = card_data
            .card_id
            .ok_or_else(|| invalid_runtime_card_request("missing card.card_id field"))?;
        let envelope_card_id = Uuid::from(envelope_card_id);
        let card: StoredCard = serde_json::from_slice(&card_data.card_json)
            .map_err(|error| invalid_runtime_card_request(format!("invalid card: {error}")))?;
        let provenance: CardManagedByRuntimeDerived =
            serde_json::from_slice(&request.provenance_json).map_err(|error| {
                invalid_runtime_card_request(format!("invalid provenance: {error}"))
            })?;

        if card.card_id().0 != envelope_card_id {
            return Err(invalid_runtime_card_request(
                "card.card_id does not match the serialized card",
            ));
        }

        let card = self
            .card_service
            .create_runtime_card(card, provenance, &AuthCtx::System)
            .await?;
        let card_id = card.card_id();
        Ok(CreateRuntimeCardSuccessResponse {
            card: Some(RuntimeCardData {
                card_id: Some(card_id.0.into()),
                card_json: serde_json::to_vec(&card).map_err(|error| error.to_string())?,
            }),
        })
    }

    async fn revoke_card_internal(
        &self,
        request: RevokeCardRequest,
    ) -> Result<RevokeCardSuccessResponse, GrpcApiError> {
        let card_id = request
            .card_id
            .ok_or_else(|| invalid_runtime_card_request("missing card_id field"))?;
        let revoked_card_ids = match self
            .card_service
            .revoke_card(CardId(card_id.into()), &AuthCtx::System)
            .await
        {
            Ok(card_ids) => card_ids,
            Err(CardError::ConcurrentModification) => {
                return Err(GrpcApiError::AlreadyExists(ErrorBody {
                    error: CardError::ConcurrentModification.to_string(),
                    code: api::error_code::CONCURRENT_UPDATE.to_string(),
                    cause: None,
                }));
            }
            Err(error) => return Err(error.into()),
        };

        Ok(RevokeCardSuccessResponse {
            revoked_card_ids: revoked_card_ids
                .into_iter()
                .map(|card_id| card_id.0.into())
                .collect(),
        })
    }

    async fn download_component_internal(
        &self,
        request: DownloadComponentRequest,
    ) -> Result<BoxStream<'static, Result<Vec<u8>, anyhow::Error>>, GrpcApiError> {
        let component_id: ComponentId = request
            .component_id
            .ok_or("missing component_id field")?
            .try_into()?;

        let revision: ComponentRevision = request.revision.try_into()?;

        let result = self
            .component_service
            .download_internal_component_wasm(component_id, revision, &AuthCtx::System)
            .await?;
        Ok(result)
    }

    async fn get_component_metadata_internal(
        &self,
        request: GetComponentMetadataRequest,
    ) -> Result<GetComponentMetadataSuccessResponse, GrpcApiError> {
        let component_id: ComponentId = request
            .component_id
            .ok_or("missing component_id field")?
            .try_into()?;

        let revision: ComponentRevision = request.revision.try_into()?;

        let component = self
            .component_service
            .get_internal_component_revision(component_id, revision, &AuthCtx::System)
            .await?;

        Ok(GetComponentMetadataSuccessResponse {
            component: Some(component.try_into()?),
        })
    }

    async fn get_deployed_component_metadata_internal(
        &self,
        request: GetDeployedComponentMetadataRequest,
    ) -> Result<GetDeployedComponentMetadataSuccessResponse, GrpcApiError> {
        let component_id: ComponentId = request
            .component_id
            .ok_or("missing component_id field")?
            .try_into()?;

        let component = self
            .component_service
            .get_deployed_component(component_id, &AuthCtx::System)
            .await?;

        Ok(GetDeployedComponentMetadataSuccessResponse {
            component: Some(component.try_into()?),
        })
    }

    async fn get_all_deployed_component_revisions_internal(
        &self,
        request: GetAllDeployedComponentRevisionsRequest,
    ) -> Result<GetAllDeployedComponentRevisionsSuccessResponse, GrpcApiError> {
        let component_id: ComponentId = request
            .component_id
            .ok_or("missing component_id field")?
            .try_into()?;

        let components = self
            .component_service
            .get_all_deployed_component_versions(component_id, &AuthCtx::System)
            .await?;

        Ok(GetAllDeployedComponentRevisionsSuccessResponse {
            components: components
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
        })
    }

    async fn resolve_component_internal(
        &self,
        request: ResolveComponentRequest,
    ) -> Result<ResolveComponentSuccessResponse, GrpcApiError> {
        let component_reference = request.component_slug;

        let resolving_account_id: AccountId = request
            .resolving_account_id
            .ok_or("missing resolving_account_id field")?
            .try_into()?;

        let resolving_application_id: ApplicationId = request
            .resolving_application_id
            .ok_or("missing resolving_application_id field")?
            .try_into()?;

        let resolving_environment_id: EnvironmentId = request
            .resolving_environment_id
            .ok_or("missing resolving_environment_id field")?
            .try_into()?;

        let component = self
            .component_resolver_service
            .resolve_deployed_component(
                component_reference,
                resolving_environment_id,
                resolving_application_id,
                resolving_account_id,
                &AuthCtx::System,
            )
            .await?;

        Ok(ResolveComponentSuccessResponse {
            component: Some(component.try_into()?),
        })
    }

    async fn get_all_agent_types_internal(
        &self,
        request: GetAllAgentTypesRequest,
    ) -> Result<GetAllAgentTypesSuccessResponse, GrpcApiError> {
        let environment_id: EnvironmentId = request
            .environment_id
            .ok_or("missing environment_id field")?
            .try_into()?;

        let component_id: ComponentId = request
            .component_id
            .ok_or("missing component_id field")?
            .try_into()?;

        let component_revision: ComponentRevision = request.component_revision.try_into()?;

        let agent_types = self
            .deployment_service
            .list_latest_deployed_agent_types_by_component_revision(
                environment_id,
                component_id,
                component_revision,
            )
            .await?;

        Ok(GetAllAgentTypesSuccessResponse {
            agent_types: agent_types
                .into_iter()
                .map(|at| RegisteredAgentType::from(at).into())
                .collect(),
        })
    }

    async fn get_agent_type_internal(
        &self,
        request: GetAgentTypeRequest,
    ) -> Result<GetAgentTypeSuccessResponse, GrpcApiError> {
        let environment_id: EnvironmentId = request
            .environment_id
            .ok_or("missing environment_id field")?
            .try_into()?;

        let component_id: ComponentId = request
            .component_id
            .ok_or("missing component_id field")?
            .try_into()?;

        let component_revision: ComponentRevision = request.component_revision.try_into()?;

        let agent_type_name = AgentTypeName(request.agent_type);

        let agent_type = self
            .deployment_service
            .get_latest_deployed_agent_type_by_component_revision(
                environment_id,
                component_id,
                component_revision,
                &agent_type_name,
            )
            .await?;

        Ok(GetAgentTypeSuccessResponse {
            agent_type: Some(RegisteredAgentType::from(agent_type).into()),
        })
    }

    async fn get_tool_deployment_state_internal(
        &self,
        request: GetToolDeploymentStateRequest,
    ) -> Result<GetToolDeploymentStateSuccessResponse, GrpcApiError> {
        let environment_id: EnvironmentId = request
            .environment_id
            .ok_or("missing environment_id field")?
            .try_into()?;
        let component_id: ComponentId = request
            .component_id
            .ok_or("missing component_id field")?
            .try_into()?;
        let component_revision: ComponentRevision = request.component_revision.try_into()?;

        let tool_deployment = self
            .deployment_service
            .get_active_tool_deployment_state_by_component_revision(
                environment_id,
                component_id,
                component_revision,
            )
            .await?;

        Ok(GetToolDeploymentStateSuccessResponse {
            tool_deployment: tool_deployment.map(Into::into),
        })
    }

    async fn get_tool_deployment_state_at_revision_internal(
        &self,
        request: GetToolDeploymentStateAtRevisionRequest,
    ) -> Result<GetToolDeploymentStateSuccessResponse, GrpcApiError> {
        let environment_id: EnvironmentId = request
            .environment_id
            .ok_or("missing environment_id field")?
            .try_into()?;
        let deployment_revision: DeploymentRevision = request.deployment_revision.try_into()?;

        let tool_deployment = self
            .deployment_service
            .get_tool_deployment_state_at_revision(environment_id, deployment_revision)
            .await?;

        Ok(GetToolDeploymentStateSuccessResponse {
            tool_deployment: tool_deployment.map(Into::into),
        })
    }

    async fn get_active_routes_for_domain_internal(
        &self,
        request: GetActiveRoutesForDomainRequest,
    ) -> Result<GetActiveRoutesForDomainSuccessResponse, GrpcApiError> {
        let domain: Domain = Domain(request.domain);

        let compiled_routes = self
            .deployed_routes_service
            .get_currently_active_compiled_routes(&domain)
            .await?;

        Ok(GetActiveRoutesForDomainSuccessResponse {
            compiled_routes: Some(compiled_routes.into()),
        })
    }

    async fn get_active_mcp_routes_for_domain_internal(
        &self,
        request: GetActiveMcpForDomainRequest,
    ) -> Result<GetActiveMcpForDomainSuccessResponse, GrpcApiError> {
        let domain: Domain = Domain(request.domain);

        let compiled_mcp = self
            .deployed_mcp_service
            .get_currently_active_mcp(&domain)
            .await?;

        Ok(GetActiveMcpForDomainSuccessResponse {
            compiled_mcp: Some(golem_api_grpc::proto::golem::mcp::CompiledMcp::from(
                compiled_mcp,
            )),
        })
    }

    async fn get_agent_deployments_internal(
        &self,
        request: GetCurrentEnvironmentStateRequest,
    ) -> Result<GetCurrentEnvironmentStateSuccessResponse, GrpcApiError> {
        let environment_id: EnvironmentId = request
            .environment_id
            .ok_or("missing environment_id field")?
            .try_into()?;

        let environment_state = self
            .environment_state_service
            .get_environment_state(environment_id)
            .await?;

        Ok(GetCurrentEnvironmentStateSuccessResponse {
            environment_state: Some(environment_state.try_into()?),
        })
    }

    async fn get_environment_owner_internal(
        &self,
        request: GetEnvironmentOwnerRequest,
    ) -> Result<GetEnvironmentOwnerSuccessResponse, GrpcApiError> {
        let environment_id = request
            .environment_id
            .ok_or("missing environment_id field")?
            .try_into()?;
        let environment = self
            .environment_service
            .get_unchecked(environment_id)
            .await?;
        Ok(GetEnvironmentOwnerSuccessResponse {
            account: environment.owner_account_email.to_string(),
            application: environment.application_name.to_string(),
            environment: environment.name.to_string(),
            account_id: Some(environment.owner_account_id.into()),
            application_id: Some(environment.application_id.into()),
        })
    }

    async fn get_agent_secret_revision_internal(
        &self,
        request: GetAgentSecretRevisionRequest,
    ) -> Result<GetAgentSecretRevisionSuccessResponse, GrpcApiError> {
        use golem_api_grpc::proto::golem::registry::AgentSecretReadMode as ProtoReadMode;
        use golem_api_grpc::proto::golem::registry::v1::get_agent_secret_revision_request::Revision;
        let invalid_request = |error: String| {
            GrpcApiError::BadRequest(ErrorsBody {
                code: api::error_code::VALIDATION_ERROR.to_string(),
                errors: vec![error],
                cause: None,
            })
        };
        let environment_id: EnvironmentId = request
            .environment_id
            .ok_or("missing environment_id field")?
            .try_into()?;
        let owner = AgentSecretOwner::try_from(
            request
                .owner
                .ok_or_else(|| invalid_request("missing owner field".to_string()))?,
        )
        .map_err(invalid_request)?;
        let selector = match request
            .revision
            .ok_or_else(|| invalid_request("missing revision field".to_string()))?
        {
            Revision::Fixed(revision) => AgentSecretRevisionSelector::Fixed(
                AgentSecretRevision::new(revision)
                    .map_err(|err| invalid_request(err.to_string()))?,
            ),
            Revision::Current(()) => AgentSecretRevisionSelector::Current,
        };
        let mode = match ProtoReadMode::try_from(request.mode) {
            Ok(ProtoReadMode::Live) => AgentSecretReadMode::Live,
            Ok(ProtoReadMode::Historical) => AgentSecretReadMode::Historical,
            _ => return Err(invalid_request("invalid secret read mode".to_string())),
        };
        let agent_secret_id = AgentSecretId(
            request
                .agent_secret_id
                .ok_or("missing agent_secret_id field")?
                .into(),
        );
        let path = CanonicalAgentSecretPath(request.path);

        let agent_secret = self
            .environment_state_service
            .get_agent_secret_revision(environment_id, owner, agent_secret_id, path, selector, mode)
            .await?;

        Ok(GetAgentSecretRevisionSuccessResponse {
            agent_secret: agent_secret.map(TryInto::try_into).transpose()?,
        })
    }

    async fn report_agent_secret_unauthorized_internal(
        &self,
        request: ReportAgentSecretUnauthorizedRequest,
    ) -> Result<EmptySuccessResponse, GrpcApiError> {
        let agent_secret_id = AgentSecretId(
            request
                .agent_secret_id
                .ok_or("missing agent_secret_id field")?
                .into(),
        );
        let revision = AgentSecretRevision::try_from(request.revision)?;
        let grant_generation = request
            .grant_generation
            .ok_or("missing grant_generation field")?
            .into();
        self.environment_state_service
            .report_agent_secret_unauthorized(agent_secret_id, revision, grant_generation)
            .await?;
        Ok(EmptySuccessResponse {})
    }

    async fn get_resource_definition_by_id_internal(
        &self,
        request: GetResourceDefinitionByIdRequest,
    ) -> Result<GetResourceDefinitionByIdSuccessResponse, GrpcApiError> {
        let resource_definition_id: ResourceDefinitionId = request
            .resource_definition_id
            .ok_or("missing resource_definition_id field")?
            .try_into()?;

        let resource_definition = self
            .resource_definition_service
            .get(resource_definition_id, &AuthCtx::system())
            .await?;

        Ok(GetResourceDefinitionByIdSuccessResponse {
            resource_definition: Some(resource_definition.into()),
        })
    }

    async fn get_resource_definition_by_name_internal(
        &self,
        request: GetResourceDefinitionByNameRequest,
    ) -> Result<GetResourceDefinitionByNameSuccessResponse, GrpcApiError> {
        let environment_id: EnvironmentId = request
            .environment_id
            .ok_or("missing environment_id field")?
            .try_into()?;

        let resource_name = ResourceName(request.name);

        let resource_definition = self
            .resource_definition_service
            .get_in_environment(environment_id, &resource_name, &AuthCtx::system())
            .await?;

        Ok(GetResourceDefinitionByNameSuccessResponse {
            resource_definition: Some(resource_definition.into()),
        })
    }

    async fn authorize_environment_internal(
        &self,
        request: AuthorizeEnvironmentRequest,
    ) -> Result<golem_schema::proto::golem::common::Empty, GrpcApiError> {
        let environment_id = request
            .environment_id
            .ok_or("missing environment_id field")?
            .try_into()?;
        let auth_ctx = request
            .auth_ctx
            .ok_or("missing auth_ctx field")?
            .try_into()?;
        self.deployment_service
            .authorize_environment(environment_id, &auth_ctx)
            .await?;
        Ok(golem_schema::proto::golem::common::Empty {})
    }

    async fn resolve_agent_type_name_internal(
        &self,
        request: ResolveAgentTypeNameRequest,
    ) -> Result<ResolveAgentTypeNameSuccessResponse, GrpcApiError> {
        let environment_id = request
            .environment_id
            .ok_or("missing environment_id field")?
            .try_into()?;
        let agent_types = self
            .deployment_service
            .list_retained_agent_types(environment_id, &AgentTypeName(request.agent_type_name))
            .await?;
        Ok(ResolveAgentTypeNameSuccessResponse {
            agent_types: agent_types
                .into_iter()
                .map(|agent_type| RegisteredAgentType::from(agent_type).into())
                .collect(),
        })
    }

    async fn resolve_tool_type_id_internal(
        &self,
        request: ResolveToolTypeIdRequest,
    ) -> Result<ResolveToolTypeIdSuccessResponse, GrpcApiError> {
        let environment_id = request
            .environment_id
            .ok_or("missing environment_id field")?
            .try_into()?;
        let tool_name = golem_common::model::tool::ToolName::try_from(request.tool_name)?;
        let type_id = self
            .deployment_service
            .resolve_tool_type_id(environment_id, &tool_name)
            .await?;
        Ok(ResolveToolTypeIdSuccessResponse {
            type_id: type_id.map(|id| id.get()),
        })
    }

    async fn resolve_type_id_internal(
        &self,
        request: ResolveTypeIdRequest,
    ) -> Result<ResolveTypeIdSuccessResponse, GrpcApiError> {
        let environment_id: EnvironmentId = request
            .environment_id
            .ok_or("missing environment_id field")?
            .try_into()?;
        let type_id = TypeId::try_from(request.type_id)?;

        let Some((kind, name)) = self
            .deployment_service
            .resolve_type_id(environment_id, type_id)
            .await?
        else {
            return Ok(ResolveTypeIdSuccessResponse { resolved: None });
        };

        let implemented_by = match kind {
            TypeIdKind::AgentType => match self
                .deployment_service
                .get_deployed_agent_type(environment_id, &AgentTypeName(name.clone()))
                .await
            {
                Ok(deployed) => Some(deployed.implemented_by.into()),
                Err(DeploymentError::AgentTypeNotFound(_)) => None,
                Err(error) => return Err(error.into()),
            },
            TypeIdKind::Tool => None,
        };

        Ok(ResolveTypeIdSuccessResponse {
            resolved: Some(ResolvedTypeId {
                kind: golem_api_grpc::proto::golem::registry::v1::TypeIdKind::from(kind).into(),
                name,
                implemented_by,
            }),
        })
    }

    async fn get_deployed_agent_type_internal(
        &self,
        request: GetDeployedAgentTypeRequest,
    ) -> Result<GetDeployedAgentTypeSuccessResponse, GrpcApiError> {
        let environment_id: EnvironmentId = request
            .environment_id
            .ok_or("missing environment_id field")?
            .try_into()?;

        let agent_type = match self
            .deployment_service
            .get_deployed_agent_type(environment_id, &AgentTypeName(request.agent_type_name))
            .await
        {
            Ok(deployed) => Some(RegisteredAgentType::from(deployed).into()),
            Err(DeploymentError::AgentTypeNotFound(_)) => None,
            Err(error) => return Err(error.into()),
        };

        Ok(GetDeployedAgentTypeSuccessResponse { agent_type })
    }

    async fn resolve_agent_type_by_names_internal(
        &self,
        request: ResolveAgentTypeByNamesRequest,
    ) -> Result<ResolveAgentTypeByNamesSuccessResponse, GrpcApiError> {
        let auth_ctx: AuthCtx = request
            .auth_ctx
            .ok_or("missing auth_ctx field")?
            .try_into()?;
        let app_name = ApplicationName(request.app_name);
        let environment_name = EnvironmentName(request.environment_name);
        let agent_type_name = AgentTypeName(request.agent_type_name);
        let deployment_revision = request
            .deployment_revision
            .map(DeploymentRevision::try_from)
            .transpose()
            .map_err(|e: String| e)?;

        let resolved = self
            .deployment_service
            .resolve_agent_type_by_names(
                &app_name,
                &environment_name,
                &agent_type_name,
                deployment_revision,
                request.owner_account_email.as_deref(),
                &auth_ctx,
            )
            .await?;

        Ok(ResolveAgentTypeByNamesSuccessResponse {
            agent_type: Some(resolved.registered_agent_type.into()),
            environment_id: Some(resolved.environment_id.into()),
            deployment_revision: resolved.deployment_revision.get(),
            current_deployment_revision: resolved.current_deployment_revision.map(|r| r.get()),
        })
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl golem_api_grpc::proto::golem::registry::v1::registry_service_server::RegistryService
    for RegistryServiceGrpcApi
{
    async fn authenticate_token(
        &self,
        request: Request<AuthenticateTokenRequest>,
    ) -> Result<Response<AuthenticateTokenResponse>, tonic::Status> {
        let record = recorded_grpc_api_request!("authenticate_token",);

        let response = match self
            .authenticate_token_internal(request.into_inner())
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => authenticate_token_response::Result::Success(result),
            Err(error) => authenticate_token_response::Result::Error(error.into()),
        };

        Ok(Response::new(AuthenticateTokenResponse {
            result: Some(response),
        }))
    }

    async fn get_golem_issuer(
        &self,
        _request: Request<GetGolemIssuerRequest>,
    ) -> Result<Response<GetGolemIssuerResponse>, tonic::Status> {
        let response = get_golem_issuer_response::Result::Success(GetGolemIssuerSuccessResponse {
            golem_issuer: self.golem_issuer.to_string(),
        });

        Ok(Response::new(GetGolemIssuerResponse {
            result: Some(response),
        }))
    }

    async fn get_resource_limits(
        &self,
        request: Request<GetResourceLimitsRequest>,
    ) -> Result<Response<GetResourceLimitsResponse>, tonic::Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "get_resource_limits",
            account_id = AccountId::render_proto(request.account_id)
        );

        let response = match self
            .get_resource_limits_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => get_resource_limits_response::Result::Success(result),
            Err(error) => get_resource_limits_response::Result::Error(error.into()),
        };

        Ok(Response::new(GetResourceLimitsResponse {
            result: Some(response),
        }))
    }

    async fn update_worker_connection_limit(
        &self,
        request: Request<UpdateWorkerConnectionLimitRequest>,
    ) -> Result<Response<UpdateWorkerConnectionLimitResponse>, tonic::Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "update_worker_connection_limit",
            account_id = AccountId::render_proto(request.account_id)
        );

        let response = match self
            .update_worker_connection_limit_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => update_worker_connection_limit_response::Result::Success(result),
            Err(error) => update_worker_connection_limit_response::Result::Error(error.into()),
        };

        Ok(Response::new(UpdateWorkerConnectionLimitResponse {
            result: Some(response),
        }))
    }

    async fn batch_update_resource_usage(
        &self,
        request: Request<BatchUpdateResourceUsageRequest>,
    ) -> Result<Response<BatchUpdateResourceUsageResponse>, tonic::Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!("batch_update_resource_usage",);

        let response = match self
            .batch_update_resource_usage_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => batch_update_resource_usage_response::Result::Success(result),
            Err(error) => batch_update_resource_usage_response::Result::Error(error.into()),
        };

        Ok(Response::new(BatchUpdateResourceUsageResponse {
            result: Some(response),
        }))
    }

    async fn batch_get_existing_cards(
        &self,
        request: Request<BatchGetExistingCardsRequest>,
    ) -> Result<Response<BatchGetExistingCardsResponse>, tonic::Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!("batch_get_existing_cards",);

        let response = match self
            .batch_get_existing_cards_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => batch_get_existing_cards_response::Result::Success(result),
            Err(error) => batch_get_existing_cards_response::Result::Error(error.into()),
        };

        Ok(Response::new(BatchGetExistingCardsResponse {
            result: Some(response),
        }))
    }

    async fn batch_get_cards(
        &self,
        request: Request<BatchGetCardsRequest>,
    ) -> Result<Response<BatchGetCardsResponse>, tonic::Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!("batch_get_cards",);

        let response = match self
            .batch_get_cards_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => batch_get_cards_response::Result::Success(result),
            Err(error) => batch_get_cards_response::Result::Error(error.into()),
        };

        Ok(Response::new(BatchGetCardsResponse {
            result: Some(response),
        }))
    }

    async fn create_runtime_card(
        &self,
        request: Request<CreateRuntimeCardRequest>,
    ) -> Result<Response<CreateRuntimeCardResponse>, tonic::Status> {
        let request = request.into_inner();
        let card_id = request
            .card
            .as_ref()
            .and_then(|card| card.card_id)
            .map(Uuid::from);
        let record = recorded_grpc_api_request!(
            "create_runtime_card",
            card_id = card_id.map(|id| id.to_string()).unwrap_or_default()
        );

        let response = match self
            .create_runtime_card_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => create_runtime_card_response::Result::Success(result),
            Err(error) => create_runtime_card_response::Result::Error(error.into()),
        };

        Ok(Response::new(CreateRuntimeCardResponse {
            result: Some(response),
        }))
    }

    async fn revoke_card(
        &self,
        request: Request<RevokeCardRequest>,
    ) -> Result<Response<RevokeCardResponse>, tonic::Status> {
        let request = request.into_inner();
        let card_id = request.card_id.map(Uuid::from);
        let record = recorded_grpc_api_request!(
            "revoke_card",
            card_id = card_id.map(|id| id.to_string()).unwrap_or_default()
        );

        let response = match self
            .revoke_card_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|result| record.result(result))
        {
            Ok(result) => revoke_card_response::Result::Success(result),
            Err(error) => revoke_card_response::Result::Error(error.into()),
        };

        Ok(Response::new(RevokeCardResponse {
            result: Some(response),
        }))
    }

    type DownloadComponentStream =
        BoxStream<'static, Result<DownloadComponentResponse, tonic::Status>>;

    async fn download_component(
        &self,
        request: Request<DownloadComponentRequest>,
    ) -> Result<Response<Self::DownloadComponentStream>, tonic::Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "download_component",
            component_id = ComponentId::render_proto(request.component_id)
        );
        let stream: Self::DownloadComponentStream = match self
            .download_component_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(response) => {
                let stream = response.map(|content| {
                    let res = match content {
                        Ok(content) => DownloadComponentResponse {
                            result: Some(download_component_response::Result::SuccessChunk(
                                content,
                            )),
                        },
                        Err(_) => DownloadComponentResponse {
                            result: Some(download_component_response::Result::Error(
                                internal_error("Internal error: {e}"),
                            )),
                        },
                    };
                    Ok(res)
                });
                Box::pin(stream)
            }
            Err(err) => {
                let response = DownloadComponentResponse {
                    result: Some(download_component_response::Result::Error(err.into())),
                };
                Box::pin(tokio_stream::iter([Ok(response)]))
            }
        };

        Ok(Response::new(stream))
    }

    async fn get_component_metadata(
        &self,
        request: Request<GetComponentMetadataRequest>,
    ) -> Result<Response<GetComponentMetadataResponse>, tonic::Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "get_component_metadata",
            component_id = ComponentId::render_proto(request.component_id),
            revision = request.revision
        );

        let response = match self
            .get_component_metadata_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => get_component_metadata_response::Result::Success(result),
            Err(error) => get_component_metadata_response::Result::Error(error.into()),
        };

        Ok(Response::new(GetComponentMetadataResponse {
            result: Some(response),
        }))
    }

    async fn get_deployed_component_metadata(
        &self,
        request: Request<GetDeployedComponentMetadataRequest>,
    ) -> Result<Response<GetDeployedComponentMetadataResponse>, tonic::Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "get_deployed_component_metadata",
            component_id = ComponentId::render_proto(request.component_id)
        );

        let response = match self
            .get_deployed_component_metadata_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => get_deployed_component_metadata_response::Result::Success(result),
            Err(error) => get_deployed_component_metadata_response::Result::Error(error.into()),
        };

        Ok(Response::new(GetDeployedComponentMetadataResponse {
            result: Some(response),
        }))
    }

    async fn get_all_deployed_component_revisions(
        &self,
        request: Request<GetAllDeployedComponentRevisionsRequest>,
    ) -> Result<Response<GetAllDeployedComponentRevisionsResponse>, tonic::Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "get_all_deployed_component_revisions",
            component_id = ComponentId::render_proto(request.component_id)
        );

        let response = match self
            .get_all_deployed_component_revisions_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => get_all_deployed_component_revisions_response::Result::Success(result),
            Err(error) => {
                get_all_deployed_component_revisions_response::Result::Error(error.into())
            }
        };

        Ok(Response::new(GetAllDeployedComponentRevisionsResponse {
            result: Some(response),
        }))
    }

    async fn resolve_component(
        &self,
        request: Request<ResolveComponentRequest>,
    ) -> Result<Response<ResolveComponentResponse>, tonic::Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "resolve_component",
            component_slug = &request.component_slug,
            account_id = AccountId::render_proto(request.resolving_account_id),
            application_id = ApplicationId::render_proto(request.resolving_application_id),
            environment_id = EnvironmentId::render_proto(request.resolving_environment_id)
        );

        let response = match self
            .resolve_component_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => resolve_component_response::Result::Success(result),
            Err(error) => resolve_component_response::Result::Error(error.into()),
        };

        Ok(Response::new(ResolveComponentResponse {
            result: Some(response),
        }))
    }

    async fn get_all_agent_types(
        &self,
        request: Request<GetAllAgentTypesRequest>,
    ) -> Result<Response<GetAllAgentTypesResponse>, tonic::Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "get_all_agent_types",
            environment_id = EnvironmentId::render_proto(request.environment_id)
        );

        let response = match self
            .get_all_agent_types_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => get_all_agent_types_response::Result::Success(result),
            Err(error) => get_all_agent_types_response::Result::Error(error.into()),
        };

        Ok(Response::new(GetAllAgentTypesResponse {
            result: Some(response),
        }))
    }

    async fn get_agent_type(
        &self,
        request: Request<GetAgentTypeRequest>,
    ) -> Result<Response<GetAgentTypeResponse>, tonic::Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "get_agent_type",
            environment_id = EnvironmentId::render_proto(request.environment_id),
            agent_type = &request.agent_type
        );

        let response = match self
            .get_agent_type_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => get_agent_type_response::Result::Success(result),
            Err(error) => get_agent_type_response::Result::Error(error.into()),
        };

        Ok(Response::new(GetAgentTypeResponse {
            result: Some(response),
        }))
    }

    async fn get_tool_deployment_state(
        &self,
        request: Request<GetToolDeploymentStateRequest>,
    ) -> Result<Response<GetToolDeploymentStateResponse>, tonic::Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "get_tool_deployment_state",
            environment_id = EnvironmentId::render_proto(request.environment_id),
            component_id = ComponentId::render_proto(request.component_id),
            component_revision = request.component_revision,
        );

        let response = match self
            .get_tool_deployment_state_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => get_tool_deployment_state_response::Result::Success(result),
            Err(error) => get_tool_deployment_state_response::Result::Error(error.into()),
        };

        Ok(Response::new(GetToolDeploymentStateResponse {
            result: Some(response),
        }))
    }

    async fn get_tool_deployment_state_at_revision(
        &self,
        request: Request<GetToolDeploymentStateAtRevisionRequest>,
    ) -> Result<Response<GetToolDeploymentStateResponse>, tonic::Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "get_tool_deployment_state_at_revision",
            environment_id = EnvironmentId::render_proto(request.environment_id),
            deployment_revision = request.deployment_revision,
        );

        let response = match self
            .get_tool_deployment_state_at_revision_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => get_tool_deployment_state_response::Result::Success(result),
            Err(error) => get_tool_deployment_state_response::Result::Error(error.into()),
        };

        Ok(Response::new(GetToolDeploymentStateResponse {
            result: Some(response),
        }))
    }

    async fn get_mcp_runtime_credential(
        &self,
        request: Request<GetMcpRuntimeCredentialRequest>,
    ) -> Result<Response<GetMcpRuntimeCredentialResponse>, Status> {
        let record = recorded_grpc_api_request!("get_mcp_runtime_credential",);
        let result = match self
            .get_mcp_runtime_credential_internal(request.into_inner())
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(value) => get_mcp_runtime_credential_response::Result::Success(value),
            Err(error) => get_mcp_runtime_credential_response::Result::Error(error.into()),
        };
        Ok(Response::new(GetMcpRuntimeCredentialResponse {
            result: Some(result),
        }))
    }

    async fn report_mcp_resource_unauthorized(
        &self,
        request: Request<ReportMcpResourceUnauthorizedRequest>,
    ) -> Result<Response<ReportMcpResourceUnauthorizedResponse>, Status> {
        let record = recorded_grpc_api_request!("report_mcp_resource_unauthorized",);
        let result = match self
            .report_mcp_resource_unauthorized_internal(request.into_inner())
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(value) => report_mcp_resource_unauthorized_response::Result::Success(value),
            Err(error) => report_mcp_resource_unauthorized_response::Result::Error(error.into()),
        };
        Ok(Response::new(ReportMcpResourceUnauthorizedResponse {
            result: Some(result),
        }))
    }

    async fn resolve_mcp_import(
        &self,
        request: Request<ResolveMcpImportRequest>,
    ) -> Result<Response<ResolveMcpImportResponse>, Status> {
        let record = recorded_grpc_api_request!("resolve_mcp_import",);
        let result = match self
            .resolve_mcp_import_internal(request.into_inner())
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(value) => resolve_mcp_import_response::Result::ObservationJson(value),
            Err(error) => resolve_mcp_import_response::Result::Error(error.into()),
        };
        Ok(Response::new(ResolveMcpImportResponse {
            result: Some(result),
        }))
    }

    async fn resolve_agent_type_by_names(
        &self,
        request: Request<ResolveAgentTypeByNamesRequest>,
    ) -> Result<Response<ResolveAgentTypeByNamesResponse>, Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "resolve_agent_type_by_names",
            app_name = &request.app_name,
            environment_name = &request.environment_name,
            agent_type_name = &request.agent_type_name,
        );

        let response = match self
            .resolve_agent_type_by_names_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => resolve_agent_type_by_names_response::Result::Success(result),
            Err(error) => resolve_agent_type_by_names_response::Result::Error(error.into()),
        };

        Ok(Response::new(ResolveAgentTypeByNamesResponse {
            result: Some(response),
        }))
    }

    async fn authorize_environment(
        &self,
        request: Request<AuthorizeEnvironmentRequest>,
    ) -> Result<Response<AuthorizeEnvironmentResponse>, Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "authorize_environment",
            environment_id = EnvironmentId::render_proto(request.environment_id),
        );
        let response = match self
            .authorize_environment_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => authorize_environment_response::Result::Success(result),
            Err(error) => authorize_environment_response::Result::Error(error.into()),
        };
        Ok(Response::new(AuthorizeEnvironmentResponse {
            result: Some(response),
        }))
    }

    async fn record_audit(
        &self,
        request: Request<RecordAuditRequest>,
    ) -> Result<Response<RecordAuditResponse>, Status> {
        let record = recorded_grpc_api_request!("record_audit",);
        let result = match self
            .record_audit_internal(request.into_inner())
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(value) => record_audit_response::Result::Success(value),
            Err(error) => record_audit_response::Result::Error(error.into()),
        };
        Ok(Response::new(RecordAuditResponse {
            result: Some(result),
        }))
    }

    async fn resolve_agent_type_name(
        &self,
        request: Request<ResolveAgentTypeNameRequest>,
    ) -> Result<Response<ResolveAgentTypeNameResponse>, Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "resolve_agent_type_name",
            environment_id = EnvironmentId::render_proto(request.environment_id),
            agent_type = %request.agent_type_name,
        );
        let response = match self
            .resolve_agent_type_name_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|result| record.result(result))
        {
            Ok(result) => resolve_agent_type_name_response::Result::Success(result),
            Err(error) => resolve_agent_type_name_response::Result::Error(error.into()),
        };
        Ok(Response::new(ResolveAgentTypeNameResponse {
            result: Some(response),
        }))
    }

    async fn resolve_type_id(
        &self,
        request: Request<ResolveTypeIdRequest>,
    ) -> Result<Response<ResolveTypeIdResponse>, Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "resolve_type_id",
            environment_id = EnvironmentId::render_proto(request.environment_id),
            type_id = request.type_id,
        );

        let response = match self
            .resolve_type_id_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => resolve_type_id_response::Result::Success(result),
            Err(error) => resolve_type_id_response::Result::Error(error.into()),
        };

        Ok(Response::new(ResolveTypeIdResponse {
            result: Some(response),
        }))
    }

    async fn resolve_tool_type_id(
        &self,
        request: Request<ResolveToolTypeIdRequest>,
    ) -> Result<Response<ResolveToolTypeIdResponse>, Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "resolve_tool_type_id",
            environment_id = EnvironmentId::render_proto(request.environment_id),
            tool_name = request.tool_name,
        );
        let response = match self
            .resolve_tool_type_id_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => resolve_tool_type_id_response::Result::Success(result),
            Err(error) => resolve_tool_type_id_response::Result::Error(error.into()),
        };
        Ok(Response::new(ResolveToolTypeIdResponse {
            result: Some(response),
        }))
    }

    async fn allocate_imported_tool_type_id(
        &self,
        request: Request<AllocateImportedToolTypeIdRequest>,
    ) -> Result<Response<AllocateImportedToolTypeIdResponse>, Status> {
        use golem_service_base::model::auth::tool_invocation::ToolTypeIdAllocation;
        let record = recorded_grpc_api_request!("allocate_imported_tool_type_id",);
        let result = self
            .allocate_imported_tool_type_id_internal(request.into_inner())
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r));
        let result = match result {
            Ok(ToolTypeIdAllocation::Allowed(id)) => {
                allocate_imported_tool_type_id_response::Result::AllowedTypeId(id.get())
            }
            Ok(ToolTypeIdAllocation::Denied(id)) => {
                allocate_imported_tool_type_id_response::Result::DeniedTypeId(id.get())
            }
            Err(error) => allocate_imported_tool_type_id_response::Result::Error(error.into()),
        };
        Ok(Response::new(AllocateImportedToolTypeIdResponse {
            result: Some(result),
        }))
    }

    async fn get_deployed_agent_type(
        &self,
        request: Request<GetDeployedAgentTypeRequest>,
    ) -> Result<Response<GetDeployedAgentTypeResponse>, Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "get_deployed_agent_type",
            environment_id = EnvironmentId::render_proto(request.environment_id),
            agent_type_name = &request.agent_type_name,
        );

        let response = match self
            .get_deployed_agent_type_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => get_deployed_agent_type_response::Result::Success(result),
            Err(error) => get_deployed_agent_type_response::Result::Error(error.into()),
        };

        Ok(Response::new(GetDeployedAgentTypeResponse {
            result: Some(response),
        }))
    }

    async fn get_active_routes_for_domain(
        &self,
        request: Request<GetActiveRoutesForDomainRequest>,
    ) -> Result<Response<GetActiveRoutesForDomainResponse>, tonic::Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "get_active_routes_for_domain",
            get_active_routes_for_domain = request.domain,
        );

        let response = match self
            .get_active_routes_for_domain_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => get_active_routes_for_domain_response::Result::Success(result),
            Err(error) => get_active_routes_for_domain_response::Result::Error(error.into()),
        };

        Ok(Response::new(GetActiveRoutesForDomainResponse {
            result: Some(response),
        }))
    }

    async fn get_active_mcp_for_domain(
        &self,
        request: Request<GetActiveMcpForDomainRequest>,
    ) -> Result<Response<GetActiveMcpForDomainResponse>, Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "get_active_mcp_for_domain",
            get_active_mcp_for_domain = request.domain,
        );

        let response = match self
            .get_active_mcp_routes_for_domain_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => get_active_mcp_for_domain_response::Result::Success(result),
            Err(error) => get_active_mcp_for_domain_response::Result::Error(error.into()),
        };

        Ok(Response::new(GetActiveMcpForDomainResponse {
            result: Some(response),
        }))
    }

    async fn get_current_environment_state(
        &self,
        request: Request<GetCurrentEnvironmentStateRequest>,
    ) -> Result<Response<GetCurrentEnvironmentStateResponse>, tonic::Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "get_current_environment_state",
            environment_id = EnvironmentId::render_proto(request.environment_id),
        );

        let response = match self
            .get_agent_deployments_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => get_current_environment_state_response::Result::Success(result),
            Err(error) => get_current_environment_state_response::Result::Error(error.into()),
        };

        Ok(Response::new(GetCurrentEnvironmentStateResponse {
            result: Some(response),
        }))
    }

    async fn get_environment_owner(
        &self,
        request: Request<GetEnvironmentOwnerRequest>,
    ) -> Result<Response<GetEnvironmentOwnerResponse>, Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "get_environment_owner",
            environment_id = EnvironmentId::render_proto(request.environment_id),
        );
        let response = match self
            .get_environment_owner_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => get_environment_owner_response::Result::Success(result),
            Err(error) => get_environment_owner_response::Result::Error(error.into()),
        };
        Ok(Response::new(GetEnvironmentOwnerResponse {
            result: Some(response),
        }))
    }

    async fn get_agent_secret_revision(
        &self,
        request: Request<GetAgentSecretRevisionRequest>,
    ) -> Result<Response<GetAgentSecretRevisionResponse>, tonic::Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "get_agent_secret_revision",
            environment_id = EnvironmentId::render_proto(request.environment_id),
            path = request.path.join("."),
            revision = format!("{:?}", request.revision),
            mode = request.mode,
        );

        let response = match self
            .get_agent_secret_revision_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => get_agent_secret_revision_response::Result::Success(result),
            Err(error) => get_agent_secret_revision_response::Result::Error(error.into()),
        };

        Ok(Response::new(GetAgentSecretRevisionResponse {
            result: Some(response),
        }))
    }

    async fn report_agent_secret_unauthorized(
        &self,
        request: Request<ReportAgentSecretUnauthorizedRequest>,
    ) -> Result<Response<ReportAgentSecretUnauthorizedResponse>, tonic::Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "report_agent_secret_unauthorized",
            agent_secret_id = format!("{:?}", request.agent_secret_id.map(uuid::Uuid::from)),
            revision = request.revision,
        );

        let response = match self
            .report_agent_secret_unauthorized_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => report_agent_secret_unauthorized_response::Result::Success(result),
            Err(error) => report_agent_secret_unauthorized_response::Result::Error(error.into()),
        };

        Ok(Response::new(ReportAgentSecretUnauthorizedResponse {
            result: Some(response),
        }))
    }

    async fn get_resource_definition_by_id(
        &self,
        request: Request<GetResourceDefinitionByIdRequest>,
    ) -> Result<Response<GetResourceDefinitionByIdResponse>, tonic::Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "get_resource_definition_by_id",
            resource_definition_id =
                ResourceDefinitionId::render_proto(request.resource_definition_id),
        );

        let response = match self
            .get_resource_definition_by_id_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => get_resource_definition_by_id_response::Result::Success(result),
            Err(error) => get_resource_definition_by_id_response::Result::Error(error.into()),
        };

        Ok(Response::new(GetResourceDefinitionByIdResponse {
            result: Some(response),
        }))
    }

    async fn get_resource_definition_by_name(
        &self,
        request: Request<GetResourceDefinitionByNameRequest>,
    ) -> Result<Response<GetResourceDefinitionByNameResponse>, tonic::Status> {
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "get_resource_definition_by_name",
            environment_id = EnvironmentId::render_proto(request.environment_id),
        );

        let response = match self
            .get_resource_definition_by_name_internal(request)
            .instrument(record.span.clone())
            .await
            .apply(|r| record.result(r))
        {
            Ok(result) => get_resource_definition_by_name_response::Result::Success(result),
            Err(error) => get_resource_definition_by_name_response::Result::Error(error.into()),
        };

        Ok(Response::new(GetResourceDefinitionByNameResponse {
            result: Some(response),
        }))
    }

    type SubscribeRegistryInvalidationsStream = std::pin::Pin<
        Box<dyn futures::Stream<Item = Result<RegistryInvalidationEvent, tonic::Status>> + Send>,
    >;

    async fn subscribe_registry_invalidations(
        &self,
        request: Request<SubscribeRegistryInvalidationsRequest>,
    ) -> Result<Response<Self::SubscribeRegistryInvalidationsStream>, Status> {
        let last_seen = request.into_inner().last_seen_event_id;

        let stream = crate::services::registry_change_notifier::subscribe_registry_invalidations(
            self.registry_change_repo.clone(),
            self.registry_change_notifier.as_ref(),
            last_seen,
        );

        Ok(Response::new(Box::pin(stream)))
    }
}

fn internal_error(error: &str) -> RegistryServiceError {
    RegistryServiceError {
        error: Some(registry_service_error::Error::InternalError(
            golem_api_grpc::proto::golem::common::ErrorBody {
                error: error.to_string(),
                code: golem_common::base_model::api::error_code::INTERNAL_UNKNOWN.to_string(),
            },
        )),
    }
}

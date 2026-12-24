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

use super::agent_secret::DbAgentSecretRepo;
use super::card::DbCardRepo;
use super::model::BindFields;
use super::model::agent_secrets::AgentSecretRepoError;
use super::model::deployment::{
    CurrentDeploymentExtRevisionRecord, DeploymentCompiledMcpRecord,
    DeploymentCompiledRouteWithSecuritySchemeRecord, DeploymentRevisionCreationRecord,
    ResolvedAgentTypeRecord,
};
use super::model::deployment::{
    DeploymentAgentToolBindingRecord, DeploymentCompiledRouteRecord,
    DeploymentComponentRevisionRecord, DeploymentHttpApiDeploymentRevisionRecord,
    DeploymentMcpDeploymentRevisionRecord, DeploymentMcpImportIdentityRecord,
    DeploymentMcpImportRecord, DeploymentRegisteredAgentTypeRecord,
    DeploymentRegisteredAgentTypeScopedRecord, DeploymentRegisteredToolRecord,
    DeploymentToolIdentityRecord, ToolDeploymentStateRecord,
};
use super::model::deployment::{
    DeploymentMiddlewareIdentity, DeploymentToolMiddlewareBindingRecord,
    DeploymentToolMiddlewareInstallationRecord, DeploymentToolMiddlewareNameRecord,
    DeploymentToolMiddlewareSnapshotRecord,
};
use super::model::resource_definition::ResourceDefinitionRepoError;
use super::model::retry_policy::RetryPolicyRepoError;
use super::resource_definition::DbResourceDefinitionRepo;
use super::retry_policy::DbRetryPolicyRepo;
use super::tool_middleware_release::{DbToolMiddlewareReleaseRepo, ToolMiddlewareReleaseRepoError};
use super::tool_release::{DbToolReleaseRepo, ToolReleaseRepoError};
use crate::repo::model::audit::RevisionAuditFields;
use crate::repo::model::card::{CardRecord, CardRepoError};
use crate::repo::model::component::ComponentRevisionIdentityRecord;
use crate::repo::model::deployment::{
    CurrentDeploymentRevisionRecord, DeployRepoError, DeployedDeploymentIdentity,
    DeploymentIdentity, DeploymentRevisionRecord, EnvironmentTypeIdRecord,
};
use crate::repo::model::hash::SqlBlake3Hash;
use crate::repo::model::http_api_deployment::HttpApiDeploymentRevisionIdentityRecord;
use crate::repo::model::mcp_deployment::McpDeploymentRevisionIdentityRecord;
use crate::repo::registry_change::{
    DbRegistryChangeRepo, NewRegistryChangeEvent, RequiresNotificationSignal, RequiresSignalExt,
};
use async_trait::async_trait;
use conditional_trait_gen::trait_gen;
use futures::FutureExt;
use futures::future::BoxFuture;
use golem_common::model::agent::schema_evolution::constructor_key_schema;
use golem_common::model::card::{PolymorphicCard, StoredCard, ToolInvocation};
use golem_common::model::environment::EnvironmentIdentity;
use golem_common::model::mcp_import::McpImportCredential;
use golem_common::model::tool::ToolName;
use golem_common::model::tool_middleware::ToolMiddlewareName;
use golem_common::model::type_id::{TypeId, TypeIdKind};
use golem_common::schema::graph::SchemaGraph;
use golem_service_base::db::postgres::PostgresPool;
use golem_service_base::db::sqlite::SqlitePool;
use golem_service_base::db::{LabelledPoolApi, LabelledPoolTransaction, Pool, PoolApi};
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::auth::tool_invocation::{
    ImportedToolInvocation, ToolTypeIdAllocation, evaluate_tool_type_id,
};
use golem_service_base::repo::{BindingsStack, Blob, RepoError, RepoResult, ResultExt};
use indoc::{formatdoc, indoc};
use sqlx::{Database, Row};
use std::collections::{HashMap, HashSet};
use std::fmt::Debug;
use tap::Pipe;
use tracing::{Instrument, Span, info_span};
use uuid::Uuid;

mod type_ids;

#[async_trait]
pub trait DeploymentRepo: Send + Sync {
    /// Retains one selected invocation's identity, serialized with deployment allocation.
    async fn allocate_imported_tool_type_id(
        &self,
        invocation: &ImportedToolInvocation,
        identity: &EnvironmentIdentity,
        actual: &ToolInvocation,
        auth: &AuthCtx,
        expected_epoch: i64,
    ) -> Result<ToolTypeIdAllocation, DeployRepoError>;

    async fn list_environment_type_ids(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Vec<EnvironmentTypeIdRecord>>;

    async fn get_environment_type_id(
        &self,
        environment_id: Uuid,
        type_id: i64,
    ) -> RepoResult<Option<EnvironmentTypeIdRecord>>;

    async fn get_environment_tool_type_id(
        &self,
        environment_id: Uuid,
        tool_name: &str,
    ) -> RepoResult<Option<EnvironmentTypeIdRecord>>;

    /// The latest declaration on each component that has implemented this retained type.
    async fn list_retained_agent_types(
        &self,
        environment_id: Uuid,
        agent_type_name: &str,
    ) -> RepoResult<Vec<DeploymentRegisteredAgentTypeRecord>>;

    /// The last deployed constructor key schema of every agent type name in the
    /// environment, including removed types.
    async fn list_agent_type_constructor_schemas(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Vec<(String, Blob<SchemaGraph>)>>;

    async fn get_http_routing_epoch_if_exists(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Option<i64>>;

    async fn get_http_routing_epoch(&self, environment_id: Uuid) -> RepoResult<i64>;

    async fn get_next_revision_number(&self, environment_id: Uuid) -> RepoResult<Option<i64>>;

    async fn get_currently_deployed_revision(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Option<DeploymentRevisionRecord>>;

    async fn get_latest_revision(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Option<DeploymentRevisionRecord>>;

    async fn list_deployment_revisions(
        &self,
        environment_id: Uuid,
        version: Option<&str>,
    ) -> RepoResult<Vec<DeploymentRevisionRecord>>;

    async fn list_deployment_history(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Vec<CurrentDeploymentRevisionRecord>>;

    async fn get_staged_identity(&self, environment_id: Uuid) -> RepoResult<DeploymentIdentity>;

    async fn get_deployment_revision(
        &self,
        environment_id: Uuid,
        revision_id: i64,
    ) -> RepoResult<Option<DeploymentRevisionRecord>>;

    async fn get_deployment_identity(
        &self,
        environment_id: Uuid,
        revision_id: i64,
    ) -> RepoResult<Option<DeployedDeploymentIdentity>>;

    /// Deploy and record a change event in the same transaction.
    async fn deploy(
        &self,
        deployment_creation: DeploymentRevisionCreationRecord,
        version_check: bool,
        expected_http_routing_epoch: i64,
    ) -> Result<RequiresNotificationSignal<CurrentDeploymentExtRevisionRecord>, DeployRepoError>;

    async fn list_active_compiled_routes_for_domain(
        &self,
        domain: &str,
    ) -> RepoResult<Vec<DeploymentCompiledRouteWithSecuritySchemeRecord>>;

    async fn list_active_domains_for_environment(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Vec<String>>;

    async fn get_active_mcp_for_domain(
        &self,
        domain: &str,
    ) -> RepoResult<Option<DeploymentCompiledMcpRecord>>;

    async fn list_compiled_routes_for_domain_and_deployment(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
        domain: &str,
    ) -> RepoResult<Vec<DeploymentCompiledRouteWithSecuritySchemeRecord>>;

    async fn list_domains_for_deployment(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
    ) -> RepoResult<Vec<String>>;

    async fn get_deployment_agent_type(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
        agent_type_name: &str,
    ) -> RepoResult<Option<DeploymentRegisteredAgentTypeScopedRecord>>;

    async fn list_deployment_agent_types(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
    ) -> RepoResult<Vec<DeploymentRegisteredAgentTypeScopedRecord>>;

    async fn get_deployment_registered_tool(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
        tool_name: &str,
    ) -> RepoResult<Option<DeploymentRegisteredToolRecord>>;

    /// Reads a declaration revision with its first deployment's context.
    async fn get_tool_declaration_revision(
        &self,
        environment_id: Uuid,
        tool_name: &str,
        declaration_revision_id: i64,
    ) -> RepoResult<Option<DeploymentRegisteredToolRecord>>;

    async fn list_deployment_registered_tools(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
    ) -> RepoResult<Vec<DeploymentRegisteredToolRecord>>;

    async fn get_tool_deployment_state(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
    ) -> RepoResult<Option<ToolDeploymentStateRecord>>;

    /// One MCP import of a deployment, when the deployment and the import exist.
    async fn get_deployment_mcp_import(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
        import_index: i64,
    ) -> RepoResult<Option<DeploymentMcpImportRecord>>;

    async fn get_deployment_mcp_import_credential(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
        import_index: u32,
    ) -> RepoResult<Option<McpImportCredential>>;

    async fn get_current_tool_deployment_state(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Option<ToolDeploymentStateRecord>>;

    /// Use the active deployment when it contains this component revision; otherwise
    /// use the latest deployment containing it for owners still running an older revision.
    async fn get_active_tool_deployment_state_by_component_revision(
        &self,
        environment_id: &Uuid,
        component_id: &Uuid,
        component_revision_id: i64,
    ) -> RepoResult<Option<ToolDeploymentStateRecord>>;

    async fn get_deployed_agent_type(
        &self,
        environment_id: Uuid,
        agent_type_name: &str,
    ) -> RepoResult<Option<DeploymentRegisteredAgentTypeRecord>>;

    async fn list_deployed_agent_types(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Vec<DeploymentRegisteredAgentTypeRecord>>;

    async fn get_latest_deployed_agent_type_by_component_revision(
        &self,
        environment_id: &Uuid,
        component_id: &Uuid,
        component_revision_id: i64,
        agent_type_name: &str,
    ) -> RepoResult<Option<DeploymentRegisteredAgentTypeRecord>>;

    async fn list_latest_deployed_agent_types_by_component_revision(
        &self,
        environment_id: &Uuid,
        component_id: &Uuid,
        component_revision_id: i64,
    ) -> RepoResult<Vec<DeploymentRegisteredAgentTypeRecord>>;

    async fn resolve_agent_type_by_names(
        &self,
        caller_account_id: Uuid,
        app_name: &str,
        env_name: &str,
        agent_type: &str,
        deployment_revision: Option<i64>,
        owner_email: Option<&str>,
    ) -> RepoResult<Option<ResolvedAgentTypeRecord>>;

    /// Set the current deployment and record a change event in the same transaction.
    async fn set_current_deployment(
        &self,
        user_account_id: Uuid,
        environment_id: Uuid,
        deployment_revision_id: i64,
        expected_http_routing_epoch: i64,
    ) -> Result<RequiresNotificationSignal<CurrentDeploymentRevisionRecord>, DeployRepoError>;
}

pub struct LoggedDeploymentRepo<Repo: DeploymentRepo> {
    repo: Repo,
}

static SPAN_NAME: &str = "deployment repository";

impl<Repo: DeploymentRepo> LoggedDeploymentRepo<Repo> {
    pub fn new(repo: Repo) -> Self {
        Self { repo }
    }

    fn span_env(environment_id: Uuid) -> Span {
        info_span!(
            SPAN_NAME,
            environment_id = %environment_id,
        )
    }

    fn span_env_and_revision(environment_id: Uuid, revision_id: i64) -> Span {
        info_span!(
            SPAN_NAME,
            environment_id = %environment_id,
            revision_id
        )
    }

    fn span_user_and_env(user_account_id: Uuid, environment_id: Uuid) -> Span {
        info_span!(
            SPAN_NAME,
            user_account_id = %user_account_id,
            environment_id = %environment_id,
        )
    }

    fn span_domain(domain: &str) -> Span {
        info_span!(
            SPAN_NAME,
            domain = %domain,
        )
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl<Repo: DeploymentRepo> DeploymentRepo for LoggedDeploymentRepo<Repo> {
    async fn allocate_imported_tool_type_id(
        &self,
        invocation: &ImportedToolInvocation,
        identity: &EnvironmentIdentity,
        actual: &ToolInvocation,
        auth: &AuthCtx,
        expected_epoch: i64,
    ) -> Result<ToolTypeIdAllocation, DeployRepoError> {
        self.repo
            .allocate_imported_tool_type_id(invocation, identity, actual, auth, expected_epoch)
            .instrument(Self::span_env(invocation.environment_id.0))
            .await
    }

    async fn list_environment_type_ids(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Vec<EnvironmentTypeIdRecord>> {
        self.repo
            .list_environment_type_ids(environment_id)
            .instrument(Self::span_env(environment_id))
            .await
    }

    async fn get_environment_type_id(
        &self,
        environment_id: Uuid,
        type_id: i64,
    ) -> RepoResult<Option<EnvironmentTypeIdRecord>> {
        self.repo
            .get_environment_type_id(environment_id, type_id)
            .instrument(Self::span_env(environment_id))
            .await
    }

    async fn get_environment_tool_type_id(
        &self,
        environment_id: Uuid,
        tool_name: &str,
    ) -> RepoResult<Option<EnvironmentTypeIdRecord>> {
        self.repo
            .get_environment_tool_type_id(environment_id, tool_name)
            .instrument(Self::span_env(environment_id))
            .await
    }

    async fn list_retained_agent_types(
        &self,
        environment_id: Uuid,
        agent_type_name: &str,
    ) -> RepoResult<Vec<DeploymentRegisteredAgentTypeRecord>> {
        self.repo
            .list_retained_agent_types(environment_id, agent_type_name)
            .instrument(Self::span_env(environment_id))
            .await
    }

    async fn list_agent_type_constructor_schemas(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Vec<(String, Blob<SchemaGraph>)>> {
        self.repo
            .list_agent_type_constructor_schemas(environment_id)
            .instrument(Self::span_env(environment_id))
            .await
    }

    async fn get_http_routing_epoch_if_exists(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Option<i64>> {
        self.repo
            .get_http_routing_epoch_if_exists(environment_id)
            .instrument(Self::span_env(environment_id))
            .await
    }

    async fn get_http_routing_epoch(&self, environment_id: Uuid) -> RepoResult<i64> {
        self.repo
            .get_http_routing_epoch(environment_id)
            .instrument(Self::span_env(environment_id))
            .await
    }

    async fn get_next_revision_number(&self, environment_id: Uuid) -> RepoResult<Option<i64>> {
        self.repo
            .get_next_revision_number(environment_id)
            .instrument(Self::span_env(environment_id))
            .await
    }

    async fn get_deployment_revision(
        &self,
        environment_id: Uuid,
        revision_id: i64,
    ) -> RepoResult<Option<DeploymentRevisionRecord>> {
        self.repo
            .get_deployment_revision(environment_id, revision_id)
            .instrument(Self::span_env(environment_id))
            .await
    }

    async fn get_currently_deployed_revision(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Option<DeploymentRevisionRecord>> {
        self.repo
            .get_currently_deployed_revision(environment_id)
            .instrument(Self::span_env(environment_id))
            .await
    }

    async fn get_latest_revision(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Option<DeploymentRevisionRecord>> {
        self.repo
            .get_latest_revision(environment_id)
            .instrument(Self::span_env(environment_id))
            .await
    }

    async fn list_deployment_revisions(
        &self,
        environment_id: Uuid,
        version: Option<&str>,
    ) -> RepoResult<Vec<DeploymentRevisionRecord>> {
        self.repo
            .list_deployment_revisions(environment_id, version)
            .instrument(info_span!(
                SPAN_NAME,
                environment_id = %environment_id,
                version = ?version
            ))
            .await
    }

    async fn list_deployment_history(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Vec<CurrentDeploymentRevisionRecord>> {
        self.repo
            .list_deployment_history(environment_id)
            .instrument(Self::span_env(environment_id))
            .await
    }

    async fn get_staged_identity(&self, environment_id: Uuid) -> RepoResult<DeploymentIdentity> {
        self.repo
            .get_staged_identity(environment_id)
            .instrument(Self::span_env(environment_id))
            .await
    }

    async fn get_deployment_identity(
        &self,
        environment_id: Uuid,
        revision_id: i64,
    ) -> RepoResult<Option<DeployedDeploymentIdentity>> {
        self.repo
            .get_deployment_identity(environment_id, revision_id)
            .instrument(Self::span_env_and_revision(environment_id, revision_id))
            .await
    }

    async fn deploy(
        &self,
        deployment_creation: DeploymentRevisionCreationRecord,
        version_check: bool,
        expected_http_routing_epoch: i64,
    ) -> Result<RequiresNotificationSignal<CurrentDeploymentExtRevisionRecord>, DeployRepoError>
    {
        let span = Self::span_user_and_env(
            deployment_creation.user_account_id,
            deployment_creation.environment_id,
        );
        self.repo
            .deploy(
                deployment_creation,
                version_check,
                expected_http_routing_epoch,
            )
            .instrument(span)
            .await
    }

    async fn list_active_compiled_routes_for_domain(
        &self,
        domain: &str,
    ) -> RepoResult<Vec<DeploymentCompiledRouteWithSecuritySchemeRecord>> {
        self.repo
            .list_active_compiled_routes_for_domain(domain)
            .instrument(Self::span_domain(domain))
            .await
    }

    async fn list_active_domains_for_environment(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Vec<String>> {
        self.repo
            .list_active_domains_for_environment(environment_id)
            .instrument(Self::span_env(environment_id))
            .await
    }

    async fn get_active_mcp_for_domain(
        &self,
        domain: &str,
    ) -> RepoResult<Option<DeploymentCompiledMcpRecord>> {
        self.repo
            .get_active_mcp_for_domain(domain)
            .instrument(Self::span_domain(domain))
            .await
    }

    async fn list_compiled_routes_for_domain_and_deployment(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
        domain: &str,
    ) -> RepoResult<Vec<DeploymentCompiledRouteWithSecuritySchemeRecord>> {
        self.repo
            .list_compiled_routes_for_domain_and_deployment(
                environment_id,
                deployment_revision_id,
                domain,
            )
            .instrument(info_span!(
                SPAN_NAME,
                environment_id = %environment_id,
                deployment_revision_id,
                domain
            ))
            .await
    }

    async fn list_domains_for_deployment(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
    ) -> RepoResult<Vec<String>> {
        self.repo
            .list_domains_for_deployment(environment_id, deployment_revision_id)
            .instrument(Self::span_env_and_revision(
                environment_id,
                deployment_revision_id,
            ))
            .await
    }

    async fn get_deployment_agent_type(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
        agent_type_name: &str,
    ) -> RepoResult<Option<DeploymentRegisteredAgentTypeScopedRecord>> {
        self.repo
            .get_deployment_agent_type(environment_id, deployment_revision_id, agent_type_name)
            .instrument(info_span!(
                SPAN_NAME,
                environment_id = %environment_id,
                deployment_revision_id,
                agent_type_name
            ))
            .await
    }

    async fn list_deployment_agent_types(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
    ) -> RepoResult<Vec<DeploymentRegisteredAgentTypeScopedRecord>> {
        self.repo
            .list_deployment_agent_types(environment_id, deployment_revision_id)
            .instrument(info_span!(
                SPAN_NAME,
                environment_id = %environment_id,
                deployment_revision_id
            ))
            .await
    }

    async fn get_deployment_registered_tool(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
        tool_name: &str,
    ) -> RepoResult<Option<DeploymentRegisteredToolRecord>> {
        self.repo
            .get_deployment_registered_tool(environment_id, deployment_revision_id, tool_name)
            .instrument(info_span!(
                SPAN_NAME,
                environment_id = %environment_id,
                deployment_revision_id,
                tool_name
            ))
            .await
    }

    async fn get_tool_declaration_revision(
        &self,
        environment_id: Uuid,
        tool_name: &str,
        declaration_revision_id: i64,
    ) -> RepoResult<Option<DeploymentRegisteredToolRecord>> {
        self.repo
            .get_tool_declaration_revision(environment_id, tool_name, declaration_revision_id)
            .await
    }

    async fn list_deployment_registered_tools(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
    ) -> RepoResult<Vec<DeploymentRegisteredToolRecord>> {
        self.repo
            .list_deployment_registered_tools(environment_id, deployment_revision_id)
            .instrument(Self::span_env_and_revision(
                environment_id,
                deployment_revision_id,
            ))
            .await
    }

    async fn get_tool_deployment_state(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
    ) -> RepoResult<Option<ToolDeploymentStateRecord>> {
        self.repo
            .get_tool_deployment_state(environment_id, deployment_revision_id)
            .instrument(Self::span_env_and_revision(
                environment_id,
                deployment_revision_id,
            ))
            .await
    }

    async fn get_deployment_mcp_import(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
        import_index: i64,
    ) -> RepoResult<Option<DeploymentMcpImportRecord>> {
        self.repo
            .get_deployment_mcp_import(environment_id, deployment_revision_id, import_index)
            .instrument(Self::span_env_and_revision(
                environment_id,
                deployment_revision_id,
            ))
            .await
    }

    async fn get_deployment_mcp_import_credential(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
        import_index: u32,
    ) -> RepoResult<Option<McpImportCredential>> {
        self.repo
            .get_deployment_mcp_import_credential(
                environment_id,
                deployment_revision_id,
                import_index,
            )
            .instrument(Self::span_env_and_revision(
                environment_id,
                deployment_revision_id,
            ))
            .await
    }

    async fn get_current_tool_deployment_state(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Option<ToolDeploymentStateRecord>> {
        self.repo
            .get_current_tool_deployment_state(environment_id)
            .instrument(Self::span_env(environment_id))
            .await
    }

    async fn get_active_tool_deployment_state_by_component_revision(
        &self,
        environment_id: &Uuid,
        component_id: &Uuid,
        component_revision_id: i64,
    ) -> RepoResult<Option<ToolDeploymentStateRecord>> {
        self.repo
            .get_active_tool_deployment_state_by_component_revision(
                environment_id,
                component_id,
                component_revision_id,
            )
            .instrument(info_span!(
                SPAN_NAME,
                environment_id = %environment_id,
                component_id = %component_id,
                component_revision_id,
            ))
            .await
    }

    async fn get_deployed_agent_type(
        &self,
        environment_id: Uuid,
        agent_type_name: &str,
    ) -> RepoResult<Option<DeploymentRegisteredAgentTypeRecord>> {
        self.repo
            .get_deployed_agent_type(environment_id, agent_type_name)
            .instrument(info_span!(
                SPAN_NAME,
                environment_id = %environment_id,
                agent_type_name
            ))
            .await
    }

    async fn list_deployed_agent_types(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Vec<DeploymentRegisteredAgentTypeRecord>> {
        self.repo
            .list_deployed_agent_types(environment_id)
            .instrument(info_span!(
                SPAN_NAME,
                environment_id = %environment_id,
            ))
            .await
    }

    async fn get_latest_deployed_agent_type_by_component_revision(
        &self,
        environment_id: &Uuid,
        component_id: &Uuid,
        component_revision_id: i64,
        agent_type_name: &str,
    ) -> RepoResult<Option<DeploymentRegisteredAgentTypeRecord>> {
        self.repo
            .get_latest_deployed_agent_type_by_component_revision(
                environment_id,
                component_id,
                component_revision_id,
                agent_type_name,
            )
            .instrument(info_span!(
                SPAN_NAME,
                environment_id = %environment_id,
                component_id = %component_id,
                component_revision_id = %component_revision_id,
                agent_type_name = %agent_type_name,
            ))
            .await
    }

    async fn list_latest_deployed_agent_types_by_component_revision(
        &self,
        environment_id: &Uuid,
        component_id: &Uuid,
        component_revision_id: i64,
    ) -> RepoResult<Vec<DeploymentRegisteredAgentTypeRecord>> {
        self.repo
            .list_latest_deployed_agent_types_by_component_revision(
                environment_id,
                component_id,
                component_revision_id,
            )
            .instrument(info_span!(
                SPAN_NAME,
                environment_id = %environment_id,
                component_id = %component_id,
                component_revision_id = %component_revision_id,
            ))
            .await
    }

    async fn resolve_agent_type_by_names(
        &self,
        caller_account_id: Uuid,
        app_name: &str,
        env_name: &str,
        agent_type: &str,
        deployment_revision: Option<i64>,
        owner_email: Option<&str>,
    ) -> RepoResult<Option<ResolvedAgentTypeRecord>> {
        self.repo
            .resolve_agent_type_by_names(
                caller_account_id,
                app_name,
                env_name,
                agent_type,
                deployment_revision,
                owner_email,
            )
            .instrument(info_span!(
                SPAN_NAME,
                app_name = %app_name,
                env_name = %env_name,
                agent_type = %agent_type,
            ))
            .await
    }

    async fn set_current_deployment(
        &self,
        user_account_id: Uuid,
        environment_id: Uuid,
        deployment_revision_id: i64,
        expected_http_routing_epoch: i64,
    ) -> Result<RequiresNotificationSignal<CurrentDeploymentRevisionRecord>, DeployRepoError> {
        self.repo
            .set_current_deployment(
                user_account_id,
                environment_id,
                deployment_revision_id,
                expected_http_routing_epoch,
            )
            .instrument(info_span!(
                SPAN_NAME,
                user_account_id = %user_account_id,
                environment_id = %environment_id,
                deployment_revision_id
            ))
            .await
    }
}

pub struct DbDeploymentRepo<DBP: Pool> {
    db_pool: DBP,
}

static METRICS_SVC_NAME: &str = "deployment";

impl<DBP: Pool> DbDeploymentRepo<DBP> {
    pub fn new(db_pool: DBP) -> Self {
        Self { db_pool }
    }

    pub fn logged(db_pool: DBP) -> LoggedDeploymentRepo<Self>
    where
        Self: DeploymentRepo,
    {
        LoggedDeploymentRepo::new(Self::new(db_pool))
    }

    fn with_ro(&self, api_name: &'static str) -> DBP::LabelledApi {
        self.db_pool.with_ro(METRICS_SVC_NAME, api_name)
    }

    async fn with_tx_err<R, E, F>(&self, api_name: &'static str, f: F) -> Result<R, E>
    where
        R: Send,
        E: Debug + Send + From<RepoError>,
        F: for<'f> FnOnce(
                &'f mut <DBP::LabelledApi as LabelledPoolApi>::LabelledTransaction,
            ) -> BoxFuture<'f, Result<R, E>>
            + Send,
    {
        self.db_pool
            .with_tx_err(METRICS_SVC_NAME, api_name, f)
            .await
    }
}

#[trait_gen(PostgresPool -> PostgresPool, SqlitePool)]
impl DbDeploymentRepo<PostgresPool> {
    async fn claim_http_routing_epoch(
        tx: &mut <<PostgresPool as Pool>::LabelledApi as LabelledPoolApi>::LabelledTransaction,
        environment_id: Uuid,
        expected_epoch: i64,
    ) -> Result<(), DeployRepoError> {
        let result = tx
            .execute(
                sqlx::query(indoc! { r#"
                    UPDATE environments
                    SET http_routing_mutation_epoch = http_routing_mutation_epoch + 1
                    WHERE environment_id = $1 AND http_routing_mutation_epoch = $2
                "# })
                .bind(environment_id)
                .bind(expected_epoch),
            )
            .await?;
        if result.rows_affected() == 0 {
            return Err(DeployRepoError::ConcurrentModification);
        }
        Ok(())
    }
}

#[trait_gen(PostgresPool -> PostgresPool, SqlitePool)]
#[async_trait]
#[golem_async_trait::region_simple]
impl DeploymentRepo for DbDeploymentRepo<PostgresPool> {
    async fn allocate_imported_tool_type_id(
        &self,
        invocation: &ImportedToolInvocation,
        identity: &EnvironmentIdentity,
        actual: &ToolInvocation,
        auth: &AuthCtx,
        expected_epoch: i64,
    ) -> Result<ToolTypeIdAllocation, DeployRepoError> {
        let environment_id = invocation.environment_id.0;
        if let Some(row) = self
            .get_environment_tool_type_id(environment_id, invocation.tool_name.as_str())
            .await?
        {
            let (_, _, id) = row.into_model()?;
            return evaluate_tool_type_id(invocation, identity, actual, auth, id)
                .await
                .map_err(|error| anyhow::anyhow!(error).into());
        }
        let invocation = invocation.clone();
        let identity = identity.clone();
        let actual = actual.clone();
        let auth = auth.clone();
        self.with_tx_err("allocate_imported_tool_type_id", |tx| {
            async move {
                // Share deployment's row lock, without changing HTTP routing state.
                let result = tx.execute(
                    sqlx::query("UPDATE environments SET http_routing_mutation_epoch = http_routing_mutation_epoch WHERE environment_id = $1 AND deleted_at IS NULL")
                        .bind(environment_id),
                ).await?;
                if result.rows_affected() == 0 {
                    return Err(anyhow::anyhow!("Environment {environment_id} not found").into());
                }
                let epoch: i64 = tx.fetch_one(sqlx::query("SELECT http_routing_mutation_epoch FROM environments WHERE environment_id = $1").bind(environment_id)).await?.try_get("http_routing_mutation_epoch").map_err(RepoError::from)?;
                if epoch != expected_epoch {
                    return Err(DeployRepoError::ConcurrentModification);
                }
                let rows: Vec<(String, String, i64)> = tx.fetch_all_as(
                    sqlx::query_as("SELECT kind, name, type_id FROM environment_agent_type_ids WHERE environment_id = $1")
                        .bind(environment_id),
                ).await?;
                let stored = rows.into_iter().map(|(kind, name, id)| {
                    Ok(((kind.parse().map_err(anyhow::Error::msg)?, name),
                        TypeId::try_from(id).map_err(anyhow::Error::msg)?))
                }).collect::<anyhow::Result<std::collections::BTreeMap<_, _>>>()?;
                let key = (TypeIdKind::Tool, invocation.tool_name.to_string());
                let retained = stored.get(&key).copied();
                let id = match retained {
                    Some(id) => id,
                    None => type_ids::allocate_type_ids(&stored, [key.clone()])
                        .map_err(|_| DeployRepoError::TypeIdSpaceExhausted)?[&key],
                };
                let decision = evaluate_tool_type_id(&invocation, &identity, &actual, &auth, id).await.map_err(anyhow::Error::msg)?;
                if retained.is_none() && matches!(decision, ToolTypeIdAllocation::Allowed(_)) {
                    tx.execute(
                        sqlx::query("INSERT INTO environment_agent_type_ids (environment_id, kind, name, type_id) VALUES ($1, $2, $3, $4)")
                            .bind(environment_id).bind(TypeIdKind::Tool.as_str()).bind(invocation.tool_name.as_str()).bind(i64::from(id)),
                    ).await?;
                }
                Ok(decision)
            }.boxed()
        }).await
    }

    async fn list_environment_type_ids(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Vec<EnvironmentTypeIdRecord>> {
        self.with_ro("list_environment_type_ids").fetch_all_as(
            sqlx::query_as("SELECT kind, name, type_id FROM environment_agent_type_ids WHERE environment_id = $1 ORDER BY type_id")
                .bind(environment_id),
        ).await
    }

    async fn get_environment_type_id(
        &self,
        environment_id: Uuid,
        type_id: i64,
    ) -> RepoResult<Option<EnvironmentTypeIdRecord>> {
        self.with_ro("get_environment_type_id").fetch_optional_as(
            sqlx::query_as("SELECT kind, name, type_id FROM environment_agent_type_ids WHERE environment_id = $1 AND type_id = $2")
                .bind(environment_id).bind(type_id),
        ).await
    }

    async fn get_environment_tool_type_id(
        &self,
        environment_id: Uuid,
        tool_name: &str,
    ) -> RepoResult<Option<EnvironmentTypeIdRecord>> {
        self.with_ro("get_environment_tool_type_id").fetch_optional_as(
            sqlx::query_as("SELECT kind, name, type_id FROM environment_agent_type_ids WHERE environment_id = $1 AND kind = 'tool' AND name = $2")
                .bind(environment_id).bind(tool_name),
        ).await
    }

    async fn list_retained_agent_types(
        &self,
        environment_id: Uuid,
        agent_type_name: &str,
    ) -> RepoResult<Vec<DeploymentRegisteredAgentTypeRecord>> {
        self.with_ro("list_retained_agent_types")
            .fetch_all_as(
                sqlx::query_as(indoc! { r#"
                SELECT r.environment_id, r.deployment_revision_id, ids.type_id,
                    r.agent_type_name, r.canonical_agent_type_name, r.component_id,
                    c.name AS component_name, r.component_revision_id,
                    a.account_id AS owner_account_id, ac.email AS owner_account_email,
                    r.webhook_prefix_authority_and_path, r.agent_type
                FROM environment_agent_type_ids ids
                JOIN deployment_registered_agent_types r
                    ON r.environment_id = ids.environment_id AND r.agent_type_name = ids.name
                JOIN components c ON c.component_id = r.component_id
                JOIN environments e ON e.environment_id = r.environment_id AND e.deleted_at IS NULL
                JOIN applications a ON a.application_id = e.application_id AND a.deleted_at IS NULL
                JOIN accounts ac ON ac.account_id = a.account_id AND ac.deleted_at IS NULL
                WHERE ids.environment_id = $1 AND ids.kind = 'agent-type' AND ids.name = $2
                    AND r.deployment_revision_id = (
                        SELECT MAX(previous.deployment_revision_id)
                        FROM deployment_registered_agent_types previous
                        WHERE previous.environment_id = r.environment_id
                            AND previous.agent_type_name = r.agent_type_name
                            AND previous.component_id = r.component_id
                    )
                ORDER BY r.deployment_revision_id DESC
            "# })
                .bind(environment_id)
                .bind(agent_type_name),
            )
            .await
    }

    async fn list_agent_type_constructor_schemas(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Vec<(String, Blob<SchemaGraph>)>> {
        self.with_ro("list_agent_type_constructor_schemas").fetch_all_as(
            sqlx::query_as("SELECT name, constructor_schema FROM environment_agent_type_ids WHERE environment_id = $1 AND kind = 'agent-type' AND constructor_schema IS NOT NULL")
                .bind(environment_id),
        ).await
    }

    async fn get_http_routing_epoch_if_exists(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Option<i64>> {
        let row = self
            .with_ro("get_http_routing_epoch_if_exists")
            .fetch_optional(
                sqlx::query(
                    "SELECT http_routing_mutation_epoch FROM environments WHERE environment_id = $1",
                )
                .bind(environment_id),
            )
            .await?;
        row.map(|row| {
            row.try_get("http_routing_mutation_epoch")
                .map_err(RepoError::from)
        })
        .transpose()
    }

    async fn get_http_routing_epoch(&self, environment_id: Uuid) -> RepoResult<i64> {
        let row = self
            .with_ro("get_http_routing_epoch")
            .fetch_one(
                sqlx::query(
                    "SELECT http_routing_mutation_epoch FROM environments WHERE environment_id = $1",
                )
                .bind(environment_id),
            )
            .await?;
        row.try_get("http_routing_mutation_epoch")
            .map_err(RepoError::from)
    }

    async fn get_next_revision_number(&self, environment_id: Uuid) -> RepoResult<Option<i64>> {
        let current_staged_revision_id_row = self
            .with_ro("deploy - get current staged revision")
            .fetch_optional(
                sqlx::query(indoc! { r#"
                    SELECT revision_id FROM deployment_revisions
                    WHERE environment_id = $1
                    ORDER BY revision_id DESC
                    LIMIT 1
                "#})
                .bind(environment_id),
            )
            .await?;

        let current_staged_revision_id = match current_staged_revision_id_row {
            Some(row) => Some(row.try_get("revision_id").map_err(RepoError::from)?),
            None => None,
        };

        Ok(current_staged_revision_id)
    }

    async fn get_deployment_revision(
        &self,
        environment_id: Uuid,
        revision_id: i64,
    ) -> RepoResult<Option<DeploymentRevisionRecord>> {
        self.with_ro("get_deployment_revision").fetch_optional_as(
            sqlx::query_as(indoc! { r#"
                SELECT dr.environment_id, dr.revision_id, dr.version, dr.hash, dr.created_at, dr.created_by
                FROM deployment_revisions dr
                WHERE dr.environment_id = $1 AND dr.revision_id = $2
            "#})
                .bind(environment_id)
                .bind(revision_id),
        ).await
    }

    async fn get_currently_deployed_revision(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Option<DeploymentRevisionRecord>> {
        self.with_ro("get_currently_deployed_revision").fetch_optional_as(
            sqlx::query_as(indoc! { r#"
                SELECT dr.environment_id, dr.revision_id, dr.version, dr.hash, dr.created_at, dr.created_by
                FROM current_deployments cd
                JOIN current_deployment_revisions cdr
                    ON cdr.environment_id = cd.environment_id AND cdr.revision_id = cd.current_revision_id
                JOIN deployment_revisions dr
                    ON dr.environment_id = cdr.environment_id
                    AND dr.revision_id = cdr.deployment_revision_id
                WHERE cd.environment_id = $1
            "#})
                .bind(environment_id),
        ).await
    }

    async fn get_latest_revision(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Option<DeploymentRevisionRecord>> {
        self.with_ro("get_latest_revision").fetch_optional_as(
            sqlx::query_as(indoc! { r#"
                SELECT dr.environment_id, dr.revision_id, dr.version, dr.hash, dr.created_at, dr.created_by
                FROM deployment_revisions dr
                WHERE dr.environment_id = $1
                ORDER BY dr.revision_id DESC LIMIT 1
            "#})
                .bind(environment_id),
        ).await
    }

    async fn list_deployment_revisions(
        &self,
        environment_id: Uuid,
        version: Option<&str>,
    ) -> RepoResult<Vec<DeploymentRevisionRecord>> {
        self.with_ro("list_deployment_revisions")
            .fetch_all_as(
                sqlx::query_as(indoc! { r#"
                SELECT environment_id, revision_id, version, hash, created_at, created_by
                FROM deployment_revisions
                WHERE environment_id = $1
                    AND ($2 IS NULL OR version = $2)
                ORDER BY revision_id
            "#})
                .bind(environment_id)
                .bind(version),
            )
            .await
    }

    async fn list_deployment_history(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Vec<CurrentDeploymentRevisionRecord>> {
        self.with_ro("list_deployment_history")
            .fetch_all_as(
                sqlx::query_as(indoc! { r#"
                SELECT environment_id, revision_id, created_at, created_by, deployment_revision_id
                FROM current_deployment_revisions
                WHERE environment_id = $1
                ORDER BY revision_id
            "#})
                .bind(environment_id),
            )
            .await
    }

    async fn get_staged_identity(&self, environment_id: Uuid) -> RepoResult<DeploymentIdentity> {
        let mut api = self.with_ro("get_staged_identity");
        Self::get_staged_deployment(&mut api, environment_id).await
    }

    async fn get_deployment_identity(
        &self,
        environment_id: Uuid,
        revision_id: i64,
    ) -> RepoResult<Option<DeployedDeploymentIdentity>> {
        let deployment_revision = self
            .get_deployment_revision(environment_id, revision_id)
            .await?;

        let Some(deployment_revision) = deployment_revision else {
            return Ok(None);
        };

        let revision_id = deployment_revision.revision_id;
        let components = self
            .get_deployed_components(environment_id, revision_id)
            .await?;
        let tools: Vec<DeploymentToolIdentityRecord> = self
            .with_ro("get_deployment_tool_identities")
            .fetch_all_as(
                sqlx::query_as(indoc! { r#"
                    SELECT r.tool_name, d.tool_release_id, r.published, r.deployment_hash
                    FROM deployment_registered_tools r
                    JOIN tool_declaration_revisions d ON d.environment_id = r.environment_id
                        AND d.tool_name = r.tool_name AND d.declaration_revision_id = r.declaration_revision_id
                    WHERE r.environment_id = $1 AND r.deployment_revision_id = $2
                    ORDER BY r.tool_name
                "#})
                .bind(environment_id)
                .bind(revision_id),
            )
            .await?;
        let mcp_imports = self
            .with_ro("get_deployment_mcp_import_identities")
            .fetch_all_as(
                sqlx::query_as(indoc! { r#"
                    SELECT import_index, import_hash
                    FROM deployment_mcp_imports
                    WHERE environment_id = $1 AND deployment_revision_id = $2
                    ORDER BY import_index
                "#})
                .bind(environment_id)
                .bind(revision_id),
            )
            .await?;
        Ok(Some(DeployedDeploymentIdentity {
            deployment_revision,
            identity: DeploymentIdentity {
                components,
                http_api_deployments: self
                    .get_deployed_http_api_deployments(environment_id, revision_id)
                    .await?,
                mcp_deployments: self
                    .get_deployed_mcp_deployments(environment_id, revision_id)
                    .await?,
                tools,
                mcp_imports,
                middleware: Self::get_middleware_identity(
                    &mut self.with_ro("get_deployment_middleware_identity"),
                    environment_id,
                    revision_id,
                )
                .await?,
            },
        }))
    }

    async fn deploy(
        &self,
        deployment_creation: DeploymentRevisionCreationRecord,
        version_check: bool,
        expected_http_routing_epoch: i64,
    ) -> Result<RequiresNotificationSignal<CurrentDeploymentExtRevisionRecord>, DeployRepoError>
    {
        if version_check
            && self
                .version_exists(
                    deployment_creation.environment_id,
                    &deployment_creation.version,
                )
                .await?
        {
            return Err(DeployRepoError::VersionAlreadyExists {
                version: deployment_creation.version,
            });
        }

        let result = self
            .with_tx_err("deploy", |tx| {
                async move {
                    let mut deployment_creation = deployment_creation;
                    let environment_id = deployment_creation.environment_id;
                    let deployment_revision_id = deployment_creation.deployment_revision_id;

                    Self::claim_http_routing_epoch(
                        tx,
                        environment_id,
                        expected_http_routing_epoch,
                    )
                    .await?;

                    let stored_rows: Vec<(String, String, i64)> = tx
                        .fetch_all_as(
                            sqlx::query_as("SELECT kind, name, type_id FROM environment_agent_type_ids WHERE environment_id = $1")
                                .bind(environment_id),
                        )
                        .await?;
                    let stored = stored_rows
                        .into_iter()
                        .map(|(kind, name, type_id)| {
                            Ok(((kind.parse().map_err(anyhow::Error::msg)?, name),
                                TypeId::try_from(type_id).map_err(anyhow::Error::msg)?))
                        })
                        .collect::<anyhow::Result<std::collections::BTreeMap<_, _>>>()?;
                    let names = deployment_creation.registered_agent_types.iter()
                        .map(|registration| (TypeIdKind::AgentType, registration.agent_type_name.clone()))
                        .chain(deployment_creation.registered_tools.iter()
                            .map(|registration| (TypeIdKind::Tool, registration.tool_name.clone())));
                    let allocations = type_ids::allocate_type_ids(&stored, names)
                        .map_err(|_| DeployRepoError::TypeIdSpaceExhausted)?;
                    for ((kind, name), type_id) in allocations {
                        tx.execute(
                            sqlx::query("INSERT INTO environment_agent_type_ids (environment_id, kind, name, type_id) VALUES ($1, $2, $3, $4)")
                                .bind(environment_id)
                                .bind(kind.as_str())
                                .bind(name)
                                .bind(i64::from(type_id)),
                        ).await?;
                    }
                    for registration in &deployment_creation.registered_agent_types {
                        tx.execute(
                            sqlx::query("UPDATE environment_agent_type_ids SET constructor_schema = $1 WHERE environment_id = $2 AND kind = 'agent-type' AND name = $3")
                                .bind(Blob::new(constructor_key_schema(registration.agent_type.value())))
                                .bind(environment_id)
                                .bind(&registration.agent_type_name),
                        ).await?;
                    }

                    let deployment_revision = Self::create_deployment_revision(
                        tx,
                        deployment_creation.user_account_id,
                        environment_id,
                        deployment_creation.deployment_revision_id,
                        deployment_creation.version,
                        deployment_creation.hash,
                    )
                    .await?;

                    for component in &deployment_creation.components {
                        Self::create_deployment_component_revision(
                            tx,
                            environment_id,
                            deployment_revision_id,
                            component,
                        )
                        .await?
                    }

                    for deployment in &deployment_creation.http_api_deployments {
                        Self::create_deployment_http_api_deployment_revision(tx, deployment).await?
                    }

                    for deployment in &deployment_creation.mcp_deployments {
                        Self::create_deployment_mcp_deployment_revision(tx, deployment).await?
                    }

                    for compiled_route in &deployment_creation.compiled_routes {
                        Self::create_deployment_compiled_route(tx, compiled_route).await?
                    }

                    for registered_agent_type in &deployment_creation.registered_agent_types {
                        Self::create_deployment_registered_agent_type(tx, registered_agent_type)
                            .await?;
                    }

                    let mut resolved_release_ids = HashMap::new();
                    for tool_release in &deployment_creation.tool_releases {
                        let persisted =
                            DbToolReleaseRepo::<PostgresPool>::create_or_restore_within_transaction(
                                tx,
                                tool_release,
                            )
                            .await
                            .map_err(|err| match err {
                                ToolReleaseRepoError::ImmutableConflict => {
                                    DeployRepoError::ToolReleaseImmutableConflict
                                }
                                ToolReleaseRepoError::DePublishedConflict => {
                                    DeployRepoError::ToolReleaseDePublishedConflict
                                }
                                ToolReleaseRepoError::ConcurrentModification => {
                                    DeployRepoError::ConcurrentModification
                                }
                                other => DeployRepoError::InternalError(anyhow::Error::new(other)),
                            })?;
                        resolved_release_ids.insert(
                            tool_release.tool_release_id,
                            persisted.release.tool_release_id,
                        );
                    }

                    let mut resolved_middleware_release_ids = HashMap::new();
                    for release in &deployment_creation.tool_middleware_releases {
                        let persisted = DbToolMiddlewareReleaseRepo::<PostgresPool>::create_or_restore_within_transaction(tx, release)
                            .await
                            .map_err(|err| match err {
                                ToolMiddlewareReleaseRepoError::ImmutableConflict => DeployRepoError::ToolMiddlewareReleaseImmutableConflict,
                                ToolMiddlewareReleaseRepoError::DePublishedConflict => DeployRepoError::ToolMiddlewareReleaseDePublishedConflict,
                                ToolMiddlewareReleaseRepoError::ConcurrentModification => DeployRepoError::ConcurrentModification,
                                other => DeployRepoError::InternalError(anyhow::Error::new(other)),
                            })?;
                        resolved_middleware_release_ids.insert(release.tool_middleware_release_id, persisted.release.tool_middleware_release_id);
                    }
                    for middleware in &mut deployment_creation.registered_tool_middlewares {
                        if let Some(actual) = middleware.release_id.and_then(|id| resolved_middleware_release_ids.get(&id.0)) {
                            middleware.release_id = Some(golem_common::model::tool_middleware_release::ToolMiddlewareReleaseId(*actual));
                        }
                    }
                    for occurrences in deployment_creation.tool_declaration_middleware_chains.values_mut().map(|chain| &mut chain.occurrences) {
                        for occurrence in occurrences {
                            if let Some(actual) = occurrence.middleware.release_id.and_then(|id| resolved_middleware_release_ids.get(&id.0)) {
                                occurrence.middleware.release_id = Some(golem_common::model::tool_middleware_release::ToolMiddlewareReleaseId(*actual));
                            }
                        }
                    }

                    for registered_tool in &mut deployment_creation.registered_tools {
                        let mut pins = Vec::new();
                        for installation in registered_tool.configuration.value().binding.middleware.iter().flatten() {
                            let pin = deployment_creation.registered_tool_middlewares.iter()
                                .find(|pin| pin.definition.name == installation.name.as_str()
                                    || pin.definition.aliases.iter().any(|alias| alias == installation.name.as_str()))
                                .ok_or_else(|| anyhow::anyhow!("declaration middleware {} has no implementation pin", installation.name))?;
                            pins.push(pin.clone());
                        }
                        registered_tool.declaration_middlewares = Blob::new(pins);
                        if let Some(actual) = registered_tool
                            .tool_release_id
                            .and_then(|candidate| resolved_release_ids.get(&candidate))
                        {
                            registered_tool.tool_release_id = Some(*actual);
                        }
                    }
                    for registered_tool in &mut deployment_creation.registered_tools {
                        if let Some(card) = deployment_creation.new_tool_initial_cards.get(&registered_tool.tool_name) {
                            registered_tool.initial_card = Some(Blob::new(Self::issue_initial_card(tx, card).await?));
                        }
                        Self::create_deployment_registered_tool(tx, registered_tool).await?;
                    }

                    for agent_tool_binding in &deployment_creation.agent_tool_bindings {
                        Self::create_deployment_agent_tool_binding(tx, agent_tool_binding).await?;
                    }

                    for mcp_import in &deployment_creation.mcp_imports {
                        Self::create_deployment_mcp_import(tx, mcp_import).await?;
                    }

                    tx.execute(
                        sqlx::query(indoc! { r#"
                            INSERT INTO deployment_tool_middleware_snapshots
                                (environment_id, deployment_revision_id, registered_middlewares,
                                 compatibility_mode, declaration_chains)
                            VALUES ($1, $2, $3, $4, $5)
                        "#})
                        .bind(environment_id)
                        .bind(deployment_revision_id)
                        .bind(Blob::new(deployment_creation.registered_tool_middlewares))
                        .bind(match deployment_creation.tool_compatibility_mode { golem_common::schema::tool::compatibility::ToolCompatibilityMode::StrictEquality => "strict-equality", golem_common::schema::tool::compatibility::ToolCompatibilityMode::StructuralSubtype => "structural-subtype", golem_common::schema::tool::compatibility::ToolCompatibilityMode::Nominal => "nominal" })
                        .bind(Blob::new(deployment_creation.tool_declaration_middleware_chains)),
                    ).await?;

                    for (kind, names) in [("published", &deployment_creation.published_tool_middlewares), ("remote", &deployment_creation.remote_tool_middlewares)] {
                        for name in names {
                            tx.execute(sqlx::query("INSERT INTO deployment_tool_middleware_names (environment_id, deployment_revision_id, middleware_name, kind) VALUES ($1, $2, $3, $4)").bind(environment_id).bind(deployment_revision_id).bind(name.to_string()).bind(kind)).await?;
                        }
                    }
                    let mut bindings = Vec::new();
                    bindings.push(("universal", "", "", None, Some(&deployment_creation.universal_tool_middlewares), None));
                    for (tool, binding) in &deployment_creation.environment_tool_middleware_bindings {
                        bindings.push(("environment", "", tool.as_str(), binding.middleware_merge_mode, binding.middleware.as_ref(), Some(binding)));
                    }
                    for (agent, agent_bindings) in &deployment_creation.agent_tool_middleware_bindings {
                        for (tool, binding) in agent_bindings {
                            bindings.push(("agent", agent.0.as_str(), tool.as_str(), binding.middleware_merge_mode, binding.middleware.as_ref(), Some(binding)));
                        }
                    }
                    for (scope, agent, tool, mode, installations, binding) in bindings {
                        let mode = mode.map(|mode| match mode { golem_common::model::tool_middleware::ToolMiddlewareMergeMode::Prepend => "prepend", golem_common::model::tool_middleware::ToolMiddlewareMergeMode::Append => "append", golem_common::model::tool_middleware::ToolMiddlewareMergeMode::Replace => "replace" });
                        let default_binding = golem_common::model::tool::ToolBindingInput::default();
                        let binding = binding.unwrap_or(&default_binding);
                        tx.execute(sqlx::query("INSERT INTO deployment_tool_middleware_bindings (environment_id, deployment_revision_id, scope, agent_type_name, tool_name, merge_mode, has_installations, config_keys_readable, secret_keys_readable, secret_keys_revealable) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)").bind(environment_id).bind(deployment_revision_id).bind(scope).bind(agent).bind(tool).bind(mode).bind(installations.is_some()).bind(Blob::new(binding.config_keys_readable.clone())).bind(Blob::new(binding.secret_keys_readable.clone())).bind(Blob::new(binding.secret_keys_revealable.clone()))).await?;
                        for (index, installation) in installations.into_iter().flatten().enumerate() {
                            let filesystem_access = match installation.filesystem_access { golem_common::model::tool::ToolFilesystemAccess::Unset => "unset", golem_common::model::tool::ToolFilesystemAccess::Allowed => "allowed", golem_common::model::tool::ToolFilesystemAccess::Denied => "denied" };
                            tx.execute(sqlx::query("INSERT INTO deployment_tool_middleware_installations (environment_id, deployment_revision_id, scope, agent_type_name, tool_name, installation_index, middleware_name, middleware_version, parameters, account_email, secret_keys_readable, secret_keys_revealable, filesystem_access) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)").bind(environment_id).bind(deployment_revision_id).bind(scope).bind(agent).bind(tool).bind(index as i64).bind(installation.name.to_string()).bind(&installation.version).bind(Blob::new(installation.parameters.clone())).bind(installation.account.as_ref().map(ToString::to_string)).bind(installation.secret_keys_readable.clone().map(Blob::new)).bind(installation.secret_keys_revealable.clone().map(Blob::new)).bind(filesystem_access)).await?;
                        }
                    }

                    for compiled_mcp in &deployment_creation.compiled_mcp {
                        Self::create_deployment_mcp(tx, compiled_mcp).await?;
                    }

                    for agent_secret in deployment_creation.created_agent_secrets {
                        let agent_secret_path = agent_secret.path.0.clone();
                        DbAgentSecretRepo::<PostgresPool>::create_within_transaction(
                            tx,
                            agent_secret,
                        )
                        .await
                        .map_err(|err| match err {
                            AgentSecretRepoError::SecretViolatesUniqueness => {
                                DeployRepoError::AgentSecretConflict {
                                    path: agent_secret_path,
                                }
                            }
                            AgentSecretRepoError::ConcurrentModification => {
                                DeployRepoError::ConcurrentModification
                            }
                            other => other.into(),
                        })?;
                    }

                    for agent_secret in deployment_creation.updated_agent_secrets {
                        DbAgentSecretRepo::<PostgresPool>::update_within_transaction(
                            tx,
                            agent_secret,
                        )
                        .await
                        .map_err(|err| match err {
                            AgentSecretRepoError::ConcurrentModification => {
                                DeployRepoError::ConcurrentModification
                            }
                            other => other.into(),
                        })?;
                    }

                    for (delete_revision, create_record) in
                        deployment_creation.replaced_agent_secrets
                    {
                        DbAgentSecretRepo::<PostgresPool>::delete_within_transaction(
                            tx,
                            delete_revision,
                        )
                        .await
                        .map_err(|err| match err {
                            AgentSecretRepoError::ConcurrentModification => {
                                DeployRepoError::ConcurrentModification
                            }
                            other => other.into(),
                        })?;

                        let agent_secret_path = create_record.path.0.clone();
                        DbAgentSecretRepo::<PostgresPool>::create_within_transaction(
                            tx,
                            create_record,
                        )
                        .await
                        .map_err(|err| match err {
                            AgentSecretRepoError::SecretViolatesUniqueness => {
                                DeployRepoError::AgentSecretConflict {
                                    path: agent_secret_path,
                                }
                            }
                            AgentSecretRepoError::ConcurrentModification => {
                                DeployRepoError::ConcurrentModification
                            }
                            other => other.into(),
                        })?;
                    }

                    for resource_definition in deployment_creation.created_resource_definitions {
                        let resource_name = resource_definition.name.clone();
                        DbResourceDefinitionRepo::<PostgresPool>::create_within_transaction(
                            tx,
                            resource_definition,
                        )
                        .await
                        .map_err(|err| match err {
                            ResourceDefinitionRepoError::ResourceDefinitionViolatesUniqueness => {
                                DeployRepoError::ResourceConflict {
                                    name: resource_name,
                                }
                            }
                            ResourceDefinitionRepoError::ConcurrentModification => {
                                DeployRepoError::ConcurrentModification
                            }
                            other => other.into(),
                        })?;
                    }

                    for retry_policy in deployment_creation.created_retry_policies {
                        let retry_policy_name = retry_policy.name.clone();
                        DbRetryPolicyRepo::<PostgresPool>::create_within_transaction(
                            tx,
                            retry_policy,
                        )
                        .await
                        .map_err(|err| match err {
                            RetryPolicyRepoError::NameViolatesUniqueness => {
                                DeployRepoError::RetryPolicyConflict {
                                    name: retry_policy_name,
                                }
                            }
                            RetryPolicyRepoError::ConcurrentModification => {
                                DeployRepoError::ConcurrentModification
                            }
                            other => other.into(),
                        })?;
                    }

                    let revision = Self::set_current_deployment_internal(
                        tx,
                        deployment_creation.user_account_id,
                        deployment_revision.environment_id,
                        deployment_revision.revision_id,
                    )
                    .await?;

                    let change_event = NewRegistryChangeEvent::deployment_changed(
                        environment_id,
                        deployment_revision_id,
                        revision.revision_id,
                    );
                    DbRegistryChangeRepo::<PostgresPool>::create_change_event_in_tx(
                        tx,
                        &change_event,
                    )
                    .await?;

                    let ext_revision = CurrentDeploymentExtRevisionRecord {
                        revision,
                        deployment_version: deployment_revision.version,
                        deployment_hash: deployment_revision.hash,
                    };

                    Ok::<_, DeployRepoError>(ext_revision)
                }
                .boxed()
            })
            .await?;

        Ok(result.requires_notification_signal())
    }

    async fn get_active_mcp_for_domain(
        &self,
        domain: &str,
    ) -> RepoResult<Option<DeploymentCompiledMcpRecord>> {
        self.with_ro("get_active_mcp_for_domain")
            .fetch_optional_as(
                sqlx::query_as(indoc! { r#"
                    SELECT
                        cm.account_id,
                        ac.email AS account_email,
                        cm.environment_id,
                        cm.deployment_revision_id,
                        cm.domain,
                        cm.mcp_data

                    FROM deployment_compiled_mcp cm

                    -- active deployment
                    JOIN current_deployments cd
                      ON cd.environment_id = cm.environment_id
                      AND cd.current_revision_id = cm.deployment_revision_id

                    -- parent objects not deleted
                    JOIN environments e
                      ON e.environment_id = cm.environment_id
                      AND e.deleted_at IS NULL
                    JOIN applications a
                      ON a.application_id = e.application_id
                      AND a.deleted_at IS NULL
                    JOIN accounts ac
                      ON ac.account_id = a.account_id
                      AND ac.deleted_at IS NULL

                    -- registered domains
                    JOIN domain_registrations dr
                      ON dr.environment_id = cm.environment_id
                      AND dr.domain = cm.domain
                      AND dr.deleted_at IS NULL

                    WHERE cm.domain = $1
                "#})
                .bind(domain),
            )
            .await
    }

    async fn list_active_compiled_routes_for_domain(
        &self,
        domain: &str,
    ) -> RepoResult<Vec<DeploymentCompiledRouteWithSecuritySchemeRecord>> {
        self.with_ro("list_active_compiled_http_api_routes_for_domain")
            .fetch_all_as(
                sqlx::query_as(indoc! { r#"
                    SELECT
                        ac.account_id,
                        ac.email AS account_email,
                        e.environment_id,
                        r.deployment_revision_id,
                        r.domain,
                        r.route_id,
                        (r.security_scheme IS NOT NULL AND s.security_scheme_id IS NULL) AS security_scheme_missing,
                        s.security_scheme_id,
                        s.name AS security_scheme_name,
                        sr.revision_id AS security_scheme_revision_id,
                        sr.provider_type AS security_scheme_provider_type,
                        sr.client_id AS security_scheme_client_id,
                        sr.client_secret AS security_scheme_client_secret,
                        sr.redirect_url AS security_scheme_redirect_url,
                        sr.scopes AS security_scheme_scopes,
                        sr.custom_provider_name AS security_scheme_custom_provider_name,
                        sr.custom_issuer_url AS security_scheme_custom_issuer_url,
                        sr.login_config AS security_scheme_login_config,
                        r.compiled_route

                    FROM deployment_compiled_routes r

                    -- active deployment
                    JOIN current_deployments cd
                      ON cd.environment_id = r.environment_id
                    JOIN current_deployment_revisions cdr
                      ON cdr.environment_id = cd.environment_id
                      AND cdr.revision_id = cd.current_revision_id
                      AND cdr.deployment_revision_id = r.deployment_revision_id

                    -- parent objects not deleted
                    JOIN environments e
                      ON e.environment_id = r.environment_id
                      AND e.deleted_at IS NULL
                    JOIN applications a
                      ON a.application_id = e.application_id
                      AND a.deleted_at IS NULL
                    JOIN accounts ac
                      ON ac.account_id = a.account_id
                      AND ac.deleted_at IS NULL

                    -- registered domains
                    JOIN domain_registrations dr
                      ON dr.environment_id = r.environment_id
                      AND dr.domain = r.domain
                      AND dr.deleted_at IS NULL

                    -- route-level optional security scheme
                    LEFT JOIN security_schemes s
                      ON s.environment_id = r.environment_id
                      AND s.name = r.security_scheme
                      AND s.deleted_at IS NULL

                    LEFT JOIN security_scheme_revisions sr
                      ON sr.security_scheme_id = s.security_scheme_id
                      AND sr.revision_id = s.current_revision_id

                    WHERE r.domain = $1

                    ORDER BY r.route_id
                "#})
                .bind(domain),
            )
            .await
    }

    async fn list_active_domains_for_environment(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Vec<String>> {
        let rows = self
            .with_ro("list_active_domains_for_environment")
            .fetch_all(
                sqlx::query(indoc! { r#"
                    SELECT DISTINCT r.domain
                    FROM deployment_compiled_routes r
                    JOIN current_deployments cd
                      ON cd.environment_id = r.environment_id
                    JOIN current_deployment_revisions cdr
                      ON cdr.environment_id = cd.environment_id
                      AND cdr.revision_id = cd.current_revision_id
                      AND cdr.deployment_revision_id = r.deployment_revision_id
                    JOIN domain_registrations dr
                      ON dr.environment_id = r.environment_id
                      AND dr.domain = r.domain
                      AND dr.deleted_at IS NULL
                    WHERE r.environment_id = $1
                    ORDER BY r.domain
                "#})
                .bind(environment_id),
            )
            .await?;
        rows.into_iter()
            .map(|row| row.try_get("domain").map_err(RepoError::from))
            .collect()
    }

    async fn list_compiled_routes_for_domain_and_deployment(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
        domain: &str,
    ) -> RepoResult<Vec<DeploymentCompiledRouteWithSecuritySchemeRecord>> {
        self.with_ro("list_compiled_http_api_routes_for_http_api_definition")
            .fetch_all_as(
                sqlx::query_as(indoc! { r#"
                    SELECT
                        ac.account_id,
                        ac.email AS account_email,
                        e.environment_id,
                        r.deployment_revision_id,
                        r.domain,
                        r.route_id,
                        (r.security_scheme IS NOT NULL AND s.security_scheme_id IS NULL) AS security_scheme_missing,
                        s.security_scheme_id,
                        s.name AS security_scheme_name,
                        sr.revision_id AS security_scheme_revision_id,
                        sr.provider_type AS security_scheme_provider_type,
                        sr.client_id AS security_scheme_client_id,
                        sr.client_secret AS security_scheme_client_secret,
                        sr.redirect_url AS security_scheme_redirect_url,
                        sr.scopes AS security_scheme_scopes,
                        sr.custom_provider_name AS security_scheme_custom_provider_name,
                        sr.custom_issuer_url AS security_scheme_custom_issuer_url,
                        sr.login_config AS security_scheme_login_config,
                        r.compiled_route

                    FROM deployment_compiled_routes r

                    -- parent objects not deleted
                    JOIN environments e
                      ON e.environment_id = r.environment_id
                      AND e.deleted_at IS NULL
                    JOIN applications a
                      ON a.application_id = e.application_id
                      AND a.deleted_at IS NULL
                    JOIN accounts ac
                      ON ac.account_id = a.account_id
                      AND ac.deleted_at IS NULL

                    -- route-level optional security scheme
                    LEFT JOIN security_schemes s
                      ON s.environment_id = r.environment_id
                      AND s.name = r.security_scheme
                      AND s.deleted_at IS NULL

                    LEFT JOIN security_scheme_revisions sr
                      ON sr.security_scheme_id = s.security_scheme_id
                      AND sr.revision_id = s.current_revision_id

                     WHERE r.environment_id = $1
                       AND r.deployment_revision_id = $2
                       AND r.domain = $3

                    ORDER BY r.route_id
                "#})
                .bind(environment_id)
                .bind(deployment_revision_id)
                .bind(domain),
            )
            .await
    }

    async fn list_domains_for_deployment(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
    ) -> RepoResult<Vec<String>> {
        let rows = self
            .with_ro("list_domains_for_deployment")
            .fetch_all(
                sqlx::query(indoc! { r#"
                    SELECT DISTINCT domain
                    FROM deployment_compiled_routes
                    WHERE environment_id = $1 AND deployment_revision_id = $2
                    ORDER BY domain
                "# })
                .bind(environment_id)
                .bind(deployment_revision_id),
            )
            .await?;
        rows.into_iter()
            .map(|row| row.try_get("domain").map_err(RepoError::from))
            .collect()
    }

    async fn get_deployment_agent_type(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
        agent_type_name: &str,
    ) -> RepoResult<Option<DeploymentRegisteredAgentTypeScopedRecord>> {
        self.with_ro("get_deployment_agent_type")
            .fetch_optional_as(
                sqlx::query_as(indoc! { r#"
                    SELECT
                        r.environment_id,
                        r.deployment_revision_id,
                        (SELECT ids.type_id FROM environment_agent_type_ids ids WHERE ids.environment_id = r.environment_id AND ids.kind = 'agent-type' AND ids.name = r.agent_type_name) AS type_id,
                        r.agent_type_name,
                        r.canonical_agent_type_name,
                        r.component_id,
                        c.name AS component_name,
                        r.component_revision_id,
                        r.webhook_prefix_authority_and_path,
                        r.agent_type
                    FROM deployment_registered_agent_types r
                    JOIN components c
                        ON c.component_id = r.component_id
                        AND c.environment_id = r.environment_id
                    WHERE r.environment_id = $1 AND r.deployment_revision_id = $2
                        AND r.agent_type_name = $3
                "#})
                .bind(environment_id)
                .bind(deployment_revision_id)
                .bind(agent_type_name),
            )
            .await
    }

    async fn list_deployment_agent_types(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
    ) -> RepoResult<Vec<DeploymentRegisteredAgentTypeScopedRecord>> {
        self.with_ro("list_deployment_agent_types")
            .fetch_all_as(
                sqlx::query_as(indoc! { r#"
                    SELECT
                        r.environment_id,
                        r.deployment_revision_id,
                        (SELECT ids.type_id FROM environment_agent_type_ids ids WHERE ids.environment_id = r.environment_id AND ids.kind = 'agent-type' AND ids.name = r.agent_type_name) AS type_id,
                        r.agent_type_name,
                        r.canonical_agent_type_name,
                        r.component_id,
                        c.name AS component_name,
                        r.component_revision_id,
                        r.webhook_prefix_authority_and_path,
                        r.agent_type
                    FROM deployment_registered_agent_types r
                    JOIN components c
                        ON c.component_id = r.component_id
                        AND c.environment_id = r.environment_id
                    WHERE r.environment_id = $1 AND r.deployment_revision_id = $2
                    ORDER BY r.agent_type_name
                "#})
                .bind(environment_id)
                .bind(deployment_revision_id),
            )
            .await
    }

    async fn get_deployment_registered_tool(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
        tool_name: &str,
    ) -> RepoResult<Option<DeploymentRegisteredToolRecord>> {
        self.with_ro("get_deployment_registered_tool")
            .fetch_optional_as(
                sqlx::query_as(indoc! { r#"
                    SELECT d.*, r.deployment_revision_id,
                        (SELECT ids.type_id FROM environment_agent_type_ids ids WHERE ids.environment_id = r.environment_id AND ids.kind = 'tool' AND ids.name = r.tool_name) AS type_id,
                        r.published,
                        r.deployment_hash
                    FROM deployment_registered_tools r
                    JOIN tool_declaration_revisions d ON d.environment_id = r.environment_id
                        AND d.tool_name = r.tool_name AND d.declaration_revision_id = r.declaration_revision_id
                    WHERE r.environment_id = $1 AND r.deployment_revision_id = $2
                        AND r.tool_name = $3
                "#})
                .bind(environment_id)
                .bind(deployment_revision_id)
                .bind(tool_name),
            )
            .await
    }

    async fn get_tool_declaration_revision(
        &self,
        environment_id: Uuid,
        tool_name: &str,
        declaration_revision_id: i64,
    ) -> RepoResult<Option<DeploymentRegisteredToolRecord>> {
        self.with_ro("get_tool_declaration_revision").fetch_optional_as(
            sqlx::query_as(indoc! { r#"
                SELECT d.*, r.deployment_revision_id, r.published, r.deployment_hash,
                    (SELECT ids.type_id FROM environment_agent_type_ids ids WHERE ids.environment_id = d.environment_id AND ids.kind = 'tool' AND ids.name = d.tool_name) AS type_id
                FROM tool_declaration_revisions d
                JOIN deployment_registered_tools r ON r.environment_id = d.environment_id
                    AND r.tool_name = d.tool_name AND r.declaration_revision_id = d.declaration_revision_id
                WHERE d.environment_id = $1 AND d.tool_name = $2 AND d.declaration_revision_id = $3
                ORDER BY r.deployment_revision_id LIMIT 1
            "#}).bind(environment_id).bind(tool_name).bind(declaration_revision_id)
        ).await
    }

    async fn list_deployment_registered_tools(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
    ) -> RepoResult<Vec<DeploymentRegisteredToolRecord>> {
        self.with_ro("list_deployment_registered_tools")
            .fetch_all_as(
                sqlx::query_as(indoc! { r#"
                    SELECT d.*, r.deployment_revision_id,
                        (SELECT ids.type_id FROM environment_agent_type_ids ids WHERE ids.environment_id = r.environment_id AND ids.kind = 'tool' AND ids.name = r.tool_name) AS type_id,
                        r.published,
                        r.deployment_hash
                    FROM deployment_registered_tools r
                    JOIN tool_declaration_revisions d ON d.environment_id = r.environment_id
                        AND d.tool_name = r.tool_name AND d.declaration_revision_id = r.declaration_revision_id
                    WHERE r.environment_id = $1 AND r.deployment_revision_id = $2
                    ORDER BY r.tool_name
                "#})
                .bind(environment_id)
                .bind(deployment_revision_id),
            )
            .await
    }

    async fn get_tool_deployment_state(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
    ) -> RepoResult<Option<ToolDeploymentStateRecord>> {
        if self
            .get_deployment_revision(environment_id, deployment_revision_id)
            .await?
            .is_none()
        {
            return Ok(None);
        }
        let registered_tools = self
            .list_deployment_registered_tools(environment_id, deployment_revision_id)
            .await?;
        let agent_tool_bindings = self
            .with_ro("list_deployment_agent_tool_bindings")
            .fetch_all_as(
                sqlx::query_as(indoc! { r#"
                    SELECT environment_id, deployment_revision_id, binding_owner,
                           tool_name
                    FROM deployment_tool_bindings
                    WHERE environment_id = $1 AND deployment_revision_id = $2
                    ORDER BY binding_owner, tool_name
                "#})
                .bind(environment_id)
                .bind(deployment_revision_id),
            )
            .await?;
        let mcp_imports = self
            .with_ro("list_deployment_mcp_imports")
            .fetch_all_as(
                sqlx::query_as(indoc! { r#"
                    SELECT environment_id, deployment_revision_id, import_index,
                           import_hash, import_config
                    FROM deployment_mcp_imports
                    WHERE environment_id = $1 AND deployment_revision_id = $2
                    ORDER BY import_index
                "#})
                .bind(environment_id)
                .bind(deployment_revision_id),
            )
            .await?;
        let middleware_snapshot = self
            .with_ro("get_deployment_tool_middleware_snapshot")
            .fetch_optional_as(
                sqlx::query_as(indoc! { r#"
                    SELECT environment_id, deployment_revision_id, registered_middlewares,
                           compatibility_mode, declaration_chains
                    FROM deployment_tool_middleware_snapshots
                    WHERE environment_id = $1 AND deployment_revision_id = $2
                "#})
                .bind(environment_id)
                .bind(deployment_revision_id),
            )
            .await?;
        let middleware = Self::get_middleware_identity(
            &mut self.with_ro("get_tool_deployment_middleware_configuration"),
            environment_id,
            deployment_revision_id,
        )
        .await?;
        Ok(Some(ToolDeploymentStateRecord {
            deployment_revision_id,
            registered_tools,
            agent_tool_bindings,
            mcp_imports,
            middleware_snapshot,
            middleware_configuration:
                golem_common::model::tool_middleware::ToolMiddlewareConfiguration {
                    universal: middleware.universal,
                    compatibility_mode: middleware.compatibility_mode,
                    environment_bindings: middleware.environment_bindings,
                },
        }))
    }

    async fn get_deployment_mcp_import(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
        import_index: i64,
    ) -> RepoResult<Option<DeploymentMcpImportRecord>> {
        self.with_ro("get_deployment_mcp_import")
            .fetch_optional_as(
                sqlx::query_as(indoc! { r#"
                    SELECT environment_id, deployment_revision_id, import_index,
                           import_hash, import_config
                    FROM deployment_mcp_imports
                    WHERE environment_id = $1 AND deployment_revision_id = $2
                        AND import_index = $3
                "#})
                .bind(environment_id)
                .bind(deployment_revision_id)
                .bind(import_index),
            )
            .await
    }

    async fn get_deployment_mcp_import_credential(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
        import_index: u32,
    ) -> RepoResult<Option<McpImportCredential>> {
        let credential: Option<(Blob<McpImportCredential>,)> = self
            .with_ro("get_deployment_mcp_import_credential")
            .fetch_optional_as(
                sqlx::query_as(indoc! { r#"
                    SELECT inline_credential
                    FROM deployment_mcp_imports
                    WHERE environment_id = $1 AND deployment_revision_id = $2 AND import_index = $3
                        AND inline_credential IS NOT NULL
                "#})
                .bind(environment_id)
                .bind(deployment_revision_id)
                .bind(i64::from(import_index)),
            )
            .await?;
        Ok(credential.map(|(credential,)| credential.into_value()))
    }

    async fn get_current_tool_deployment_state(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Option<ToolDeploymentStateRecord>> {
        let row = self
            .with_ro("get_current_tool_deployment_revision")
            .fetch_optional(
                sqlx::query(indoc! { r#"
                    SELECT cdr.deployment_revision_id
                    FROM current_deployments cd
                    JOIN current_deployment_revisions cdr
                        ON cdr.environment_id = cd.environment_id
                        AND cdr.revision_id = cd.current_revision_id
                    WHERE cd.environment_id = $1
                "#})
                .bind(environment_id),
            )
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let deployment_revision_id = row
            .try_get("deployment_revision_id")
            .map_err(RepoError::from)?;
        self.get_tool_deployment_state(environment_id, deployment_revision_id)
            .await
    }

    async fn get_active_tool_deployment_state_by_component_revision(
        &self,
        environment_id: &Uuid,
        component_id: &Uuid,
        component_revision_id: i64,
    ) -> RepoResult<Option<ToolDeploymentStateRecord>> {
        let row = self
            .with_ro("get_active_tool_deployment_revision_by_component_revision")
            .fetch_optional(
                sqlx::query(indoc! { r#"
                    SELECT deployment_revision_id
                    FROM deployment_component_revisions
                    WHERE environment_id = $1
                        AND component_id = $2
                        AND component_revision_id = $3
                    ORDER BY CASE WHEN deployment_revision_id = (
                        SELECT cdr.deployment_revision_id
                        FROM current_deployments cd
                        JOIN current_deployment_revisions cdr
                            ON cdr.environment_id = cd.environment_id
                            AND cdr.revision_id = cd.current_revision_id
                        WHERE cd.environment_id = $1
                    ) THEN 0 ELSE 1 END, deployment_revision_id DESC
                    LIMIT 1
                "#})
                .bind(environment_id)
                .bind(component_id)
                .bind(component_revision_id),
            )
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let deployment_revision_id = row
            .try_get("deployment_revision_id")
            .map_err(RepoError::from)?;
        self.get_tool_deployment_state(*environment_id, deployment_revision_id)
            .await
    }

    async fn get_deployed_agent_type(
        &self,
        environment_id: Uuid,
        agent_type_name: &str,
    ) -> RepoResult<Option<DeploymentRegisteredAgentTypeRecord>> {
        self.with_ro("get_deployed_agent_type")
            .fetch_optional_as(
                sqlx::query_as(indoc! { r#"
                    SELECT
                        r.environment_id,
                        r.deployment_revision_id,
                        (SELECT ids.type_id FROM environment_agent_type_ids ids WHERE ids.environment_id = r.environment_id AND ids.kind = 'agent-type' AND ids.name = r.agent_type_name) AS type_id,
                        r.agent_type_name,
                        r.canonical_agent_type_name,
                        r.component_id,
                        c.name AS component_name,
                        r.component_revision_id,
                        a.account_id AS owner_account_id,
                        ac.email AS owner_account_email,
                        r.webhook_prefix_authority_and_path,
                        r.agent_type
                    FROM current_deployments cd
                    JOIN current_deployment_revisions cdr
                        ON cdr.environment_id = cd.environment_id AND cdr.revision_id = cd.current_revision_id
                    JOIN deployment_registered_agent_types r
                        ON r.environment_id = cdr.environment_id AND r.deployment_revision_id = cdr.deployment_revision_id
                    JOIN components c
                        ON c.component_id = r.component_id
                        AND c.deleted_at IS NULL
                    JOIN environments e
                        ON e.environment_id = r.environment_id
                        AND e.deleted_at IS NULL
                    JOIN applications a
                        ON a.application_id = e.application_id
                        AND a.deleted_at IS NULL
                    JOIN accounts ac
                        ON ac.account_id = a.account_id
                        AND ac.deleted_at IS NULL
                    WHERE cd.environment_id = $1 AND r.agent_type_name = $2
                "#})
                .bind(environment_id)
                .bind(agent_type_name)
            )
            .await
    }

    async fn list_deployed_agent_types(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Vec<DeploymentRegisteredAgentTypeRecord>> {
        self.with_ro("get_deployed_agent_type")
            .fetch_all_as(
                sqlx::query_as(indoc! { r#"
                    SELECT
                        r.environment_id,
                        r.deployment_revision_id,
                        (SELECT ids.type_id FROM environment_agent_type_ids ids WHERE ids.environment_id = r.environment_id AND ids.kind = 'agent-type' AND ids.name = r.agent_type_name) AS type_id,
                        r.agent_type_name,
                        r.canonical_agent_type_name,
                        r.component_id,
                        c.name AS component_name,
                        r.component_revision_id,
                        a.account_id AS owner_account_id,
                        ac.email AS owner_account_email,
                        r.webhook_prefix_authority_and_path,
                        r.agent_type
                    FROM current_deployments cd
                    JOIN current_deployment_revisions cdr
                        ON cdr.environment_id = cd.environment_id AND cdr.revision_id = cd.current_revision_id
                    JOIN deployment_registered_agent_types r
                        ON r.environment_id = cdr.environment_id AND r.deployment_revision_id = cdr.deployment_revision_id
                    JOIN components c
                        ON c.component_id = r.component_id
                        AND c.deleted_at IS NULL
                    JOIN environments e
                        ON e.environment_id = r.environment_id
                        AND e.deleted_at IS NULL
                    JOIN applications a
                        ON a.application_id = e.application_id
                        AND a.deleted_at IS NULL
                    JOIN accounts ac
                        ON ac.account_id = a.account_id
                        AND ac.deleted_at IS NULL
                    WHERE cd.environment_id = $1
                    ORDER BY r.agent_type_name
                "#})
                .bind(environment_id)
            )
            .await
    }

    async fn resolve_agent_type_by_names(
        &self,
        caller_account_id: Uuid,
        app_name: &str,
        env_name: &str,
        agent_type: &str,
        deployment_revision: Option<i64>,
        owner_email: Option<&str>,
    ) -> RepoResult<Option<ResolvedAgentTypeRecord>> {
        let mut binding_stack = BindingsStack::new(5);

        let owner_filter = if let Some(owner_email) = owner_email {
            let i = binding_stack.push(owner_email);
            format!("AND email = ${i}")
        } else {
            "AND account_id = $1".to_string()
        };

        let deployment_revision_expr = if let Some(rev) = deployment_revision {
            let i = binding_stack.push(rev);
            format!("${i}")
        } else {
            indoc! { r#"
                (SELECT cdr.deployment_revision_id
                 FROM current_deployments cd
                 JOIN current_deployment_revisions cdr
                   ON cdr.environment_id = cd.environment_id
                  AND cdr.revision_id = cd.current_revision_id
                 WHERE cd.environment_id = env.environment_id)"#
            }
            .to_string()
        };

        let current_deployment_revision_expr = if deployment_revision.is_some() {
            "NULL".to_string()
        } else {
            indoc! { r#"
                (SELECT cd.current_revision_id
                 FROM current_deployments cd
                 WHERE cd.environment_id = env.environment_id)"#
            }
            .to_string()
        };

        let query = formatdoc! { r#"
            WITH owner AS (
              SELECT account_id
              FROM accounts
              WHERE deleted_at IS NULL
                {owner_filter}
            ),
            env AS (
              SELECT e.environment_id, owner.account_id AS owner_account_id, a.email AS owner_account_email
              FROM owner
              JOIN accounts a
                ON a.account_id = owner.account_id
              JOIN applications ap
                ON ap.account_id = owner.account_id AND ap.deleted_at IS NULL
              JOIN environments e
                ON e.application_id = ap.application_id AND e.deleted_at IS NULL
              WHERE ap.name = $2 AND e.name = $3
            ),
            target AS (
              SELECT
                env.environment_id,
                env.owner_account_id,
                env.owner_account_email,
                {deployment_revision_expr} AS deployment_revision_id,
                {current_deployment_revision_expr} AS current_deployment_revision_id
              FROM env
            )
            SELECT
              r.environment_id, r.deployment_revision_id, target.current_deployment_revision_id,
              (SELECT ids.type_id FROM environment_agent_type_ids ids WHERE ids.environment_id = r.environment_id AND ids.kind = 'agent-type' AND ids.name = r.agent_type_name) AS type_id,
              r.agent_type_name, r.canonical_agent_type_name,
              r.component_id, c.name AS component_name, r.component_revision_id,
              r.webhook_prefix_authority_and_path, r.agent_type,
              target.owner_account_id, target.owner_account_email
            FROM target
            JOIN deployment_registered_agent_types r
              ON r.environment_id = target.environment_id
             AND r.deployment_revision_id = target.deployment_revision_id
            JOIN components c
              ON c.component_id = r.component_id
            WHERE r.agent_type_name = $4
            LIMIT 1
        "#};

        let query_as = {
            let binding_stack = binding_stack;
            sqlx::query_as(&query)
                .bind(caller_account_id) // $1
                .bind(app_name) // $2
                .bind(env_name) // $3
                .bind(agent_type) // $4
                .pipe(|q| binding_stack.apply(q))
        };

        self.with_ro("resolve_agent_type_by_names")
            .fetch_optional_as(query_as)
            .await
    }

    async fn set_current_deployment(
        &self,
        user_account_id: Uuid,
        environment_id: Uuid,
        deployment_revision_id: i64,
        expected_http_routing_epoch: i64,
    ) -> Result<RequiresNotificationSignal<CurrentDeploymentRevisionRecord>, DeployRepoError> {
        let result = self
            .with_tx_err("set_current_deployment", |tx| {
                Box::pin(async move {
                    Self::claim_http_routing_epoch(tx, environment_id, expected_http_routing_epoch)
                        .await?;

                    let revision = Self::set_current_deployment_internal(
                        tx,
                        user_account_id,
                        environment_id,
                        deployment_revision_id,
                    )
                    .await?;

                    let change_event = NewRegistryChangeEvent::deployment_changed(
                        environment_id,
                        deployment_revision_id,
                        revision.revision_id,
                    );
                    DbRegistryChangeRepo::<PostgresPool>::create_change_event_in_tx(
                        tx,
                        &change_event,
                    )
                    .await?;

                    Ok::<_, DeployRepoError>(revision)
                })
            })
            .await?;

        Ok(result.requires_notification_signal())
    }

    async fn get_latest_deployed_agent_type_by_component_revision(
        &self,
        environment_id: &Uuid,
        component_id: &Uuid,
        component_revision_id: i64,
        agent_type_name: &str,
    ) -> RepoResult<Option<DeploymentRegisteredAgentTypeRecord>> {
        self.with_ro("get_latest_deployed_agent_type_by_component_revision")
            .fetch_optional_as(
                sqlx::query_as(indoc! { r#"
                    SELECT
                        r.environment_id,
                        r.deployment_revision_id,
                        (SELECT ids.type_id FROM environment_agent_type_ids ids WHERE ids.environment_id = r.environment_id AND ids.kind = 'agent-type' AND ids.name = r.agent_type_name) AS type_id,
                        r.agent_type_name,
                        r.canonical_agent_type_name,
                        r.component_id,
                        c.name AS component_name,
                        r.component_revision_id,
                        a.account_id AS owner_account_id,
                        ac.email AS owner_account_email,
                        r.webhook_prefix_authority_and_path,
                        r.agent_type
                    FROM deployment_registered_agent_types r
                    JOIN components c
                        ON c.component_id = r.component_id
                    JOIN environments e
                        ON e.environment_id = r.environment_id
                        AND e.deleted_at IS NULL
                    JOIN applications a
                        ON a.application_id = e.application_id
                        AND a.deleted_at IS NULL
                    JOIN accounts ac
                        ON ac.account_id = a.account_id
                        AND ac.deleted_at IS NULL
                    WHERE r.environment_id = $1
                        AND r.deployment_revision_id = (
                            SELECT deployment_revision_id FROM deployment_registered_agent_types
                            WHERE component_id = $2 AND component_revision_id = $3
                            ORDER BY deployment_revision_id DESC
                            LIMIT 1
                        )
                        AND r.agent_type_name = $4
                    ORDER BY r.agent_type_name
                "#})
                .bind(environment_id)
                .bind(component_id)
                .bind(component_revision_id)
                .bind(agent_type_name),
            )
            .await
    }

    async fn list_latest_deployed_agent_types_by_component_revision(
        &self,
        environment_id: &Uuid,
        component_id: &Uuid,
        component_revision_id: i64,
    ) -> RepoResult<Vec<DeploymentRegisteredAgentTypeRecord>> {
        self.with_ro("get_deployed_agent_type")
            .fetch_all_as(
                sqlx::query_as(indoc! { r#"
                    SELECT
                        r.environment_id,
                        r.deployment_revision_id,
                        (SELECT ids.type_id FROM environment_agent_type_ids ids WHERE ids.environment_id = r.environment_id AND ids.kind = 'agent-type' AND ids.name = r.agent_type_name) AS type_id,
                        r.agent_type_name,
                        r.canonical_agent_type_name,
                        r.component_id,
                        c.name AS component_name,
                        r.component_revision_id,
                        a.account_id AS owner_account_id,
                        ac.email AS owner_account_email,
                        r.webhook_prefix_authority_and_path,
                        r.agent_type
                    FROM deployment_registered_agent_types r
                    JOIN components c
                        ON c.component_id = r.component_id
                        AND c.deleted_at IS NULL
                    JOIN environments e
                        ON e.environment_id = r.environment_id
                        AND e.deleted_at IS NULL
                    JOIN applications a
                        ON a.application_id = e.application_id
                        AND a.deleted_at IS NULL
                    JOIN accounts ac
                        ON ac.account_id = a.account_id
                        AND ac.deleted_at IS NULL
                    WHERE r.environment_id = $1
                        AND r.deployment_revision_id = (
                            SELECT deployment_revision_id FROM deployment_registered_agent_types
                            WHERE component_id = $2 AND component_revision_id = $3
                            ORDER BY deployment_revision_id DESC
                            LIMIT 1
                        )
                    ORDER BY r.agent_type_name
                "#})
                .bind(environment_id)
                .bind(component_id)
                .bind(component_revision_id),
            )
            .await
    }
}

#[async_trait]
trait DeploymentRepoInternal: DeploymentRepo {
    type Db: Database;
    type Api: PoolApi<Db = Self::Db>;
    type Tx: LabelledPoolTransaction;

    async fn create_deployment_revision(
        tx: &mut Self::Tx,
        user_account_id: Uuid,
        environment_id: Uuid,
        revision_id: i64,
        version: String,
        hash: SqlBlake3Hash,
    ) -> Result<DeploymentRevisionRecord, DeployRepoError>;

    async fn get_staged_deployment(
        api: &mut Self::Api,
        environment_id: Uuid,
    ) -> RepoResult<DeploymentIdentity>;

    async fn get_staged_components(
        api: &mut Self::Api,
        environment_id: Uuid,
    ) -> RepoResult<Vec<ComponentRevisionIdentityRecord>>;

    async fn get_staged_http_api_deployments(
        api: &mut Self::Api,
        environment_id: Uuid,
    ) -> RepoResult<Vec<HttpApiDeploymentRevisionIdentityRecord>>;

    async fn get_staged_mcp_deployments(
        api: &mut Self::Api,
        environment_id: Uuid,
    ) -> RepoResult<Vec<McpDeploymentRevisionIdentityRecord>>;

    async fn get_staged_tools(
        api: &mut Self::Api,
        environment_id: Uuid,
    ) -> RepoResult<Vec<DeploymentToolIdentityRecord>>;

    async fn get_staged_mcp_imports(
        api: &mut Self::Api,
        environment_id: Uuid,
    ) -> RepoResult<Vec<DeploymentMcpImportIdentityRecord>>;

    async fn get_middleware_identity(
        api: &mut Self::Api,
        environment_id: Uuid,
        revision_id: i64,
    ) -> RepoResult<DeploymentMiddlewareIdentity>;

    async fn create_deployment_component_revision(
        tx: &mut Self::Tx,
        environment_id: Uuid,
        deployment_revision_id: i64,
        component: &DeploymentComponentRevisionRecord,
    ) -> RepoResult<()>;

    async fn create_deployment_http_api_deployment_revision(
        tx: &mut Self::Tx,
        http_api_deployment: &DeploymentHttpApiDeploymentRevisionRecord,
    ) -> RepoResult<()>;

    async fn create_deployment_mcp_deployment_revision(
        tx: &mut Self::Tx,
        mcp_deployment: &DeploymentMcpDeploymentRevisionRecord,
    ) -> RepoResult<()>;

    async fn create_deployment_compiled_route(
        tx: &mut Self::Tx,
        compiled_route: &DeploymentCompiledRouteRecord,
    ) -> RepoResult<()>;

    async fn create_deployment_mcp(
        tx: &mut Self::Tx,
        mcp: &DeploymentCompiledMcpRecord,
    ) -> RepoResult<()>;

    async fn create_deployment_registered_agent_type(
        tx: &mut Self::Tx,
        registered_agent_type: &DeploymentRegisteredAgentTypeRecord,
    ) -> RepoResult<()>;

    async fn create_deployment_registered_tool(
        tx: &mut Self::Tx,
        registered_tool: &DeploymentRegisteredToolRecord,
    ) -> RepoResult<()>;

    async fn create_deployment_agent_tool_binding(
        tx: &mut Self::Tx,
        agent_tool_binding: &DeploymentAgentToolBindingRecord,
    ) -> RepoResult<()>;

    async fn create_deployment_mcp_import(
        tx: &mut Self::Tx,
        mcp_import: &super::model::deployment::DeploymentMcpImportCreationRecord,
    ) -> RepoResult<()>;

    /// Stores an initial card that a deployment issues. Its expiry is capped by its ancestors'
    /// expiry, and a missing or expired ancestor fails the deployment.
    async fn issue_initial_card(
        tx: &mut Self::Tx,
        card: &CardRecord,
    ) -> RepoResult<PolymorphicCard>;

    async fn set_current_deployment_internal(
        tx: &mut Self::Tx,
        user_account_id: Uuid,
        environment_id: Uuid,
        deployment_revision_id: i64,
    ) -> Result<CurrentDeploymentRevisionRecord, DeployRepoError>;

    async fn get_deployed_components(
        &self,
        environment_id: Uuid,
        revision_id: i64,
    ) -> RepoResult<Vec<ComponentRevisionIdentityRecord>>;

    async fn get_deployed_http_api_deployments(
        &self,
        environment_id: Uuid,
        revision_id: i64,
    ) -> RepoResult<Vec<HttpApiDeploymentRevisionIdentityRecord>>;

    async fn get_deployed_mcp_deployments(
        &self,
        environment_id: Uuid,
        revision_id: i64,
    ) -> RepoResult<Vec<McpDeploymentRevisionIdentityRecord>>;

    async fn version_exists(&self, environment_id: Uuid, version: &str) -> RepoResult<bool>;
}

#[trait_gen(PostgresPool -> PostgresPool, SqlitePool)]
#[async_trait]
#[golem_async_trait::region_simple]
impl DeploymentRepoInternal for DbDeploymentRepo<PostgresPool> {
    type Db = <PostgresPool as Pool>::Db;
    type Api = <PostgresPool as Pool>::LabelledApi;
    type Tx = <<PostgresPool as Pool>::LabelledApi as LabelledPoolApi>::LabelledTransaction;

    async fn create_deployment_revision(
        tx: &mut Self::Tx,
        user_account_id: Uuid,
        environment_id: Uuid,
        revision_id: i64,
        version: String,
        hash: SqlBlake3Hash,
    ) -> Result<DeploymentRevisionRecord, DeployRepoError> {
        let revision = DeploymentRevisionRecord {
            environment_id,
            revision_id,
            version,
            hash,
            audit: RevisionAuditFields::new(user_account_id),
        };

        tx.fetch_one_as(
            sqlx::query_as(indoc! { r#"
                INSERT INTO deployment_revisions
                    (environment_id, revision_id, version, hash, created_at, created_by)
                VALUES ($1, $2, $3, $4, $5, $6)
                RETURNING environment_id, revision_id, version, hash, created_at, created_by
            "#})
            .bind(revision.environment_id)
            .bind(revision.revision_id)
            .bind(revision.version)
            .bind(revision.hash)
            .bind_revision_audit(revision.audit),
        )
        .await
        .to_error_on_unique_violation(DeployRepoError::ConcurrentModification)
    }

    async fn get_staged_deployment(
        api: &mut Self::Api,
        environment_id: Uuid,
    ) -> RepoResult<DeploymentIdentity> {
        let tools = Self::get_staged_tools(api, environment_id).await?;
        let middleware_revision = api.fetch_optional(
            sqlx::query("SELECT cdr.deployment_revision_id FROM current_deployments cd JOIN current_deployment_revisions cdr ON cdr.environment_id = cd.environment_id AND cdr.revision_id = cd.current_revision_id WHERE cd.environment_id = $1")
                .bind(environment_id),
        ).await?.map(|row| row.try_get("deployment_revision_id")).transpose()?;
        Ok(DeploymentIdentity {
            components: Self::get_staged_components(api, environment_id).await?,
            http_api_deployments: Self::get_staged_http_api_deployments(api, environment_id)
                .await?,
            mcp_deployments: Self::get_staged_mcp_deployments(api, environment_id).await?,
            tools,
            mcp_imports: Self::get_staged_mcp_imports(api, environment_id).await?,
            middleware: match middleware_revision {
                Some(revision) => {
                    Self::get_middleware_identity(api, environment_id, revision).await?
                }
                None => DeploymentMiddlewareIdentity::default(),
            },
        })
    }

    async fn get_middleware_identity(
        api: &mut Self::Api,
        environment_id: Uuid,
        revision_id: i64,
    ) -> RepoResult<DeploymentMiddlewareIdentity> {
        let snapshot: Option<DeploymentToolMiddlewareSnapshotRecord> = api.fetch_optional_as(
            sqlx::query_as("SELECT environment_id, deployment_revision_id, registered_middlewares, compatibility_mode, declaration_chains FROM deployment_tool_middleware_snapshots WHERE environment_id = $1 AND deployment_revision_id = $2")
                .bind(environment_id).bind(revision_id),
        ).await?;
        let Some(snapshot) = snapshot else {
            return Err(RepoError::InternalError(anyhow::anyhow!(
                "deployment revision {revision_id} is missing its middleware snapshot"
            )));
        };
        let names: Vec<DeploymentToolMiddlewareNameRecord> = api.fetch_all_as(
            sqlx::query_as("SELECT middleware_name, kind FROM deployment_tool_middleware_names WHERE environment_id = $1 AND deployment_revision_id = $2 ORDER BY kind, middleware_name")
                .bind(environment_id).bind(revision_id),
        ).await?;
        let bindings: Vec<DeploymentToolMiddlewareBindingRecord> = api.fetch_all_as(
            sqlx::query_as("SELECT scope, agent_type_name, tool_name, merge_mode, has_installations, config_keys_readable, secret_keys_readable, secret_keys_revealable FROM deployment_tool_middleware_bindings WHERE environment_id = $1 AND deployment_revision_id = $2 ORDER BY scope, agent_type_name, tool_name")
                .bind(environment_id).bind(revision_id),
        ).await?;
        let installations: Vec<DeploymentToolMiddlewareInstallationRecord> = api.fetch_all_as(
            sqlx::query_as("SELECT scope, agent_type_name, tool_name, middleware_name, middleware_version, parameters, account_email, secret_keys_readable, secret_keys_revealable, filesystem_access FROM deployment_tool_middleware_installations WHERE environment_id = $1 AND deployment_revision_id = $2 ORDER BY scope, agent_type_name, tool_name, installation_index")
                .bind(environment_id).bind(revision_id),
        ).await?;
        let mut grouped: std::collections::BTreeMap<(String, String, String), Vec<_>> =
            Default::default();
        for installation in installations {
            let key = (
                installation.scope.clone(),
                installation.agent_type_name.clone(),
                installation.tool_name.clone(),
            );
            grouped.entry(key).or_default().push(
                installation.into_model().map_err(|error| {
                    RepoError::InternalError(anyhow::anyhow!(error.to_string()))
                })?,
            );
        }
        let mut result = DeploymentMiddlewareIdentity {
            registered: snapshot.registered_middlewares.into_value(),
            compatibility_mode: super::model::deployment::compatibility_mode(
                &snapshot.compatibility_mode,
            )
            .map_err(|error| RepoError::InternalError(anyhow::anyhow!(error.to_string())))?,
            published: names
                .iter()
                .filter(|row| row.kind == "published")
                .map(|row| {
                    ToolMiddlewareName::try_from(row.middleware_name.as_str())
                        .map_err(|error| RepoError::InternalError(anyhow::anyhow!(error)))
                })
                .collect::<Result<_, _>>()?,
            remote: names
                .iter()
                .filter(|row| row.kind == "remote")
                .map(|row| {
                    ToolMiddlewareName::try_from(row.middleware_name.as_str())
                        .map_err(|error| RepoError::InternalError(anyhow::anyhow!(error)))
                })
                .collect::<Result<_, _>>()?,
            ..Default::default()
        };
        let universal_count = bindings
            .iter()
            .filter(|binding| binding.scope == "universal")
            .count();
        if universal_count != 1 {
            return Err(RepoError::InternalError(anyhow::anyhow!(
                "deployment middleware snapshot must have exactly one universal binding, found {universal_count}"
            )));
        }
        for binding in bindings {
            let middleware = binding.has_installations.then(|| {
                grouped
                    .remove(&(
                        binding.scope.clone(),
                        binding.agent_type_name.clone(),
                        binding.tool_name.clone(),
                    ))
                    .unwrap_or_default()
            });
            if binding.scope == "universal" {
                result.universal = middleware.ok_or_else(|| {
                    RepoError::InternalError(anyhow::anyhow!(
                        "deployment middleware universal binding is missing its installation list"
                    ))
                })?;
                continue;
            }
            let input = golem_common::model::tool::ToolBindingInput {
                config_keys_readable: binding.config_keys_readable.into_value(),
                secret_keys_readable: binding.secret_keys_readable.into_value(),
                secret_keys_revealable: binding.secret_keys_revealable.into_value(),
                middleware,
                middleware_merge_mode: binding
                    .merge_mode
                    .as_deref()
                    .map(super::model::deployment::merge_mode)
                    .transpose()
                    .map_err(|error| {
                        RepoError::InternalError(anyhow::anyhow!(error.to_string()))
                    })?,
                ..Default::default()
            };
            let tool = ToolName::try_from(binding.tool_name.as_str())
                .map_err(|error| RepoError::InternalError(anyhow::anyhow!(error)))?;
            if binding.scope == "environment" {
                result.environment_bindings.insert(tool, input);
            } else if binding.scope == "agent" {
                result
                    .agent_bindings
                    .entry(golem_common::model::agent::AgentTypeName(
                        binding.agent_type_name,
                    ))
                    .or_default()
                    .insert(tool, input);
            } else {
                return Err(RepoError::InternalError(anyhow::anyhow!(
                    "invalid deployment middleware binding scope {}",
                    binding.scope
                )));
            }
        }
        Ok(result)
    }

    async fn get_staged_components(
        api: &mut Self::Api,
        environment_id: Uuid,
    ) -> RepoResult<Vec<ComponentRevisionIdentityRecord>> {
        api.fetch_all_as(
            sqlx::query_as(indoc! { r#"
                SELECT c.component_id, c.name, cr.revision_id, cr.hash
                FROM components c
                JOIN component_revisions cr
                    ON cr.component_id = c.component_id
                    AND cr.revision_id = c.current_revision_id
                WHERE c.environment_id = $1 AND c.deleted_at IS NULL
            "#})
            .bind(environment_id),
        )
        .await
    }

    async fn get_staged_http_api_deployments(
        api: &mut Self::Api,
        environment_id: Uuid,
    ) -> RepoResult<Vec<HttpApiDeploymentRevisionIdentityRecord>> {
        api.fetch_all_as(
            sqlx::query_as(indoc! { r#"
                    SELECT d.http_api_deployment_id, d.domain, dr.revision_id, dr.hash
                    FROM http_api_deployments d
                    JOIN http_api_deployment_revisions dr
                        ON d.http_api_deployment_id = dr.http_api_deployment_id
                        AND d.current_revision_id = dr.revision_id
                    WHERE d.environment_id = $1 AND d.deleted_at IS NULL
                "#})
            .bind(environment_id),
        )
        .await
    }

    async fn get_staged_mcp_deployments(
        api: &mut Self::Api,
        environment_id: Uuid,
    ) -> RepoResult<Vec<McpDeploymentRevisionIdentityRecord>> {
        api.fetch_all_as(
            sqlx::query_as(indoc! { r#"
                    SELECT d.mcp_deployment_id, d.domain, dr.revision_id, dr.hash
                    FROM mcp_deployments d
                    JOIN mcp_deployment_revisions dr
                        ON d.mcp_deployment_id = dr.mcp_deployment_id
                        AND d.current_revision_id = dr.revision_id
                    WHERE d.environment_id = $1 AND d.deleted_at IS NULL
                "#})
            .bind(environment_id),
        )
        .await
    }

    async fn get_staged_tools(
        api: &mut Self::Api,
        environment_id: Uuid,
    ) -> RepoResult<Vec<DeploymentToolIdentityRecord>> {
        api.fetch_all_as(
            sqlx::query_as(indoc! { r#"
                SELECT r.tool_name, d.tool_release_id, r.published, r.deployment_hash
                FROM current_deployments cd
                JOIN current_deployment_revisions cdr
                    ON cdr.environment_id = cd.environment_id
                    AND cdr.revision_id = cd.current_revision_id
                JOIN deployment_registered_tools r
                    ON r.environment_id = cdr.environment_id
                    AND r.deployment_revision_id = cdr.deployment_revision_id
                JOIN tool_declaration_revisions d ON d.environment_id = r.environment_id
                    AND d.tool_name = r.tool_name AND d.declaration_revision_id = r.declaration_revision_id
                WHERE cd.environment_id = $1
                ORDER BY r.tool_name
            "#})
            .bind(environment_id),
        )
        .await
    }

    async fn get_staged_mcp_imports(
        api: &mut Self::Api,
        environment_id: Uuid,
    ) -> RepoResult<Vec<DeploymentMcpImportIdentityRecord>> {
        api.fetch_all_as(
            sqlx::query_as(indoc! { r#"
                SELECT r.import_index, r.import_hash
                FROM current_deployments cd
                JOIN current_deployment_revisions cdr
                    ON cdr.environment_id = cd.environment_id
                    AND cdr.revision_id = cd.current_revision_id
                JOIN deployment_mcp_imports r
                    ON r.environment_id = cdr.environment_id
                    AND r.deployment_revision_id = cdr.deployment_revision_id
                WHERE cd.environment_id = $1
                ORDER BY r.import_index
            "#})
            .bind(environment_id),
        )
        .await
    }

    async fn create_deployment_component_revision(
        tx: &mut Self::Tx,
        environment_id: Uuid,
        deployment_revision_id: i64,
        component: &DeploymentComponentRevisionRecord,
    ) -> RepoResult<()> {
        tx.execute(
            sqlx::query(indoc! { r#"
                INSERT INTO deployment_component_revisions
                    (environment_id, deployment_revision_id, component_id, component_revision_id)
                VALUES ($1, $2, $3, $4)
            "#})
            .bind(environment_id)
            .bind(deployment_revision_id)
            .bind(component.component_id)
            .bind(component.component_revision_id),
        )
        .await
        .map(|_| ())
    }

    async fn create_deployment_http_api_deployment_revision(
        tx: &mut Self::Tx,
        http_api_deployment: &DeploymentHttpApiDeploymentRevisionRecord,
    ) -> RepoResult<()> {
        tx.execute(
            sqlx::query(indoc! { r#"
                INSERT INTO deployment_http_api_deployment_revisions
                    (environment_id, deployment_revision_id, http_api_deployment_id, http_api_deployment_revision_id)
                VALUES ($1, $2, $3, $4)
            "#})
                .bind(http_api_deployment.environment_id)
                .bind(http_api_deployment.deployment_revision_id)
                .bind(http_api_deployment.http_api_deployment_id)
                .bind(http_api_deployment.http_api_deployment_revision_id)
        )
            .await?;

        Ok(())
    }

    async fn create_deployment_mcp_deployment_revision(
        tx: &mut Self::Tx,
        mcp_deployment: &DeploymentMcpDeploymentRevisionRecord,
    ) -> RepoResult<()> {
        tx.execute(
            sqlx::query(indoc! { r#"
                INSERT INTO deployment_mcp_deployment_revisions
                    (environment_id, deployment_revision_id, mcp_deployment_id, mcp_deployment_revision_id)
                VALUES ($1, $2, $3, $4)
            "#})
                .bind(mcp_deployment.environment_id)
                .bind(mcp_deployment.deployment_revision_id)
                .bind(mcp_deployment.mcp_deployment_id)
                .bind(mcp_deployment.mcp_deployment_revision_id)
        )
            .await?;

        Ok(())
    }

    async fn create_deployment_mcp(
        tx: &mut Self::Tx,
        mcp: &DeploymentCompiledMcpRecord,
    ) -> RepoResult<()> {
        tx.execute(
            sqlx::query(indoc! { r#"
                INSERT INTO deployment_compiled_mcp
                    (account_id, environment_id, deployment_revision_id, domain, mcp_data)
                VALUES ($1, $2, $3, $4, $5)
            "#})
            .bind(mcp.account_id)
            .bind(mcp.environment_id)
            .bind(mcp.deployment_revision_id)
            .bind(&mcp.domain)
            .bind(&mcp.mcp_data),
        )
        .await?;

        Ok(())
    }

    async fn create_deployment_mcp_import(
        tx: &mut Self::Tx,
        mcp_import: &super::model::deployment::DeploymentMcpImportCreationRecord,
    ) -> RepoResult<()> {
        let deployment = &mcp_import.deployment;
        let mut import_config = deployment.import_config.value().clone();
        if let Some(card) = &mcp_import.new_initial_card {
            import_config.issued_initial_card = Some(Self::issue_initial_card(tx, card).await?);
        }
        tx.execute(
            sqlx::query(indoc! { r#"
                INSERT INTO deployment_mcp_imports
                    (environment_id, deployment_revision_id, import_index, import_hash,
                     import_config, inline_credential)
                VALUES ($1, $2, $3, $4, $5, $6)
            "#})
            .bind(deployment.environment_id)
            .bind(deployment.deployment_revision_id)
            .bind(deployment.import_index)
            .bind(deployment.import_hash)
            .bind(Blob::new(import_config))
            .bind(&mcp_import.inline_credential),
        )
        .await?;
        Ok(())
    }

    async fn issue_initial_card(
        tx: &mut Self::Tx,
        card: &CardRecord,
    ) -> RepoResult<PolymorphicCard> {
        let mut issued: PolymorphicCard = card.clone().try_into()?;
        let mut parents = issued.parent_ids.clone();
        let mut visited = HashSet::new();
        let now = jiff::Timestamp::now();
        while let Some(parent_id) = parents.pop() {
            if !visited.insert(parent_id) {
                continue;
            }
            let parent: CardRecord = tx
                .fetch_optional_as(
                    sqlx::query_as(indoc! { r#"
                        SELECT card_id, data, created_at, expires_at, system_card, managed_by
                        FROM cards WHERE card_id = $1
                    "#})
                    .bind(parent_id.0),
                )
                .await?
                .ok_or_else(|| {
                    RepoError::InternalError(CardRepoError::ParentNotFound(parent_id.0).into())
                })?;
            let parent: StoredCard = parent.try_into()?;
            if let Some(expiry) = parent.expires_at() {
                if expiry <= now {
                    return Err(RepoError::InternalError(
                        CardRepoError::ParentNotFound(parent_id.0).into(),
                    ));
                }
                issued.expires_at = Some(issued.expires_at.map_or(expiry, |at| at.min(expiry)));
            }
            parents.extend_from_slice(parent.parent_ids());
        }
        let issued = DbCardRepo::<PostgresPool>::create_in_tx(
            tx,
            CardRecord::polymorphic_creation(issued, None),
        )
        .await
        .map_err(|error| RepoError::InternalError(anyhow::Error::new(error)))?;
        Ok(issued.try_into()?)
    }

    async fn create_deployment_compiled_route(
        tx: &mut Self::Tx,
        compiled_route: &DeploymentCompiledRouteRecord,
    ) -> RepoResult<()> {
        tx.execute(
            sqlx::query(indoc! { r#"
                INSERT INTO deployment_compiled_routes
                    (environment_id, deployment_revision_id, domain, route_id, security_scheme, compiled_route)
                VALUES ($1, $2, $3, $4, $5, $6)
            "#})
                .bind(compiled_route.environment_id)
                .bind(compiled_route.deployment_revision_id)
                .bind(&compiled_route.domain)
                .bind(compiled_route.route_id)
                .bind(&compiled_route.security_scheme)
                .bind(&compiled_route.compiled_route)
        )
            .await?;

        Ok(())
    }

    async fn create_deployment_registered_agent_type(
        tx: &mut Self::Tx,
        registered_agent_type: &DeploymentRegisteredAgentTypeRecord,
    ) -> RepoResult<()> {
        tx.execute(
            sqlx::query(indoc! { r#"
                INSERT INTO deployment_registered_agent_types
                    (environment_id, deployment_revision_id,
                     agent_type_name, canonical_agent_type_name,
                     component_id, component_revision_id,
                     webhook_prefix_authority_and_path, agent_type)
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
            "#})
            .bind(registered_agent_type.environment_id)
            .bind(registered_agent_type.deployment_revision_id)
            .bind(&registered_agent_type.agent_type_name)
            .bind(&registered_agent_type.canonical_agent_type_name)
            .bind(registered_agent_type.component_id)
            .bind(registered_agent_type.component_revision_id)
            .bind(&registered_agent_type.webhook_prefix_authority_and_path)
            .bind(&registered_agent_type.agent_type),
        )
        .await?;

        Ok(())
    }

    async fn create_deployment_registered_tool(
        tx: &mut Self::Tx,
        registered_tool: &DeploymentRegisteredToolRecord,
    ) -> RepoResult<()> {
        if !matches!(
            (
                registered_tool.tool_release_id,
                registered_tool.published,
                registered_tool.deployment_hash
            ),
            (None, false, None) | (Some(_), true, None) | (Some(_), false, Some(_))
        ) {
            return Err(anyhow::anyhow!(
                "invalid deployment tool identity for {}",
                registered_tool.tool_name
            )
            .into());
        }
        let mut pins = serde_json::to_value(registered_tool.declaration_middlewares.value())
            .map_err(anyhow::Error::from)?;
        for pin in pins
            .as_array_mut()
            .expect("middleware pins serialize as an array")
        {
            pin.as_object_mut()
                .expect("middleware pin serializes as an object")
                .remove("deploymentRevision");
        }
        let fingerprint = SqlBlake3Hash::new(blake3::hash(
            &serde_json::to_vec(&serde_json::json!({
                "release": registered_tool.tool_release_id,
                "shell": registered_tool.shell,
                "sourceKind": registered_tool.source_kind,
                "component": registered_tool.component_id,
                "componentRevision": registered_tool.component_revision_id,
                "componentName": registered_tool.component_name,
                "hostTool": registered_tool.host_tool_id,
                "implementationVersion": registered_tool.implementation_version,
                "owner": registered_tool.owner_account_id,
                "email": registered_tool.owner_account_email,
                "definition": registered_tool.tool_definition.value(),
                "configuration": registered_tool.configuration.value(),
                "initialCard": registered_tool.initial_card.as_ref().map(|card| card.value().card_id),
                "metadataVersion": registered_tool.metadata_version,
                "metadataDigest": registered_tool.metadata_digest.to_string(),
                "middlewares": pins,
            }))
            .map_err(anyhow::Error::from)?,
        ));
        let existing: Option<(i64,)> = tx.fetch_optional_as(
            sqlx::query_as("SELECT declaration_revision_id FROM tool_declaration_revisions WHERE environment_id = $1 AND tool_name = $2 AND fingerprint = $3")
                .bind(registered_tool.environment_id).bind(&registered_tool.tool_name).bind(fingerprint),
        ).await?;
        let revision = if let Some((revision,)) = existing {
            revision
        } else {
            let (revision,): (i64,) = tx.fetch_one_as(
                sqlx::query_as("SELECT COALESCE(MAX(declaration_revision_id), -1) + 1 FROM tool_declaration_revisions WHERE environment_id = $1 AND tool_name = $2")
                    .bind(registered_tool.environment_id).bind(&registered_tool.tool_name),
            ).await?;
            tx.execute(
            sqlx::query(indoc! { r#"
                INSERT INTO tool_declaration_revisions
                    (environment_id, declaration_revision_id, tool_name,
                     tool_release_id, source_kind,
                     component_id, component_revision_id, component_name,
                     host_tool_id, implementation_version,
                     owner_account_id, owner_account_email,
                     tool_definition, configuration, initial_card, declaration_middlewares,
                     metadata_version, metadata_digest,
                     fingerprint, shell)
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20)
            "#})
            .bind(registered_tool.environment_id)
            .bind(revision)
            .bind(&registered_tool.tool_name)
            .bind(registered_tool.tool_release_id)
            .bind(registered_tool.source_kind)
            .bind(registered_tool.component_id)
            .bind(registered_tool.component_revision_id)
            .bind(&registered_tool.component_name)
            .bind(&registered_tool.host_tool_id)
            .bind(&registered_tool.implementation_version)
            .bind(registered_tool.owner_account_id)
            .bind(&registered_tool.owner_account_email)
            .bind(&registered_tool.tool_definition)
            .bind(&registered_tool.configuration)
            .bind(&registered_tool.initial_card)
            .bind(&registered_tool.declaration_middlewares)
            .bind(&registered_tool.metadata_version)
            .bind(registered_tool.metadata_digest)
            .bind(fingerprint)
            .bind(registered_tool.shell),
        )
        .await?;
            revision
        };
        tx.execute(sqlx::query("INSERT INTO deployment_registered_tools (environment_id, deployment_revision_id, tool_name, declaration_revision_id, published, deployment_hash) VALUES ($1, $2, $3, $4, $5, $6)")
            .bind(registered_tool.environment_id)
            .bind(registered_tool.deployment_revision_id)
            .bind(&registered_tool.tool_name)
            .bind(revision)
            .bind(registered_tool.published)
            .bind(registered_tool.deployment_hash)).await?;
        Ok(())
    }

    async fn create_deployment_agent_tool_binding(
        tx: &mut Self::Tx,
        agent_tool_binding: &DeploymentAgentToolBindingRecord,
    ) -> RepoResult<()> {
        tx.execute(
            sqlx::query(indoc! { r#"
                INSERT INTO deployment_tool_bindings
                    (environment_id, deployment_revision_id, binding_owner,
                     tool_name)
                VALUES ($1, $2, $3, $4)
            "#})
            .bind(agent_tool_binding.environment_id)
            .bind(agent_tool_binding.deployment_revision_id)
            .bind(&agent_tool_binding.binding_owner)
            .bind(&agent_tool_binding.tool_name),
        )
        .await?;

        Ok(())
    }

    async fn set_current_deployment_internal(
        tx: &mut Self::Tx,
        user_account_id: Uuid,
        environment_id: Uuid,
        deployment_revision_id: i64,
    ) -> Result<CurrentDeploymentRevisionRecord, DeployRepoError> {
        let opt_row = tx
            .fetch_optional(
                sqlx::query(indoc! { r#"
                    SELECT revision_id FROM current_deployment_revisions
                    WHERE environment_id = $1
                    ORDER BY revision_id DESC
                    LIMIT 1
                "#})
                .bind(environment_id),
            )
            .await?;

        let revision_id: i64 = match opt_row {
            Some(row) => row.try_get::<i64, _>(0).map_err(RepoError::from)? + 1,
            None => 0,
        };

        let revision: CurrentDeploymentRevisionRecord = tx
            .fetch_one_as(
                sqlx::query_as(indoc! { r#"
                    INSERT INTO current_deployment_revisions
                    (environment_id, revision_id, created_at, created_by, deployment_revision_id)
                    VALUES ($1, $2, $3, $4, $5)
                    RETURNING environment_id, revision_id, created_at, created_by, deployment_revision_id
                "#})
                .bind(environment_id)
                .bind(revision_id)
                .bind_revision_audit(RevisionAuditFields::new(user_account_id))
                .bind(deployment_revision_id)
            )
            .await
            .to_error_on_unique_violation(DeployRepoError::ConcurrentModification)?;

        tx.execute(
            sqlx::query(indoc! { r#"
                INSERT INTO current_deployments (environment_id, current_revision_id)
                VALUES ($1, $2)
                ON CONFLICT (environment_id)
                DO UPDATE SET current_revision_id = excluded.current_revision_id
            "#})
            .bind(environment_id)
            .bind(revision_id),
        )
        .await?;

        Ok(revision)
    }

    async fn get_deployed_components(
        &self,
        environment_id: Uuid,
        revision_id: i64,
    ) -> RepoResult<Vec<ComponentRevisionIdentityRecord>> {
        self.with_ro("get_deployed_components")
            .fetch_all_as(
                sqlx::query_as(indoc! { r#"
                    SELECT c.component_id, c.name, cr.revision_id, cr.hash
                    FROM components c
                    JOIN component_revisions cr ON c.component_id = cr.component_id
                    JOIN deployment_component_revisions dcr
                        ON dcr.component_id = c.component_id AND dcr.component_revision_id = cr.revision_id
                    WHERE dcr.environment_id = $1 AND dcr.deployment_revision_id = $2
                    ORDER BY c.name
                "#})
                    .bind(environment_id)
                    .bind(revision_id),
            )
            .await
    }

    async fn get_deployed_http_api_deployments(
        &self,
        environment_id: Uuid,
        revision_id: i64,
    ) -> RepoResult<Vec<HttpApiDeploymentRevisionIdentityRecord>> {
        let deployments: Vec<HttpApiDeploymentRevisionIdentityRecord> = self.with_ro("get_deployed_http_api_deployments - deployments")
            .fetch_all_as(
                sqlx::query_as(indoc! { r#"
                    SELECT had.http_api_deployment_id, had.domain, hadr.revision_id, hadr.hash
                    FROM http_api_deployments had
                    JOIN http_api_deployment_revisions hadr ON had.http_api_deployment_id = hadr.http_api_deployment_id
                    JOIN deployment_http_api_deployment_revisions dhadr
                        ON dhadr.http_api_deployment_id = hadr.http_api_deployment_id
                            AND dhadr.http_api_deployment_revision_id = hadr.revision_id
                    WHERE dhadr.environment_id = $1 AND dhadr.deployment_revision_id = $2
                    ORDER BY had.domain
                "#})
                    .bind(environment_id)
                    .bind(revision_id),
            )
            .await?;

        Ok(deployments)
    }

    async fn get_deployed_mcp_deployments(
        &self,
        environment_id: Uuid,
        revision_id: i64,
    ) -> RepoResult<Vec<McpDeploymentRevisionIdentityRecord>> {
        let deployments: Vec<McpDeploymentRevisionIdentityRecord> = self.with_ro("get_deployed_mcp_deployments - deployments")
            .fetch_all_as(
                sqlx::query_as(indoc! { r#"
                    SELECT md.mcp_deployment_id, md.domain, mdr.revision_id, mdr.hash
                    FROM mcp_deployments md
                    JOIN mcp_deployment_revisions mdr ON md.mcp_deployment_id = mdr.mcp_deployment_id
                    JOIN deployment_mcp_deployment_revisions dmdr
                        ON dmdr.mcp_deployment_id = mdr.mcp_deployment_id
                            AND dmdr.mcp_deployment_revision_id = mdr.revision_id
                    WHERE dmdr.environment_id = $1 AND dmdr.deployment_revision_id = $2
                    ORDER BY md.domain
                "#})
                    .bind(environment_id)
                    .bind(revision_id),
            )
            .await?;

        Ok(deployments)
    }

    async fn version_exists(&self, environment_id: Uuid, version: &str) -> RepoResult<bool> {
        Ok(self
            .with_ro("version_exists")
            .fetch_optional(
                sqlx::query(indoc! { r#"
                    SELECT 1 FROM deployment_revisions
                    WHERE environment_id = $1 AND version = $2
                    LIMIT 1
                "#})
                .bind(environment_id)
                .bind(version),
            )
            .await?
            .is_some())
    }
}

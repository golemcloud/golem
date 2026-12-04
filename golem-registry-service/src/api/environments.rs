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

use super::ApiResult;
use crate::services::auth::AuthService;
use crate::services::component::ComponentWriteService;
use crate::services::deployment::{DeploymentService, DeploymentWriteService};
use crate::services::environment::EnvironmentService;
use golem_common::model::Page;
use golem_common::model::agent::{
    AgentTypeName, DeployedRegisteredAgentType, InitialAgentFileUpload,
};
use golem_common::model::application::ApplicationId;
use golem_common::model::deployment::{
    CurrentDeployment, Deployment, DeploymentCreation, DeploymentPlan, DeploymentRevision,
    DeploymentRollback, DeploymentSummary, DeploymentVersion,
};
use golem_common::model::environment::*;
use golem_common::model::poem::NoContentResponse;
use golem_common::model::tool::{DeployedRegisteredTool, ToolName};
use golem_common::model::tool_middleware::{RegisteredToolMiddleware, ToolMiddlewareName};
use golem_common::recorded_http_api_request;
use golem_service_base::api_tags::ApiTags;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::auth::GolemSecurityScheme;
use golem_service_base::poem::TempFileUpload;
use poem_openapi::param::{Path, Query};
use poem_openapi::payload::Json;
use poem_openapi::{Multipart, OpenApi};
use std::sync::Arc;
use tracing::Instrument;

pub struct EnvironmentsApi {
    environment_service: Arc<EnvironmentService>,
    deployment_service: Arc<DeploymentService>,
    deployment_write_service: Arc<DeploymentWriteService>,
    component_write_service: Arc<ComponentWriteService>,
    auth_service: Arc<AuthService>,
}

#[OpenApi(
    prefix_path = "/v1",
    tag = ApiTags::RegistryService,
    tag = ApiTags::Environment
)]
impl EnvironmentsApi {
    pub fn new(
        environment_service: Arc<EnvironmentService>,
        deployment_service: Arc<DeploymentService>,
        deployment_write_service: Arc<DeploymentWriteService>,
        component_write_service: Arc<ComponentWriteService>,
        auth_service: Arc<AuthService>,
    ) -> Self {
        Self {
            environment_service,
            deployment_service,
            deployment_write_service,
            component_write_service,
            auth_service,
        }
    }

    /// Upload a content-addressed initial agent file for deployment in this environment
    #[oai(
        path = "/envs/:environment_id/initial-agent-files",
        method = "post",
        operation_id = "upload_environment_initial_agent_file"
    )]
    async fn upload_environment_initial_agent_file(
        &self,
        environment_id: Path<EnvironmentId>,
        payload: UploadInitialAgentFileRequest,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<InitialAgentFileUpload>> {
        let record = recorded_http_api_request!(
            "upload_environment_initial_agent_file",
            environment_id = environment_id.0.to_string(),
        );
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let result = async {
            let file = Arc::new(payload.file.into_file());
            Ok(Json(
                self.component_write_service
                    .upload_initial_agent_file(environment_id.0, file, &auth)
                    .await?,
            ))
        }
        .instrument(record.span.clone())
        .await;
        record.result(result)
    }

    /// Create an application environment
    #[oai(
        path = "/apps/:application_id/envs",
        method = "post",
        operation_id = "create_environment",
        tag = ApiTags::Application
    )]
    pub async fn create_environment(
        &self,
        application_id: Path<ApplicationId>,
        data: Json<EnvironmentCreation>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Environment>> {
        let record = recorded_http_api_request!(
            "create_environment",
            application_id = application_id.0.to_string(),
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .create_environment_internal(application_id.0, data.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn create_environment_internal(
        &self,
        application_id: ApplicationId,
        data: EnvironmentCreation,
        auth: AuthCtx,
    ) -> ApiResult<Json<Environment>> {
        let result = self
            .environment_service
            .create(application_id, data, &auth)
            .await?;

        Ok(Json(result))
    }

    /// Get application environment by name
    #[oai(
        path = "/apps/:application_id/envs/:environment_name",
        method = "get",
        operation_id = "get_application_environment",
        tag = ApiTags::Application
    )]
    pub async fn get_application_environment(
        &self,
        application_id: Path<ApplicationId>,
        environment_name: Path<String>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Environment>> {
        let record = recorded_http_api_request!(
            "get_application_environment",
            application_id = application_id.0.to_string(),
            environment_name = environment_name.0
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .get_application_environment_internal(application_id.0, environment_name.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn get_application_environment_internal(
        &self,
        application_id: ApplicationId,
        environment_name: String,
        auth: AuthCtx,
    ) -> ApiResult<Json<Environment>> {
        let environment = self
            .environment_service
            .get_in_application(application_id, &EnvironmentName(environment_name), &auth)
            .await?;
        Ok(Json(environment))
    }

    /// List all application environments
    #[oai(
        path = "/apps/:application_id/envs",
        method = "get",
        operation_id = "list_application_environments",
        tag = ApiTags::Application
    )]
    pub async fn list_application_environments(
        &self,
        application_id: Path<ApplicationId>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Page<Environment>>> {
        let record = recorded_http_api_request!(
            "list_application_environments",
            application_id = application_id.0.to_string()
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .list_application_environments_internal(application_id.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn list_application_environments_internal(
        &self,
        application_id: ApplicationId,
        auth: AuthCtx,
    ) -> ApiResult<Json<Page<Environment>>> {
        let environments = self
            .environment_service
            .list_in_application(application_id, &auth)
            .await?;

        Ok(Json(Page {
            values: environments,
        }))
    }

    /// Get environment by id.
    #[oai(
        path = "/envs/:environment_id",
        method = "get",
        operation_id = "get_environment"
    )]
    pub async fn get_environment(
        &self,
        environment_id: Path<EnvironmentId>,
        /// Also find a deleted environment. Without it, a deleted environment is not found.
        include_deleted: Query<Option<bool>>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Environment>> {
        let record = recorded_http_api_request!(
            "get_environment",
            environment_id = environment_id.0.to_string()
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .get_environment_internal(environment_id.0, include_deleted.0.unwrap_or(false), auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn get_environment_internal(
        &self,
        environment_id: EnvironmentId,
        include_deleted: bool,
        auth: AuthCtx,
    ) -> ApiResult<Json<Environment>> {
        let environment = self
            .environment_service
            .get(environment_id, include_deleted, &auth)
            .await?;
        Ok(Json(environment))
    }

    /// Update environment by id.
    #[oai(
        path = "/envs/:environment_id",
        method = "patch",
        operation_id = "update_environment"
    )]
    pub async fn update_environment(
        &self,
        environment_id: Path<EnvironmentId>,
        payload: Json<EnvironmentUpdate>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Environment>> {
        let record = recorded_http_api_request!(
            "update_environment",
            environment_id = environment_id.0.to_string()
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .update_environment_internal(environment_id.0, payload.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn update_environment_internal(
        &self,
        environment_id: EnvironmentId,
        payload: EnvironmentUpdate,
        auth: AuthCtx,
    ) -> ApiResult<Json<Environment>> {
        let result = self
            .environment_service
            .update(environment_id, payload, &auth)
            .await?;
        Ok(Json(result))
    }

    /// Delete environment by id.
    #[oai(
        path = "/envs/:environment_id",
        method = "delete",
        operation_id = "delete_environment"
    )]
    pub async fn delete_environment(
        &self,
        environment_id: Path<EnvironmentId>,
        current_revision: Query<EnvironmentRevision>,
        token: GolemSecurityScheme,
    ) -> ApiResult<NoContentResponse> {
        let record = recorded_http_api_request!(
            "delete_environment",
            environment_id = environment_id.0.to_string()
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .delete_environment_internal(environment_id.0, current_revision.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn delete_environment_internal(
        &self,
        environment_id: EnvironmentId,
        current_revision: EnvironmentRevision,
        auth: AuthCtx,
    ) -> ApiResult<NoContentResponse> {
        self.environment_service
            .delete(environment_id, current_revision, &auth)
            .await?;
        Ok(NoContentResponse::NoContent)
    }

    /// Restore a deleted environment before its restore deadline.
    #[oai(
        path = "/envs/:environment_id/restore",
        method = "post",
        operation_id = "restore_environment"
    )]
    pub async fn restore_environment(
        &self,
        environment_id: Path<EnvironmentId>,
        current_revision: Query<EnvironmentRevision>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Environment>> {
        let record = recorded_http_api_request!(
            "restore_environment",
            environment_id = environment_id.0.to_string()
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .restore_environment_internal(environment_id.0, current_revision.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn restore_environment_internal(
        &self,
        environment_id: EnvironmentId,
        current_revision: EnvironmentRevision,
        auth: AuthCtx,
    ) -> ApiResult<Json<Environment>> {
        let environment = self
            .environment_service
            .restore(environment_id, current_revision, &auth)
            .await?;
        Ok(Json(environment))
    }

    /// Get the current deployment plan
    #[oai(
        path = "/envs/:environment_id/plan",
        method = "get",
        operation_id = "get_environment_deployment_plan"
    )]
    async fn get_environment_deployment_plan(
        &self,
        environment_id: Path<EnvironmentId>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<DeploymentPlan>> {
        let record = recorded_http_api_request!(
            "get_environment_deployment_plan",
            environment_id = environment_id.0.to_string(),
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .get_environment_deployment_plan_internal(environment_id.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn get_environment_deployment_plan_internal(
        &self,
        environment_id: EnvironmentId,
        auth: AuthCtx,
    ) -> ApiResult<Json<DeploymentPlan>> {
        let deployment_plan = self
            .deployment_service
            .get_current_deployment_plan(environment_id, &auth)
            .await?;
        Ok(Json(deployment_plan))
    }

    /// Rollback an environment to a previous deployment
    #[oai(
        path = "/envs/:environment_id/current-deployment",
        method = "put",
        operation_id = "rollback_environment",
        tag = ApiTags::Deployment
    )]
    async fn rollback_environment(
        &self,
        environment_id: Path<EnvironmentId>,
        payload: Json<DeploymentRollback>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<CurrentDeployment>> {
        let record = recorded_http_api_request!(
            "rollback_environment",
            environment_id = environment_id.0.to_string(),
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .rollback_environment_internal(environment_id.0, payload.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn rollback_environment_internal(
        &self,
        environment_id: EnvironmentId,
        payload: DeploymentRollback,
        auth: AuthCtx,
    ) -> ApiResult<Json<CurrentDeployment>> {
        let current_deployment = self
            .deployment_write_service
            .rollback_environment(environment_id, payload, &auth)
            .await?;

        Ok(Json(current_deployment))
    }

    /// List all deployments in this environment
    #[oai(
        path = "/envs/:environment_id/deployments",
        method = "get",
        operation_id = "list_deployments",
        tag = ApiTags::Deployment
    )]
    async fn list_deployments(
        &self,
        environment_id: Path<EnvironmentId>,
        version: Query<Option<DeploymentVersion>>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Page<Deployment>>> {
        let record = recorded_http_api_request!(
            "list_deployments",
            environment_id = environment_id.0.to_string(),
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .list_deployments_internal(environment_id.0, version.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn list_deployments_internal(
        &self,
        environment_id: EnvironmentId,
        version: Option<DeploymentVersion>,
        auth: AuthCtx,
    ) -> ApiResult<Json<Page<Deployment>>> {
        let deployments = self
            .deployment_service
            .list_deployments(environment_id, version, &auth)
            .await?;
        Ok(Json(Page {
            values: deployments,
        }))
    }

    /// Deploy the current staging area of this environment
    #[oai(
        path = "/envs/:environment_id/deployments",
        method = "post",
        operation_id = "deploy_environment",
        tag = ApiTags::Deployment
    )]
    async fn deploy_environment(
        &self,
        environment_id: Path<EnvironmentId>,
        payload: Json<DeploymentCreation>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<CurrentDeployment>> {
        let record = recorded_http_api_request!(
            "deploy_environment",
            environment_id = environment_id.0.to_string(),
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .deploy_environment_internal(environment_id.0, payload.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn deploy_environment_internal(
        &self,
        environment_id: EnvironmentId,
        payload: DeploymentCreation,
        auth: AuthCtx,
    ) -> ApiResult<Json<CurrentDeployment>> {
        let deployment = self
            .deployment_write_service
            .create_deployment(environment_id, payload, &auth)
            .await?;
        Ok(Json(deployment))
    }

    /// Get the deployment summary of a deployed deployment
    #[oai(
        path = "/envs/:environment_id/deployments/:deployment_id/summary",
        method = "get",
        operation_id = "get_deployment_summary"
    )]
    async fn get_deployment_summary(
        &self,
        environment_id: Path<EnvironmentId>,
        deployment_id: Path<DeploymentRevision>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<DeploymentSummary>> {
        let record = recorded_http_api_request!(
            "get_deployment_summary",
            environment_id = environment_id.0.to_string(),
            deployment_id = deployment_id.0.to_string(),
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .get_deployment_summary_internal(environment_id.0, deployment_id.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn get_deployment_summary_internal(
        &self,
        environment_id: EnvironmentId,
        deployment_id: DeploymentRevision,
        auth: AuthCtx,
    ) -> ApiResult<Json<DeploymentSummary>> {
        let deployment_plan = self
            .deployment_service
            .get_deployment_summary(environment_id, deployment_id, &auth)
            .await?;
        Ok(Json(deployment_plan))
    }

    /// List all registered agent types in a deployment
    #[oai(
        path = "/envs/:environment_id/deployments/:deployment_id/agent-types",
        method = "get",
        operation_id = "list_deployment_agent_types"
    )]
    async fn list_deployment_agent_types(
        &self,
        environment_id: Path<EnvironmentId>,
        deployment_id: Path<DeploymentRevision>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Page<DeployedRegisteredAgentType>>> {
        let record = recorded_http_api_request!(
            "list_deployment_agent_types",
            environment_id = environment_id.0.to_string(),
            deployment_id = deployment_id.0.to_string(),
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .list_deployment_agent_types_internal(environment_id.0, deployment_id.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn list_deployment_agent_types_internal(
        &self,
        environment_id: EnvironmentId,
        deployment_id: DeploymentRevision,
        auth: AuthCtx,
    ) -> ApiResult<Json<Page<DeployedRegisteredAgentType>>> {
        let agent_types = self
            .deployment_service
            .list_deployment_agent_types(environment_id, deployment_id, &auth)
            .await?;
        Ok(Json(Page {
            values: agent_types,
        }))
    }

    /// Get a registered agent type in a deployment
    #[oai(
        path = "/envs/:environment_id/deployments/:deployment_id/agent-types/:agent_type_name",
        method = "get",
        operation_id = "get_deployment_agent_type"
    )]
    async fn get_deployment_agent_type(
        &self,
        environment_id: Path<EnvironmentId>,
        deployment_id: Path<DeploymentRevision>,
        agent_type_name: Path<AgentTypeName>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<DeployedRegisteredAgentType>> {
        let record = recorded_http_api_request!(
            "get_deployment_agent_type",
            environment_id = environment_id.0.to_string(),
            deployment_id = deployment_id.0.to_string(),
            agent_type_name = agent_type_name.0.to_string(),
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .get_deployment_agent_type_internal(
                environment_id.0,
                deployment_id.0,
                agent_type_name.0,
                auth,
            )
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn get_deployment_agent_type_internal(
        &self,
        environment_id: EnvironmentId,
        deployment_id: DeploymentRevision,
        agent_type_name: AgentTypeName,
        auth: AuthCtx,
    ) -> ApiResult<Json<DeployedRegisteredAgentType>> {
        let agent_type = self
            .deployment_service
            .get_deployment_agent_type(environment_id, deployment_id, &agent_type_name, &auth)
            .await?;
        Ok(Json(agent_type))
    }

    /// List all registered tools in a deployment
    #[oai(
        path = "/envs/:environment_id/deployments/:deployment_id/tools",
        method = "get",
        operation_id = "list_deployment_registered_tools"
    )]
    async fn list_deployment_registered_tools(
        &self,
        environment_id: Path<EnvironmentId>,
        deployment_id: Path<DeploymentRevision>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Page<DeployedRegisteredTool>>> {
        let record = recorded_http_api_request!(
            "list_deployment_registered_tools",
            environment_id = environment_id.0.to_string(),
            deployment_id = deployment_id.0.to_string(),
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let response = self
            .list_deployment_registered_tools_internal(environment_id.0, deployment_id.0, auth)
            .instrument(record.span.clone())
            .await;
        record.result(response)
    }

    async fn list_deployment_registered_tools_internal(
        &self,
        environment_id: EnvironmentId,
        deployment_id: DeploymentRevision,
        auth: AuthCtx,
    ) -> ApiResult<Json<Page<DeployedRegisteredTool>>> {
        let tools = self
            .deployment_service
            .list_deployment_registered_tools(environment_id, deployment_id, &auth)
            .await?;
        Ok(Json(Page { values: tools }))
    }

    /// Get a registered tool in a deployment
    #[oai(
        path = "/envs/:environment_id/deployments/:deployment_id/tools/:tool_name",
        method = "get",
        operation_id = "get_deployment_registered_tool"
    )]
    async fn get_deployment_registered_tool(
        &self,
        environment_id: Path<EnvironmentId>,
        deployment_id: Path<DeploymentRevision>,
        tool_name: Path<ToolName>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<DeployedRegisteredTool>> {
        let record = recorded_http_api_request!(
            "get_deployment_registered_tool",
            environment_id = environment_id.0.to_string(),
            deployment_id = deployment_id.0.to_string(),
            tool_name = tool_name.0.to_string(),
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let response = self
            .get_deployment_registered_tool_internal(
                environment_id.0,
                deployment_id.0,
                tool_name.0,
                auth,
            )
            .instrument(record.span.clone())
            .await;
        record.result(response)
    }

    async fn get_deployment_registered_tool_internal(
        &self,
        environment_id: EnvironmentId,
        deployment_id: DeploymentRevision,
        tool_name: ToolName,
        auth: AuthCtx,
    ) -> ApiResult<Json<DeployedRegisteredTool>> {
        let tool = self
            .deployment_service
            .get_deployment_registered_tool(environment_id, deployment_id, &tool_name, &auth)
            .await?;
        Ok(Json(tool))
    }

    /// List all registered tool middleware in a deployment
    #[oai(
        path = "/envs/:environment_id/deployments/:deployment_id/tool-middlewares",
        method = "get",
        operation_id = "list_deployment_registered_tool_middlewares"
    )]
    async fn list_deployment_registered_tool_middlewares(
        &self,
        environment_id: Path<EnvironmentId>,
        deployment_id: Path<DeploymentRevision>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Page<RegisteredToolMiddleware>>> {
        let record = recorded_http_api_request!(
            "list_deployment_registered_tool_middlewares",
            environment_id = environment_id.0.to_string(),
            deployment_id = deployment_id.0.to_string(),
        );
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let result = async {
            let values = self
                .deployment_service
                .list_deployment_registered_tool_middlewares(
                    environment_id.0,
                    deployment_id.0,
                    &auth,
                )
                .await?;
            Ok(Json(Page { values }))
        }
        .instrument(record.span.clone())
        .await;
        record.result(result)
    }

    /// Get registered tool middleware in a deployment
    #[oai(
        path = "/envs/:environment_id/deployments/:deployment_id/tool-middlewares/:middleware_name",
        method = "get",
        operation_id = "get_deployment_registered_tool_middleware"
    )]
    async fn get_deployment_registered_tool_middleware(
        &self,
        environment_id: Path<EnvironmentId>,
        deployment_id: Path<DeploymentRevision>,
        middleware_name: Path<ToolMiddlewareName>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<RegisteredToolMiddleware>> {
        let record = recorded_http_api_request!(
            "get_deployment_registered_tool_middleware",
            environment_id = environment_id.0.to_string(),
            deployment_id = deployment_id.0.to_string(),
            middleware_name = middleware_name.0.to_string()
        );
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let result = async {
            self.deployment_service
                .list_deployment_registered_tool_middlewares(
                    environment_id.0,
                    deployment_id.0,
                    &auth,
                )
                .await?
                .into_iter()
                .find(|value| value.definition.name == middleware_name.0.as_str())
                .map(Json)
                .ok_or_else(|| {
                    crate::services::deployment::DeploymentError::ToolMiddlewareNotFound(
                        middleware_name.0.clone(),
                    )
                })
                .map_err(Into::into)
        }
        .instrument(record.span.clone())
        .await;
        record.result(result)
    }
}

#[derive(Multipart)]
struct UploadInitialAgentFileRequest {
    file: TempFileUpload,
}

#[cfg(test)]
mod tests;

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
use crate::services::shared_config::SharedConfigService;
use golem_common::model::agent_config::SharedConfigId;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::shared_config::{SharedConfig, SharedConfigCreation, SharedConfigPath};
use golem_service_base::api_tags::ApiTags;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::auth::GolemSecurityScheme;
use golem_service_support::recorded_http_api_request;
use poem_openapi::OpenApi;
use poem_openapi::param::{Path, Query};
use poem_openapi::payload::Json;
use std::sync::Arc;
use tracing::Instrument;

pub struct SharedConfigsApi {
    shared_config_service: Arc<SharedConfigService>,
    auth_service: Arc<AuthService>,
}

#[OpenApi(
    prefix_path = "/v1",
    tag = ApiTags::RegistryService,
    tag = ApiTags::SharedConfigs
)]
impl SharedConfigsApi {
    pub fn new(
        shared_config_service: Arc<SharedConfigService>,
        auth_service: Arc<AuthService>,
    ) -> Self {
        Self {
            shared_config_service,
            auth_service,
        }
    }

    /// Create a new shared config value
    #[oai(
        path = "/envs/:environment_id/shared-configs",
        method = "post",
        operation_id = "create_shared_config",
        tag = ApiTags::Environment
    )]
    async fn create_shared_config(
        &self,
        environment_id: Path<EnvironmentId>,
        payload: Json<SharedConfigCreation>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<SharedConfig>> {
        let record = recorded_http_api_request!(
            "create_shared_config",
            environment_id = environment_id.0.to_string(),
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .create_shared_config_internal(environment_id.0, payload.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn create_shared_config_internal(
        &self,
        environment_id: EnvironmentId,
        payload: SharedConfigCreation,
        auth: AuthCtx,
    ) -> ApiResult<Json<SharedConfig>> {
        let result = self
            .shared_config_service
            .create(environment_id, payload, &auth)
            .await?;

        Ok(Json(result))
    }

    /// Get a shared config value in an environment by its path segments.
    #[oai(
        path = "/envs/:environment_id/shared-configs/by-path",
        method = "get",
        operation_id = "get_environment_shared_config",
        tag = ApiTags::Environment
    )]
    async fn get_environment_shared_config(
        &self,
        environment_id: Path<EnvironmentId>,
        path: Query<Vec<String>>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<SharedConfig>> {
        let record = recorded_http_api_request!(
            "get_environment_shared_config",
            environment_id = environment_id.0.to_string(),
            path = ?path.0
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .get_environment_shared_config_internal(
                environment_id.0,
                SharedConfigPath(path.0),
                auth,
            )
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn get_environment_shared_config_internal(
        &self,
        environment_id: EnvironmentId,
        path: SharedConfigPath,
        auth: AuthCtx,
    ) -> ApiResult<Json<SharedConfig>> {
        let result = self
            .shared_config_service
            .get_in_environment(environment_id, path, &auth)
            .await?;

        Ok(Json(result))
    }

    /// Get a shared config value by id.
    #[oai(
        path = "/shared-configs/:shared_config_id",
        method = "get",
        operation_id = "get_shared_config"
    )]
    async fn get_shared_config(
        &self,
        shared_config_id: Path<SharedConfigId>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<SharedConfig>> {
        let record = recorded_http_api_request!(
            "get_shared_config",
            shared_config_id = shared_config_id.0.to_string()
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .get_shared_config_internal(shared_config_id.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn get_shared_config_internal(
        &self,
        shared_config_id: SharedConfigId,
        auth: AuthCtx,
    ) -> ApiResult<Json<SharedConfig>> {
        let result = self
            .shared_config_service
            .get(shared_config_id, &auth)
            .await?;

        Ok(Json(result))
    }
}

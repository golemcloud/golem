// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//     http://license.golem.cloud/LICENSE
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use super::ApiResult;
use super::error::ApiError;
use crate::repo::volume::VolumeRepoError;
use crate::services::{
    auth::AuthService,
    volume::{VolumeError, VolumeService},
};
use golem_common::base_model::volume::{
    Volume, VolumeCreation, VolumeId, VolumeRevision, VolumeUpdate,
};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::poem::NoContentResponse;
use golem_service_base::{api_tags::ApiTags, model::auth::GolemSecurityScheme};
use poem_openapi::{
    OpenApi,
    param::{Path, Query},
    payload::Json,
};
use std::sync::Arc;

pub struct VolumesApi {
    pub(crate) volumes: Arc<VolumeService>,
    pub(crate) auth: Arc<AuthService>,
}

#[OpenApi(prefix_path = "/v1", tag = ApiTags::RegistryService, tag = ApiTags::Environment)]
impl VolumesApi {
    /// Register a volume in an environment.
    #[oai(
        path = "/envs/:environment_id/volumes",
        method = "post",
        operation_id = "create_volume"
    )]
    async fn create_volume(
        &self,
        environment_id: Path<EnvironmentId>,
        data: Json<VolumeCreation>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Volume>> {
        let auth = self.auth.authenticate_token(token.secret()).await?;
        Ok(Json(
            self.volumes.create(environment_id.0, data.0, &auth).await?,
        ))
    }

    /// List active volumes in an environment.
    #[oai(
        path = "/envs/:environment_id/volumes",
        method = "get",
        operation_id = "list_volumes"
    )]
    async fn list_volumes(
        &self,
        environment_id: Path<EnvironmentId>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Vec<Volume>>> {
        let auth = self.auth.authenticate_token(token.secret()).await?;
        Ok(Json(self.volumes.list(environment_id.0, &auth).await?))
    }

    /// Get the current revision of a named volume.
    #[oai(
        path = "/envs/:environment_id/volumes/:name",
        method = "get",
        operation_id = "get_volume"
    )]
    async fn get_volume(
        &self,
        environment_id: Path<EnvironmentId>,
        name: Path<String>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Volume>> {
        let auth = self.auth.authenticate_token(token.secret()).await?;
        Ok(Json(
            self.volumes.get(environment_id.0, &name.0, &auth).await?,
        ))
    }

    /// Append a revision to a volume.
    #[oai(
        path = "/envs/:environment_id/volumes/:name",
        method = "put",
        operation_id = "update_volume"
    )]
    async fn update_volume(
        &self,
        environment_id: Path<EnvironmentId>,
        name: Path<String>,
        id: Query<VolumeId>,
        data: Json<VolumeUpdate>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Volume>> {
        let auth = self.auth.authenticate_token(token.secret()).await?;
        Ok(Json(
            self.volumes
                .update(environment_id.0, &name.0, id.0, data.0, &auth)
                .await?,
        ))
    }

    /// Delete a volume name. This keeps the stored revisions and does not delete files.
    #[oai(
        path = "/envs/:environment_id/volumes/:name",
        method = "delete",
        operation_id = "delete_volume"
    )]
    async fn delete_volume(
        &self,
        environment_id: Path<EnvironmentId>,
        name: Path<String>,
        id: Query<VolumeId>,
        revision: Query<VolumeRevision>,
        token: GolemSecurityScheme,
    ) -> ApiResult<NoContentResponse> {
        let auth = self.auth.authenticate_token(token.secret()).await?;
        self.volumes
            .delete(environment_id.0, &name.0, id.0, revision.0, &auth)
            .await?;
        Ok(NoContentResponse::NoContent)
    }
}

impl From<VolumeError> for ApiError {
    fn from(error: VolumeError) -> Self {
        let message = error.to_string();
        match error {
            VolumeError::InvalidName | VolumeError::InvalidConfig => {
                Self::bad_request("INVALID_VOLUME", message)
            }
            VolumeError::NotFound => Self::not_found("VOLUME_NOT_FOUND", message),
            VolumeError::Environment(error) => error.into(),
            VolumeError::Unauthorized(error) => error.into(),
            VolumeError::Repository(VolumeRepoError::NameConflict) => {
                Self::conflict("VOLUME_ALREADY_EXISTS", message)
            }
            VolumeError::Repository(VolumeRepoError::RevisionConflict) => Self::conflict(
                golem_common::base_model::api::error_code::CONCURRENT_UPDATE,
                message,
            ),
            VolumeError::Repository(VolumeRepoError::Internal(error)) => error.into(),
        }
    }
}

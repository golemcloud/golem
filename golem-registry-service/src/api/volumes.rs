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
use golem_common::metrics::api::{ApiErrorDetails, RecordedApiRequest};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::poem::NoContentResponse;
use golem_common::recorded_http_api_request;
use golem_service_base::{api_tags::ApiTags, model::auth::GolemSecurityScheme};
use poem::http::StatusCode;
use poem::{Endpoint, EndpointExt, IntoEndpoint, IntoResponse, Response};
use poem_openapi::{
    OpenApi,
    error::{ContentTypeError, ParseParamError, ParsePathError, ParseRequestPayloadError},
    param::{Path, Query},
    payload::Json,
};
use std::sync::Arc;
use tracing::Instrument;

pub struct VolumesApi {
    volumes: Arc<VolumeService>,
    auth: Arc<AuthService>,
}

#[derive(Debug)]
struct VolumeRequestError {
    kind: &'static str,
    expected: bool,
}

impl ApiErrorDetails for VolumeRequestError {
    fn trace_error_kind(&self) -> &'static str {
        self.kind
    }

    fn is_expected(&self) -> bool {
        self.expected
    }

    fn take_cause(&mut self) -> Option<anyhow::Error> {
        None
    }
}

fn record_response<T>(record: RecordedApiRequest, response: ApiResult<T>) -> ApiResult<T> {
    // The recorder Debug-logs failures; keep response messages and causes out of it.
    let _ = record.result(
        response
            .as_ref()
            .map(|_| ())
            .map_err(|error| VolumeRequestError {
                kind: error.trace_error_kind(),
                expected: error.is_expected(),
            }),
    );
    response
}

fn with_safe_volume_payload(endpoint: impl IntoEndpoint) -> impl Endpoint<Output = Response> {
    with_safe_volume_path(endpoint)
        .catch_error(|_: ParseRequestPayloadError| async {
            ApiError::bad_request("INVALID_VOLUME", "Invalid volume request body".to_string())
                .into_response()
        })
        .catch_error(|_: ContentTypeError| async {
            (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Unsupported volume request content type",
            )
                .into_response()
        })
}

fn with_safe_volume_path(endpoint: impl IntoEndpoint) -> impl Endpoint<Output = Response> {
    endpoint
        .into_endpoint()
        .catch_error(|_: ParsePathError| async {
            ApiError::bad_request(
                "INVALID_VOLUME",
                "Invalid volume path parameters".to_string(),
            )
            .into_response()
        })
}

fn checked_revision(revision: VolumeRevision) -> ApiResult<VolumeRevision> {
    VolumeRevision::new(revision.get()).map_err(|_| {
        ApiError::bad_request(
            "INVALID_VOLUME",
            "Volume revision is out of range".to_string(),
        )
    })
}

fn with_safe_volume_delete_query(endpoint: impl IntoEndpoint) -> impl Endpoint<Output = Response> {
    with_safe_volume_query(
        with_safe_volume_path(endpoint),
        "Invalid volume delete parameters",
    )
}

fn with_safe_volume_update(endpoint: impl IntoEndpoint) -> impl Endpoint<Output = Response> {
    with_safe_volume_query(
        with_safe_volume_payload(endpoint),
        "Invalid volume update parameters",
    )
}

fn with_safe_volume_query(
    endpoint: impl Endpoint<Output = Response>,
    message: &'static str,
) -> impl Endpoint<Output = Response> {
    endpoint.catch_error(move |_: ParseParamError| async move {
        ApiError::bad_request("INVALID_VOLUME", message.to_string()).into_response()
    })
}

#[OpenApi(prefix_path = "/v1", tag = ApiTags::RegistryService, tag = ApiTags::Environment)]
impl VolumesApi {
    pub fn new(volumes: Arc<VolumeService>, auth: Arc<AuthService>) -> Self {
        Self { volumes, auth }
    }

    /// Register a volume in an environment.
    #[oai(
        path = "/envs/:environment_id/volumes",
        method = "post",
        transform = "with_safe_volume_payload",
        operation_id = "create_volume"
    )]
    async fn create_volume(
        &self,
        environment_id: Path<EnvironmentId>,
        data: Json<VolumeCreation>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Volume>> {
        let record = recorded_http_api_request!("create_volume",);
        let response = async {
            let auth = self.auth.authenticate_token(token.secret()).await?;
            Ok(Json(
                self.volumes.create(environment_id.0, data.0, &auth).await?,
            ))
        }
        .instrument(record.span.clone())
        .await;
        record_response(record, response)
    }

    /// List active volumes in an environment.
    #[oai(
        path = "/envs/:environment_id/volumes",
        method = "get",
        transform = "with_safe_volume_path",
        operation_id = "list_volumes"
    )]
    async fn list_volumes(
        &self,
        environment_id: Path<EnvironmentId>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Vec<Volume>>> {
        let record = recorded_http_api_request!("list_volumes",);
        let response = async {
            let auth = self.auth.authenticate_token(token.secret()).await?;
            Ok(Json(self.volumes.list(environment_id.0, &auth).await?))
        }
        .instrument(record.span.clone())
        .await;
        record_response(record, response)
    }

    /// Get the current revision of a named volume.
    #[oai(
        path = "/envs/:environment_id/volumes/:name",
        method = "get",
        transform = "with_safe_volume_path",
        operation_id = "get_volume"
    )]
    async fn get_volume(
        &self,
        environment_id: Path<EnvironmentId>,
        name: Path<String>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Volume>> {
        let record = recorded_http_api_request!("get_volume",);
        let response = async {
            let auth = self.auth.authenticate_token(token.secret()).await?;
            Ok(Json(
                self.volumes.get(environment_id.0, &name.0, &auth).await?,
            ))
        }
        .instrument(record.span.clone())
        .await;
        record_response(record, response)
    }

    /// Update a volume. Append a revision only if its configuration changes.
    #[oai(
        path = "/envs/:environment_id/volumes/:name",
        method = "put",
        transform = "with_safe_volume_update",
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
        let record = recorded_http_api_request!("update_volume",);
        let response = async {
            let auth = self.auth.authenticate_token(token.secret()).await?;
            let mut data = data.0;
            data.current_revision = checked_revision(data.current_revision)?;
            Ok(Json(
                self.volumes
                    .update(environment_id.0, &name.0, id.0, data, &auth)
                    .await?,
            ))
        }
        .instrument(record.span.clone())
        .await;
        record_response(record, response)
    }

    /// Delete a volume name. This keeps the stored revisions and does not delete files.
    #[oai(
        path = "/envs/:environment_id/volumes/:name",
        method = "delete",
        transform = "with_safe_volume_delete_query",
        operation_id = "delete_volume"
    )]
    async fn delete_volume(
        &self,
        environment_id: Path<EnvironmentId>,
        name: Path<String>,
        id: Query<VolumeId>,
        /// The current revision, in the inclusive range 0..=9223372036854775807.
        revision: Query<VolumeRevision>,
        token: GolemSecurityScheme,
    ) -> ApiResult<NoContentResponse> {
        let record = recorded_http_api_request!("delete_volume",);
        let response = async {
            let auth = self.auth.authenticate_token(token.secret()).await?;
            self.volumes
                .delete(
                    environment_id.0,
                    &name.0,
                    id.0,
                    checked_revision(revision.0)?,
                    &auth,
                )
                .await?;
            Ok(NoContentResponse::NoContent)
        }
        .instrument(record.span.clone())
        .await;
        record_response(record, response)
    }
}

impl From<VolumeError> for ApiError {
    fn from(error: VolumeError) -> Self {
        let message = error.to_string();
        match error {
            VolumeError::InvalidName
            | VolumeError::InvalidConfig
            | VolumeError::InvalidPrefix
            | VolumeError::InvalidAuth
            | VolumeError::InvalidEndpoint => Self::bad_request("INVALID_VOLUME", message),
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

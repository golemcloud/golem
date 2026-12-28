// Copyright 2024-2025 Golem Cloud
//
// Licensed under the Golem Source License v1.0 (the "License");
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

use super::{ApiError, ApiResult};
use crate::services::agent_secret::AgentSecretService;
use crate::services::auth::AuthService;
use crate::services::oauth_flow::OAuthCallback;
use crate::services::oauth_secret::OAuthSecretService;
use golem_common::model::Page;
use golem_common::model::agent_secret::{
    AgentSecretDto as DomainAgentSecretDto, AgentSecretId, AgentSecretRevision,
    CanonicalAgentSecretPath, SecretDestination,
};
use golem_common::model::api::error_code;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::external_agent_secret::{
    AgentSecretCreation, AgentSecretDto, AgentSecretUpdate,
};
use golem_service_base::api_tags::ApiTags;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::auth::GolemSecurityScheme;
use golem_service_support::recorded_http_api_request;
use poem_openapi::param::{Path, Query};
use poem_openapi::payload::Json;
use poem_openapi::{Object, OpenApi};
use std::sync::Arc;
use tracing::Instrument;

#[derive(Object)]
#[oai(rename_all = "camelCase")]
pub struct AgentSecretAuthorizationRequest {
    /// Receives the result of the consent: an HTTPS URL, or an HTTP URL on the loopback
    /// interface. It must be registered with the OAuth client.
    pub redirect_url: String,
}

#[derive(Object)]
#[oai(rename_all = "camelCase")]
pub struct AgentSecretAuthorization {
    /// The page of the authorization server where the operator gives the consent.
    pub authorization_url: String,
}

/// The query parameters that the authorization server added to the redirect URL.
#[derive(Object)]
pub struct AgentSecretAuthorizationCallback {
    pub state: String,
    /// The `iss` parameter.
    pub issuer: Option<String>,
    pub code: Option<String>,
    pub error: Option<String>,
}

pub struct AgentSecretsApi {
    agent_secret_service: Arc<AgentSecretService>,
    oauth_secret_service: Arc<OAuthSecretService>,
    auth_service: Arc<AuthService>,
}

fn parse_destinations(destinations: &[String]) -> ApiResult<Vec<SecretDestination>> {
    destinations
        .iter()
        .enumerate()
        .map(|(index, destination)| {
            destination.parse::<SecretDestination>().map_err(|error| {
                ApiError::bad_request(
                    error_code::AGENT_SECRET_INVALID_DESTINATION,
                    format!("Secret destination at position {}: {error}", index + 1),
                )
            })
        })
        .collect()
}

#[OpenApi(
    prefix_path = "/v1",
    tag = ApiTags::RegistryService,
    tag = ApiTags::AgentSecrets
)]
impl AgentSecretsApi {
    pub fn new(
        agent_secret_service: Arc<AgentSecretService>,
        oauth_secret_service: Arc<OAuthSecretService>,
        auth_service: Arc<AuthService>,
    ) -> Self {
        Self {
            agent_secret_service,
            oauth_secret_service,
            auth_service,
        }
    }

    /// Create a new agent secret
    #[oai(
        path = "/envs/:environment_id/agent-secrets",
        method = "post",
        operation_id = "create_agent_secret",
        tag = ApiTags::Environment
    )]
    async fn create_agent_secret(
        &self,
        environment_id: Path<EnvironmentId>,
        payload: Json<AgentSecretCreation>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<AgentSecretDto>> {
        let record = recorded_http_api_request!(
            "create_agent_secret",
            environment_id = environment_id.0.to_string(),
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .create_agent_secret_internal(environment_id.0, payload.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn create_agent_secret_internal(
        &self,
        environment_id: EnvironmentId,
        payload: AgentSecretCreation,
        auth: AuthCtx,
    ) -> ApiResult<Json<AgentSecretDto>> {
        let destinations = parse_destinations(&payload.destinations)?;
        let result = self
            .agent_secret_service
            .create(environment_id, payload.into(), destinations, &auth)
            .await?;

        let result = AgentSecretDto::from(DomainAgentSecretDto::from(result));
        Ok(Json(result))
    }

    /// List all agent secrets of the environment
    #[oai(
        path = "/envs/:environment_id/agent-secrets",
        method = "get",
        operation_id = "list_environment_agent_secrets",
        tag = ApiTags::Environment
    )]
    async fn list_environment_agent_secrets(
        &self,
        environment_id: Path<EnvironmentId>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<Page<AgentSecretDto>>> {
        let record = recorded_http_api_request!(
            "list_environment_agent_secrets",
            environment_id = environment_id.0.to_string(),
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .list_environment_agent_secrets_internal(environment_id.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn list_environment_agent_secrets_internal(
        &self,
        environment_id: EnvironmentId,
        auth: AuthCtx,
    ) -> ApiResult<Json<Page<AgentSecretDto>>> {
        let result = self
            .agent_secret_service
            .list_in_environment(environment_id, &auth)
            .await?;

        let converted = result
            .into_iter()
            .map(|value| AgentSecretDto::from(DomainAgentSecretDto::from(value)))
            .collect();

        Ok(Json(Page { values: converted }))
    }

    /// Get an agent secret in an environment by its path segments.
    #[oai(path = "/envs/:environment_id/agent-secrets/by-path", method = "get", operation_id = "get_environment_agent_secret", tag = ApiTags::Environment)]
    async fn get_environment_agent_secret(
        &self,
        environment_id: Path<EnvironmentId>,
        path: Query<Vec<String>>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<AgentSecretDto>> {
        let record = recorded_http_api_request!("get_environment_agent_secret", environment_id = environment_id.0.to_string(), path = ?path.0);
        let auth = self.auth_service.authenticate_token(token.secret()).await?;
        let response = self
            .get_environment_agent_secret_internal(
                environment_id.0,
                CanonicalAgentSecretPath::from_segments(&path.0),
                auth,
            )
            .instrument(record.span.clone())
            .await;
        record.result(response)
    }

    async fn get_environment_agent_secret_internal(
        &self,
        environment_id: EnvironmentId,
        path: CanonicalAgentSecretPath,
        auth: AuthCtx,
    ) -> ApiResult<Json<AgentSecretDto>> {
        let result = self
            .agent_secret_service
            .get_in_environment(environment_id, path, &auth)
            .await?;

        let result = AgentSecretDto::from(DomainAgentSecretDto::from(result));
        Ok(Json(result))
    }

    /// Get agent secret by id.
    #[oai(
        path = "/agent-secrets/:agent_secret_id",
        method = "get",
        operation_id = "get_agent_secret"
    )]
    pub async fn get_agent_secret(
        &self,
        agent_secret_id: Path<AgentSecretId>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<AgentSecretDto>> {
        let record = recorded_http_api_request!(
            "get_agent_secret",
            agent_secret_id = agent_secret_id.0.to_string()
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .get_agent_secret_internal(agent_secret_id.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn get_agent_secret_internal(
        &self,
        agent_secret_id: AgentSecretId,
        auth: AuthCtx,
    ) -> ApiResult<Json<AgentSecretDto>> {
        let result = self
            .agent_secret_service
            .get(agent_secret_id, &auth)
            .await?;
        let result = AgentSecretDto::from(DomainAgentSecretDto::from(result));
        Ok(Json(result))
    }

    /// Update agent secret
    #[oai(
        path = "/agent-secrets/:agent_secret_id",
        method = "patch",
        operation_id = "update_agent_secret"
    )]
    pub async fn update_agent_secret(
        &self,
        agent_secret_id: Path<AgentSecretId>,
        data: Json<AgentSecretUpdate>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<AgentSecretDto>> {
        let record = recorded_http_api_request!(
            "update_agent_secret",
            agent_secret_id = agent_secret_id.0.to_string()
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .update_agent_secret_internal(agent_secret_id.0, data.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn update_agent_secret_internal(
        &self,
        agent_secret_id: AgentSecretId,
        data: AgentSecretUpdate,
        auth: AuthCtx,
    ) -> ApiResult<Json<AgentSecretDto>> {
        let destinations = data
            .destinations
            .as_deref()
            .map(parse_destinations)
            .transpose()?;
        let result = self
            .agent_secret_service
            .update(agent_secret_id, data.into(), destinations, &auth)
            .await?;
        let result = AgentSecretDto::from(DomainAgentSecretDto::from(result));
        Ok(Json(result))
    }

    /// Delete agent secret
    #[oai(
        path = "/agent-secret/:agent_secret_id",
        method = "delete",
        operation_id = "delete_agent_secret"
    )]
    pub async fn delete_agent_secret(
        &self,
        agent_secret_id: Path<AgentSecretId>,
        current_revision: Query<AgentSecretRevision>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<AgentSecretDto>> {
        let record = recorded_http_api_request!(
            "delete_agent_secret",
            agent_secret_id = agent_secret_id.0.to_string()
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .delete_agent_secret_internal(agent_secret_id.0, current_revision.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn delete_agent_secret_internal(
        &self,
        agent_secret_id: AgentSecretId,
        current_revision: AgentSecretRevision,
        auth: AuthCtx,
    ) -> ApiResult<Json<AgentSecretDto>> {
        let result = self
            .agent_secret_service
            .delete(agent_secret_id, current_revision, &auth)
            .await?;
        let result = AgentSecretDto::from(DomainAgentSecretDto::from(result));
        Ok(Json(result))
    }

    /// Start the OAuth consent of an OAuth-backed agent secret.
    ///
    /// A working grant stays in use until the consent completes.
    #[oai(
        path = "/agent-secrets/:agent_secret_id/oauth/authorize",
        method = "post",
        operation_id = "authorize_agent_secret"
    )]
    async fn authorize_agent_secret(
        &self,
        agent_secret_id: Path<AgentSecretId>,
        request: Json<AgentSecretAuthorizationRequest>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<AgentSecretAuthorization>> {
        let record = recorded_http_api_request!(
            "authorize_agent_secret",
            agent_secret_id = agent_secret_id.0.to_string()
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .authorize_agent_secret_internal(agent_secret_id.0, request.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn authorize_agent_secret_internal(
        &self,
        agent_secret_id: AgentSecretId,
        request: AgentSecretAuthorizationRequest,
        auth: AuthCtx,
    ) -> ApiResult<Json<AgentSecretAuthorization>> {
        let url = self
            .oauth_secret_service
            .authorize(agent_secret_id, &request.redirect_url, &auth)
            .await?;
        Ok(Json(AgentSecretAuthorization {
            authorization_url: url.into(),
        }))
    }

    /// Complete the OAuth consent of an OAuth-backed agent secret.
    ///
    /// The request carries the values that the redirect URL received. The account that started the
    /// consent must complete it.
    #[oai(
        path = "/agent-secrets/:agent_secret_id/oauth/complete",
        method = "post",
        operation_id = "complete_agent_secret_authorization"
    )]
    async fn complete_agent_secret_authorization(
        &self,
        agent_secret_id: Path<AgentSecretId>,
        callback: Json<AgentSecretAuthorizationCallback>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<AgentSecretDto>> {
        let record = recorded_http_api_request!(
            "complete_agent_secret_authorization",
            agent_secret_id = agent_secret_id.0.to_string()
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .complete_agent_secret_authorization_internal(agent_secret_id.0, callback.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn complete_agent_secret_authorization_internal(
        &self,
        agent_secret_id: AgentSecretId,
        callback: AgentSecretAuthorizationCallback,
        auth: AuthCtx,
    ) -> ApiResult<Json<AgentSecretDto>> {
        let callback = OAuthCallback {
            state: callback.state,
            issuer: callback.issuer,
            code: callback.code,
            error: callback.error,
        };
        let result = self
            .oauth_secret_service
            .complete(agent_secret_id, callback, &auth)
            .await?;
        let result = AgentSecretDto::from(DomainAgentSecretDto::from(result));
        Ok(Json(result))
    }

    /// End the OAuth grant of an OAuth-backed agent secret.
    ///
    /// Removes the refresh token and any started consent.
    #[oai(
        path = "/agent-secrets/:agent_secret_id/oauth/disconnect",
        method = "post",
        operation_id = "disconnect_agent_secret"
    )]
    async fn disconnect_agent_secret(
        &self,
        agent_secret_id: Path<AgentSecretId>,
        token: GolemSecurityScheme,
    ) -> ApiResult<Json<AgentSecretDto>> {
        let record = recorded_http_api_request!(
            "disconnect_agent_secret",
            agent_secret_id = agent_secret_id.0.to_string()
        );

        let auth = self.auth_service.authenticate_token(token.secret()).await?;

        let response = self
            .disconnect_agent_secret_internal(agent_secret_id.0, auth)
            .instrument(record.span.clone())
            .await;

        record.result(response)
    }

    async fn disconnect_agent_secret_internal(
        &self,
        agent_secret_id: AgentSecretId,
        auth: AuthCtx,
    ) -> ApiResult<Json<AgentSecretDto>> {
        let result = self
            .oauth_secret_service
            .disconnect(agent_secret_id, &auth)
            .await?;
        let result = AgentSecretDto::from(DomainAgentSecretDto::from(result));
        Ok(Json(result))
    }
}

#[cfg(test)]
mod oauth_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::agent_secret::{
        AgentSecretCreation as DomainAgentSecretCreation, AgentSecretPath,
    };
    use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue, SecretValuePayload};
    use jiff::Timestamp;
    use test_r::test;

    #[test]
    fn agent_secret_destination_errors_do_not_log_credentials() {
        for destination in [
            "https://api.example.com/private-path?token=private-query",
            "https://private-user:private-password@api.example.com",
        ] {
            let error = parse_destinations(&[destination.to_string()]).unwrap_err();
            let logged = format!("{error:?}");
            assert!(!logged.contains(destination));
            for credential in [
                "private-path",
                "private-query",
                "private-user",
                "private-password",
            ] {
                assert!(!logged.contains(credential));
            }
            assert!(logged.contains("position 1"));
            assert!(logged.contains("expected * or an http, https, ws or wss origin"));
        }
    }

    #[test]
    fn agent_secret_api_rejects_forged_host_managed_values() {
        let creation = DomainAgentSecretCreation {
            path: AgentSecretPath(vec!["credential".to_string()]),
            secret_type: SchemaGraph::anonymous(SchemaType::string()),
            secret_value: Some(SchemaValue::Secret(SecretValuePayload {
                secret_id: uuid::Uuid::nil(),
                environment_id: uuid::Uuid::nil().into(),
                owner: golem_schema::schema::schema_value::SecretOwner::Environment,
                config_key: None,
                resolved_at: Timestamp::new(0, 0).unwrap(),
                category: None,
            })),
            oauth: None,
        };

        let json = serde_json::to_value(creation).unwrap();
        let error = serde_json::from_value::<AgentSecretCreation>(json).unwrap_err();
        assert!(error.to_string().contains("secret"));
    }
}

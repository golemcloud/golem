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

use crate::services::account::AccountError;
use crate::services::account_resource_override::AccountResourceOverrideError;
use crate::services::account_usage::error::AccountUsageError;
use crate::services::account_usage::error::LimitExceededError;
use crate::services::agent_secret::AgentSecretError;
use crate::services::application::ApplicationError;
use crate::services::auth::AuthError;
use crate::services::card::CardError;
use crate::services::component::ComponentError;
use crate::services::deployment::{DeployValidationError, DeploymentError, DeploymentWriteError};
use crate::services::domain_registration::DomainRegistrationError;
use crate::services::environment::EnvironmentError;
use crate::services::environment_plugin_grant::EnvironmentPluginGrantError;
use crate::services::environment_tool_grant::{
    EnvironmentToolGrantError, EnvironmentToolValidationError,
};
use crate::services::environment_tool_middleware_grant::{
    EnvironmentToolMiddlewareGrantError, EnvironmentToolMiddlewareValidationError,
};
use crate::services::http_api_deployment::HttpApiDeploymentError;
use crate::services::mcp_deployment::McpDeploymentError;
use crate::services::mcp_import::McpImportResolverError;
use crate::services::mcp_oauth::McpOAuthError;
use crate::services::oauth_secret::OAuthSecretError;
use crate::services::oauth2::OAuth2Error;
use crate::services::permission_share::PermissionShareError;
use crate::services::plan::PlanError;
use crate::services::plugin_registration::PluginRegistrationError;
use crate::services::reports::ReportsError;
use crate::services::resource_definition::ResourceDefinitionError;
use crate::services::retry_policy::RetryPolicyError;
use crate::services::security_scheme::SecuritySchemeError;
use crate::services::token::TokenError;
use crate::services::tool_middleware_release::ToolMiddlewareReleaseError;
use crate::services::tool_release::ToolReleaseError;
use golem_common::base_model::api;
use golem_common::model::authority::GrantText;
use golem_common::model::error::ApiErrorDetails;
use golem_common::model::error::{ErrorBody, ErrorsBody, ForbiddenErrorBody};
use golem_common::model::security_scheme::SecuritySchemeId;
use golem_common::{IntoAnyhow, SafeDisplay};
use golem_mcp_import::transport::TransportError;
use golem_service_base::model::auth::AuthorizationError;
use golem_service_base::model::auth::denial::{
    DenialRenderer, FORBIDDEN_MESSAGE, SELF_TARGET_MESSAGE, UnknownId,
};
use poem_openapi::ApiResponse;
use poem_openapi::payload::Json;
use std::sync::Arc;

#[derive(ApiResponse, Debug)]
pub enum ApiError {
    /// Invalid request, returning with a list of issues detected in the request
    #[oai(status = 400)]
    BadRequest(Json<ErrorsBody>),
    /// Unauthorized request
    #[oai(status = 401)]
    Unauthorized(Json<ErrorBody>),
    /// Forbidden Request
    #[oai(status = 403)]
    Forbidden(Json<ForbiddenErrorBody>),
    /// Entity not found
    #[oai(status = 404)]
    NotFound(Json<ErrorBody>),
    #[oai(status = 409)]
    Conflict(Json<ErrorBody>),
    /// Limits of the plan exceeded
    #[oai(status = 422)]
    LimitExceeded(Json<ErrorBody>),
    /// Internal server error
    #[oai(status = 500)]
    InternalError(Json<ErrorBody>),
    /// The audit record of the operation cannot be written; the operation did not run.
    #[oai(status = 503)]
    ServiceUnavailable(Json<ErrorBody>, #[oai(header = "Retry-After")] String),
}

impl ApiError {
    pub fn bad_request(code: &str, message: String) -> Self {
        Self::BadRequest(Json(ErrorsBody {
            errors: vec![message],
            code: code.to_string(),
            cause: None,
        }))
    }

    pub fn unauthorized(code: &str, message: String) -> Self {
        Self::Unauthorized(Json(ErrorBody {
            error: message,
            code: code.to_string(),
            cause: None,
        }))
    }

    pub fn forbidden(code: &str, message: String) -> Self {
        Self::Forbidden(Json(ForbiddenErrorBody {
            error: message,
            code: code.to_string(),
            missing_grant: None,
            cause: None,
        }))
    }

    pub fn not_found(code: &str, message: String) -> Self {
        Self::NotFound(Json(ErrorBody {
            error: message,
            code: code.to_string(),
            cause: None,
        }))
    }

    pub fn conflict(code: &str, message: String) -> Self {
        Self::Conflict(Json(ErrorBody {
            error: message,
            code: code.to_string(),
            cause: None,
        }))
    }

    pub fn limit_exceeded(code: &str, message: String) -> Self {
        Self::LimitExceeded(Json(ErrorBody {
            error: message,
            code: code.to_string(),
            cause: None,
        }))
    }

    pub fn internal(code: &str, message: String, cause: Option<anyhow::Error>) -> Self {
        Self::InternalError(Json(ErrorBody {
            error: message,
            code: code.to_string(),
            cause,
        }))
    }
}

fn deployment_validation_subcode(error: &DeployValidationError) -> &'static str {
    match error {
        DeployValidationError::IncompatibleConstructorChange { .. } => {
            api::error_code::deployment_validation::INCOMPATIBLE_CONSTRUCTOR_CHANGE
        }
        DeployValidationError::AgentSecretNotCompatibleWithEnvironmentSecret { .. } => {
            api::error_code::deployment_validation::AGENT_SECRET_NOT_COMPATIBLE
        }
        DeployValidationError::OAuthSecretNotCompatible { .. } => {
            api::error_code::deployment_validation::OAUTH_SECRET_NOT_COMPATIBLE
        }
        DeployValidationError::OAuthClientSecretNotFound { .. } => {
            api::error_code::deployment_validation::OAUTH_CLIENT_SECRET_NOT_FOUND
        }
        DeployValidationError::AgentSecretTypeConflict { .. } => {
            api::error_code::deployment_validation::AGENT_SECRET_TYPE_CONFLICT
        }
        DeployValidationError::AgentSecretReferenceNotFound { .. } => {
            api::error_code::deployment_validation::AGENT_SECRET_REFERENCE_NOT_FOUND
        }
        DeployValidationError::AgentSecretDefaultTypeMismatch { .. } => {
            api::error_code::deployment_validation::AGENT_SECRET_DEFAULT_TYPE_MISMATCH
        }
        DeployValidationError::AgentSecretInvalidConfigType { .. } => {
            api::error_code::deployment_validation::AGENT_SECRET_INVALID_CONFIG_TYPE
        }
        DeployValidationError::NoSecuritySchemeConfigured(_) => {
            api::error_code::deployment_validation::NO_SECURITY_SCHEME_CONFIGURED
        }
        DeployValidationError::McpDeploymentConflictingSecuritySchemes { .. } => {
            api::error_code::deployment_validation::MCP_CONFLICTING_SECURITY_SCHEMES
        }
        DeployValidationError::McpDeploymentUnknownSecurityScheme { .. } => {
            api::error_code::deployment_validation::MCP_UNKNOWN_SECURITY_SCHEME
        }
        DeployValidationError::InvalidStaticConfig { .. }
        | DeployValidationError::InvalidMcpImport { .. }
        | DeployValidationError::McpImportToolHasDefaultToolName { .. }
        | DeployValidationError::McpImportNotReadWithDefaultToolName { .. } => {
            api::error_code::deployment_validation::FAILED
        }
        DeployValidationError::McpImportSecuritySchemeNotFound { .. } => {
            api::error_code::deployment_validation::MCP_UNKNOWN_SECURITY_SCHEME
        }
        DeployValidationError::McpDeploymentEmpty { .. }
        | DeployValidationError::McpDeploymentInvalidTool { .. }
        | DeployValidationError::McpDeploymentToolNameCollision { .. } => {
            api::error_code::deployment_validation::MCP_INVALID_TOOL
        }
        DeployValidationError::SecurityOverrideDisabled => {
            api::error_code::deployment_validation::SECURITY_OVERRIDE_DISABLED
        }
        DeployValidationError::HttpApiDefinitionInvalidPathPattern(_) => {
            api::error_code::deployment_validation::HTTP_API_INVALID_PATH_PATTERN
        }
        DeployValidationError::InvalidHttpCorsBindingExpr(_) => {
            api::error_code::deployment_validation::INVALID_HTTP_CORS_BINDING_EXPR
        }
        DeployValidationError::HttpApiDeploymentAgentMethodInvalid { .. } => {
            api::error_code::deployment_validation::HTTP_API_AGENT_METHOD_INVALID
        }
        DeployValidationError::HttpApiDeploymentAgentConstructorInvalid { .. } => {
            api::error_code::deployment_validation::HTTP_API_AGENT_CONSTRUCTOR_INVALID
        }
        DeployValidationError::HttpApiDeploymentInvalidRoute { .. }
        | DeployValidationError::HttpApiDeploymentInvalidTool { .. } => {
            api::error_code::deployment_validation::HTTP_API_INVALID_ROUTE
        }
        DeployValidationError::RouteIsAmbiguous { .. } => {
            api::error_code::deployment_validation::ROUTE_IS_AMBIGUOUS
        }
        DeployValidationError::InvalidHttpMethod { .. } => {
            api::error_code::deployment_validation::INVALID_HTTP_METHOD
        }
        DeployValidationError::HttpApiDeploymentMissingAgentType { .. } => {
            api::error_code::deployment_validation::HTTP_API_MISSING_AGENT_TYPE
        }
        DeployValidationError::McpDeploymentMissingAgentType { .. } => {
            api::error_code::deployment_validation::MCP_MISSING_AGENT_TYPE
        }
        DeployValidationError::DomainHasHttpApiAndMcpDeployments { .. } => {
            api::error_code::deployment_validation::DOMAIN_HAS_HTTP_API_AND_MCP_DEPLOYMENTS
        }
        DeployValidationError::ComponentNotFound(_) => {
            api::error_code::deployment_validation::COMPONENT_NOT_FOUND
        }
        DeployValidationError::HttpApiDeploymentMultipleDeploymentsForAgentType { .. } => {
            api::error_code::deployment_validation::HTTP_API_MULTIPLE_DEPLOYMENTS_FOR_AGENT_TYPE
        }
        DeployValidationError::HttpApiDeploymentAgentTypeMissingHttpMount { .. } => {
            api::error_code::deployment_validation::HTTP_API_AGENT_TYPE_MISSING_HTTP_MOUNT
        }
        DeployValidationError::HttpApiDeploymentInvalidAgentWebhookSegmentType { .. } => {
            api::error_code::deployment_validation::HTTP_API_INVALID_AGENT_WEBHOOK_SEGMENT_TYPE
        }
        DeployValidationError::AmbiguousAgentTypeName(_) => {
            api::error_code::deployment_validation::AMBIGUOUS_AGENT_TYPE_NAME
        }
        DeployValidationError::ConflictingAgentTypeNames { .. } => {
            api::error_code::deployment_validation::CONFLICTING_AGENT_TYPE_NAMES
        }
        DeployValidationError::ConflictingResourceDefinitions { .. } => {
            api::error_code::deployment_validation::CONFLICTING_RESOURCE_DEFINITIONS
        }
        DeployValidationError::ConflictingRetryPolicyDefaults { .. } => {
            api::error_code::deployment_validation::CONFLICTING_RETRY_POLICY_DEFAULTS
        }
        DeployValidationError::ResetOverrideRequiresCompatibilityCheckDisabled => {
            api::error_code::deployment_validation::RESET_OVERRIDE_REQUIRES_COMPATIBILITY_CHECK_DISABLED
        }
        DeployValidationError::ToolUnsupportedGuestExport { .. } => {
            api::error_code::deployment_validation::TOOL_UNSUPPORTED_GUEST_EXPORT
        }
        DeployValidationError::InvalidTool { .. }
        | DeployValidationError::UuidToolName { .. }
        | DeployValidationError::InvalidToolInitialPermissions { .. }
        | DeployValidationError::ToolMetadataSerialization { .. }
        | DeployValidationError::ToolFilesystemRequirement { .. } => {
            api::error_code::deployment_validation::INVALID_TOOL
        }
        DeployValidationError::ReservedInitialFilePath { .. } => {
            api::error_code::deployment_validation::RESERVED_INITIAL_FILE_PATH
        }
        DeployValidationError::DuplicateToolImplementation { .. } => {
            api::error_code::deployment_validation::DUPLICATE_TOOL_IMPLEMENTATION
        }
        DeployValidationError::ToolSourceCollision { .. } => {
            api::error_code::deployment_validation::TOOL_SOURCE_COLLISION
        }
        DeployValidationError::RemoteToolUnavailable { .. } => {
            api::error_code::deployment_validation::REMOTE_TOOL_UNAVAILABLE
        }
        DeployValidationError::RemoteToolDefinitionNameMismatch { .. }
        | DeployValidationError::RemoteToolVersionMismatch { .. } => {
            api::error_code::deployment_validation::REMOTE_TOOL_IDENTITY_MISMATCH
        }
        DeployValidationError::RemoteToolUnsupportedMetadataVersion { .. } => {
            api::error_code::deployment_validation::REMOTE_TOOL_UNSUPPORTED_METADATA_VERSION
        }
        DeployValidationError::RemoteToolMetadataDigestMismatch { .. } => {
            api::error_code::deployment_validation::REMOTE_TOOL_METADATA_DIGEST_MISMATCH
        }
        DeployValidationError::InvalidRemoteTool { .. } => {
            api::error_code::deployment_validation::INVALID_REMOTE_TOOL
        }
        DeployValidationError::RemoteToolBindingUnknownAgent { .. } => {
            api::error_code::deployment_validation::REMOTE_TOOL_BINDING_UNKNOWN_AGENT
        }
        DeployValidationError::ToolBindingUnknownAgent { .. } => {
            api::error_code::deployment_validation::TOOL_BINDING_UNKNOWN_AGENT
        }
        DeployValidationError::ToolBindingVersionMismatch { .. } => {
            api::error_code::deployment_validation::TOOL_BINDING_VERSION_MISMATCH
        }
        DeployValidationError::ToolBindingAccountMismatch { .. } => {
            api::error_code::deployment_validation::TOOL_BINDING_ACCOUNT_MISMATCH
        }
        DeployValidationError::ToolBindingParametersMustBeObject { .. } => {
            api::error_code::deployment_validation::TOOL_BINDING_PARAMETERS_MUST_BE_OBJECT
        }
        DeployValidationError::ToolMiddleware { .. } => {
            api::error_code::deployment_validation::INVALID_TOOL
        }
    }
}

impl ApiErrorDetails for ApiError {
    fn trace_error_kind(&self) -> &'static str {
        match &self {
            Self::BadRequest(_) => "BadRequest",
            Self::NotFound(_) => "NotFound",
            Self::Unauthorized(_) => "Unauthorized",
            Self::InternalError(_) => "InternalError",
            Self::ServiceUnavailable(..) => "ServiceUnavailable",
            Self::Conflict(_) => "Conflict",
            Self::Forbidden(_) => "Forbidden",
            Self::LimitExceeded(_) => "LimitExceeded",
        }
    }

    fn is_expected(&self) -> bool {
        match &self {
            Self::BadRequest(_) => true,
            Self::NotFound(_) => true,
            Self::Unauthorized(_) => true,
            Self::InternalError(body) => matches!(
                body.code.as_str(),
                api::error_code::MCP_IMPORT_UPSTREAM_UNAVAILABLE
                    | api::error_code::MCP_IMPORT_UPSTREAM_REJECTED
                    | api::error_code::MCP_IMPORT_PROJECTION_FAILED
                    | api::error_code::OAUTH_SERVER_REQUEST_FAILED
            ),
            Self::ServiceUnavailable(..) => false,
            Self::Forbidden(_) => true,
            Self::Conflict(_) => true,
            Self::LimitExceeded(_) => true,
        }
    }

    fn take_cause(&mut self) -> Option<anyhow::Error> {
        match self {
            Self::BadRequest(inner) => inner.cause.take(),
            Self::NotFound(inner) => inner.cause.take(),
            Self::Unauthorized(inner) => inner.cause.take(),
            Self::InternalError(inner) => inner.cause.take(),
            Self::ServiceUnavailable(inner, _) => inner.cause.take(),
            Self::Forbidden(inner) => inner.cause.take(),
            Self::Conflict(inner) => inner.cause.take(),
            Self::LimitExceeded(inner) => inner.cause.take(),
        }
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(value: anyhow::Error) -> Self {
        Self::InternalError(Json(ErrorBody {
            error: "Internal error".to_string(),
            code: api::error_code::INTERNAL_UNKNOWN.to_string(),
            cause: Some(value),
        }))
    }
}

impl From<AuthorizationError> for ApiError {
    /// A denied permission is the renderer's `403`, so the two cannot drift apart. The other
    /// variants keep their own texts, which name an action and no account. An audit record that
    /// cannot be written is no denial: it answers a retryable `503`.
    fn from(value: AuthorizationError) -> Self {
        if let AuthorizationError::AuditUnavailable(unavailable) = &value {
            let retry_after = unavailable.retry_after.as_secs().to_string();
            return Self::ServiceUnavailable(
                Json(ErrorBody {
                    error: value.to_string(),
                    code: api::error_code::AUDIT_UNAVAILABLE.to_string(),
                    cause: None,
                }),
                retry_after,
            );
        }
        match value {
            AuthorizationError::PermissionNotAllowed(_)
            | AuthorizationError::PermissionEvaluationFailed { .. } => {
                RegistryDenials.forbidden(None)
            }
            AuthorizationError::SelfTarget => RegistryDenials.self_target(),
            other => Self::forbidden(api::error_code::AUTH_FORBIDDEN, other.to_safe_string()),
        }
    }
}

/// The registry's REST renderer of denials (5.3 Rule 21).
pub struct RegistryDenials;

impl DenialRenderer for RegistryDenials {
    type Response = ApiError;

    fn unknown(&self, id: &UnknownId) -> ApiError {
        ApiError::not_found(id.code(), id.message())
    }

    fn forbidden(&self, missing_grant: Option<&GrantText>) -> ApiError {
        ApiError::Forbidden(Json(ForbiddenErrorBody {
            error: FORBIDDEN_MESSAGE.to_string(),
            code: api::error_code::AUTH_FORBIDDEN.to_string(),
            missing_grant: missing_grant.map(|grant| grant.0.clone()),
            cause: None,
        }))
    }

    fn sign_in_required(&self, _scheme: Option<&SecuritySchemeId>) -> ApiError {
        ApiError::Unauthorized(Json(ErrorBody {
            error: "Sign-in required".to_string(),
            code: api::error_code::AUTH_UNAUTHORIZED.to_string(),
            cause: None,
        }))
    }

    fn self_target(&self) -> ApiError {
        ApiError::bad_request(
            api::error_code::SELF_TARGET,
            SELF_TARGET_MESSAGE.to_string(),
        )
    }
}

impl From<LimitExceededError> for ApiError {
    fn from(value: LimitExceededError) -> Self {
        Self::LimitExceeded(Json(ErrorBody {
            error: value.to_string(),
            code: api::error_code::LIMIT_EXCEEDED.to_string(),
            cause: None,
        }))
    }
}

impl From<std::io::Error> for ApiError {
    fn from(value: std::io::Error) -> Self {
        Self::InternalError(Json(ErrorBody {
            error: "Internal Error".to_string(),
            code: api::error_code::INTERNAL_UNKNOWN.to_string(),
            cause: Some(value.into()),
        }))
    }
}

impl From<AuthError> for ApiError {
    fn from(value: AuthError) -> Self {
        let error: String = value.to_safe_string();
        match value {
            AuthError::CouldNotAuthenticate => Self::Unauthorized(Json(ErrorBody {
                error,
                code: api::error_code::AUTH_UNAUTHORIZED.to_string(),
                cause: None,
            })),
            AuthError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

impl From<AccountError> for ApiError {
    fn from(value: AccountError) -> Self {
        let error = value.to_safe_string();
        match value {
            AccountError::Unauthorized(inner) => inner.into(),
            AccountError::AccountNotFound(_) => {
                Self::not_found(api::error_code::ACCOUNT_NOT_FOUND, error)
            }
            AccountError::AccountByEmailNotFound(_) => {
                Self::not_found(api::error_code::ACCOUNT_NOT_FOUND, error)
            }
            AccountError::PlanByIdNotFound(_) => {
                Self::not_found(api::error_code::PLAN_NOT_FOUND, error)
            }

            AccountError::EmailAlreadyInUse => {
                Self::conflict(api::error_code::ACCOUNT_EMAIL_ALREADY_IN_USE, error)
            }
            AccountError::ConcurrentUpdate => {
                Self::conflict(api::error_code::CONCURRENT_UPDATE, error)
            }
            AccountError::DeletionHeld(_) => {
                Self::conflict(api::error_code::ACCOUNT_DELETION_HELD, error)
            }
            AccountError::InvalidDeletionHold(_) => {
                Self::bad_request(api::error_code::INVALID_ACCOUNT_DELETION_HOLD, error)
            }
            AccountError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

impl From<AccountResourceOverrideError> for ApiError {
    fn from(value: AccountResourceOverrideError) -> Self {
        let error = value.to_safe_string();
        match value {
            AccountResourceOverrideError::NotUserConfigurable(_) => Self::bad_request(
                api::error_code::RESOURCE_OVERRIDE_NOT_USER_CONFIGURABLE,
                error,
            ),
            AccountResourceOverrideError::ExceedsPlanCeiling(_, _) => {
                Self::limit_exceeded(api::error_code::LIMIT_EXCEEDED, error)
            }
            AccountResourceOverrideError::BelowPlanDefault(_, _) => {
                Self::bad_request(api::error_code::LIMIT_EXCEEDED, error)
            }
            AccountResourceOverrideError::FeatureDisabled(_) => {
                Self::bad_request(api::error_code::FEATURE_DISABLED, error)
            }
            AccountResourceOverrideError::OwnerOnly => {
                Self::forbidden(api::error_code::AUTH_FORBIDDEN, error)
            }
            AccountResourceOverrideError::AdminOnly => {
                Self::forbidden(api::error_code::AUTH_FORBIDDEN, error)
            }
            AccountResourceOverrideError::GrantDoesNotIncreaseResolvedValue { .. }
            | AccountResourceOverrideError::PromotionalExpiryRequired
            | AccountResourceOverrideError::GrantValueOverflow => {
                Self::bad_request(api::error_code::RESOURCE_GRANT_INVALID, error)
            }
            AccountResourceOverrideError::GrantNotFound => {
                Self::not_found(api::error_code::RESOURCE_GRANT_NOT_FOUND, error)
            }
            AccountResourceOverrideError::AccountNotFound(_) => {
                Self::not_found(api::error_code::ACCOUNT_NOT_FOUND, error)
            }
            AccountResourceOverrideError::Unauthorized(inner) => inner.into(),
            AccountResourceOverrideError::InternalError(_) => {
                Self::InternalError(Json(ErrorBody {
                    error,
                    code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                    cause: Some(value.into_anyhow()),
                }))
            }
        }
    }
}

impl From<AccountUsageError> for ApiError {
    fn from(value: AccountUsageError) -> Self {
        let error = value.to_safe_string();
        match value {
            AccountUsageError::LimitExceeded(inner) => inner.into(),
            AccountUsageError::ComponentTooLarge(_) => {
                Self::bad_request(api::error_code::LIMIT_EXCEEDED, error)
            }
            AccountUsageError::AccountNotfound(_) => {
                Self::not_found(api::error_code::ACCOUNT_NOT_FOUND, error)
            }
            AccountUsageError::OverageNotEligible => {
                Self::bad_request(api::error_code::MONTHLY_USAGE_MODE_NOT_ELIGIBLE, error)
            }
            AccountUsageError::MonthlyUsageModeUnchanged(_) => {
                Self::bad_request(api::error_code::MONTHLY_USAGE_MODE_UNCHANGED, error)
            }
            AccountUsageError::MonthlyUsageModeChangeNotAllowed => Self::forbidden(
                api::error_code::MONTHLY_USAGE_MODE_CHANGE_NOT_ALLOWED,
                error,
            ),
            AccountUsageError::Unauthorized(inner) => inner.into(),
            AccountUsageError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

impl From<CardError> for ApiError {
    fn from(value: CardError) -> Self {
        let error = value.to_safe_string();
        match value {
            CardError::CardNotFound(_) => Self::not_found(api::error_code::CARD_NOT_FOUND, error),
            CardError::AccountNotFound(_) => {
                Self::not_found(api::error_code::ACCOUNT_NOT_FOUND, error)
            }
            CardError::ConcurrentModification => {
                Self::conflict(api::error_code::CONCURRENT_UPDATE, error)
            }
            CardError::RuntimeCardConflict(_) => {
                Self::conflict(api::error_code::CONCURRENT_UPDATE, error)
            }
            CardError::RuntimeCardRevoked(_) => {
                Self::conflict(api::error_code::RUNTIME_CARD_REVOKED, error)
            }
            CardError::RuntimeCardCannotBeSystemCard => {
                Self::bad_request(api::error_code::INVALID_RUNTIME_CARD, error)
            }
            CardError::CannotRevokeSystemCard
            | CardError::CannotRevokePermissionShareCard
            | CardError::CannotRevokeEnvironmentDefaultCard
            | CardError::CardOwnerNotFound(_) => {
                Self::forbidden(api::error_code::AUTH_FORBIDDEN, error)
            }
            CardError::Unauthorized(inner) => inner.into(),
            CardError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

impl From<ApplicationError> for ApiError {
    fn from(value: ApplicationError) -> Self {
        let error: String = value.to_safe_string();
        match value {
            ApplicationError::ApplicationWithNameAlreadyExists => {
                Self::conflict(api::error_code::APPLICATION_ALREADY_EXISTS, error)
            }
            ApplicationError::ConcurrentModification => {
                Self::conflict(api::error_code::CONCURRENT_UPDATE, error)
            }
            ApplicationError::ApplicationNotFound(_) => {
                Self::not_found(api::error_code::APPLICATION_NOT_FOUND, error)
            }
            ApplicationError::ApplicationByNameNotFound(_) => {
                Self::not_found(api::error_code::APPLICATION_NOT_FOUND, error)
            }
            ApplicationError::ParentAccountNotFound(_) => {
                Self::not_found(api::error_code::ACCOUNT_NOT_FOUND, error)
            }
            ApplicationError::Unauthorized(inner) => inner.into(),
            ApplicationError::LimitExceeded(inner) => inner.into(),
            ApplicationError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

impl From<EnvironmentError> for ApiError {
    fn from(value: EnvironmentError) -> Self {
        let error: String = value.to_safe_string();
        match value {
            EnvironmentError::EnvironmentNotFound(_) => {
                Self::not_found(api::error_code::ENVIRONMENT_NOT_FOUND, error)
            }
            EnvironmentError::EnvironmentByNameNotFound(_) => {
                Self::not_found(api::error_code::ENVIRONMENT_NOT_FOUND, error)
            }
            EnvironmentError::ParentApplicationNotFound(_) => {
                Self::not_found(api::error_code::APPLICATION_NOT_FOUND, error)
            }
            EnvironmentError::EnvironmentWithNameAlreadyExists => {
                Self::conflict(api::error_code::ENVIRONMENT_ALREADY_EXISTS, error)
            }
            EnvironmentError::MutableToolGrantsInVersionCheckedEnvironment => {
                Self::bad_request(api::error_code::ENVIRONMENT_TOOL_GRANT_CONFLICT, error)
            }
            EnvironmentError::ConcurrentModification => {
                Self::conflict(api::error_code::CONCURRENT_UPDATE, error)
            }
            EnvironmentError::Unauthorized(inner) => inner.into(),
            EnvironmentError::LimitExceeded(inner) => inner.into(),
            EnvironmentError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

impl From<PlanError> for ApiError {
    fn from(value: PlanError) -> Self {
        let error: String = value.to_safe_string();
        match value {
            PlanError::PlanNotFound(_) => Self::not_found(api::error_code::PLAN_NOT_FOUND, error),
            PlanError::Unauthorized(inner) => inner.into(),
            PlanError::InvalidPolicy(_) | PlanError::InternalError(_) => {
                Self::InternalError(Json(ErrorBody {
                    error,
                    code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                    cause: Some(value.into_anyhow()),
                }))
            }
        }
    }
}

impl From<ComponentError> for ApiError {
    fn from(value: ComponentError) -> Self {
        let error: String = value.to_safe_string();
        match value {
            ComponentError::ComponentProcessingError(_)
            | ComponentError::PackageLayerDigestMismatch(_)
            | ComponentError::PackageMetadataWithoutWasm(_) => Self::BadRequest(Json(ErrorsBody {
                errors: vec![error],
                code: api::error_code::COMPONENT_PROCESSING_ERROR.to_string(),
                cause: None,
            })),
            ComponentError::InvalidComponentConfig(_) => Self::BadRequest(Json(ErrorsBody {
                errors: vec![error],
                code: api::error_code::COMPONENT_PROCESSING_ERROR.to_string(),
                cause: None,
            })),
            ComponentError::InvalidComponentInitialPermissionCard { .. } => {
                Self::BadRequest(Json(ErrorsBody {
                    errors: vec![error],
                    code: api::error_code::COMPONENT_PROCESSING_ERROR.to_string(),
                    cause: None,
                }))
            }
            ComponentError::AgentFileNotFoundInArchive { .. } => {
                Self::BadRequest(Json(ErrorsBody {
                    errors: vec![error],
                    code: api::error_code::INITIAL_COMPONENT_FILE_NOT_FOUND.to_string(),
                    cause: None,
                }))
            }
            ComponentError::InvalidFilePath(_) => Self::BadRequest(Json(ErrorsBody {
                errors: vec![error],
                code: api::error_code::INVALID_FILE_PATH.to_string(),
                cause: None,
            })),
            ComponentError::InvalidOplogProcessorPlugin => Self::BadRequest(Json(ErrorsBody {
                errors: vec![error],
                code: api::error_code::INVALID_OPLOG_PROCESSOR_PLUGIN.to_string(),
                cause: None,
            })),
            ComponentError::InvalidPluginScope { .. } => Self::BadRequest(Json(ErrorsBody {
                errors: vec![error],
                code: api::error_code::INVALID_PLUGIN_SCOPE.to_string(),
                cause: None,
            })),
            ComponentError::MalformedComponentArchive { .. } => {
                Self::BadRequest(Json(ErrorsBody {
                    errors: vec![error],
                    code: api::error_code::MALFORMED_COMPONENT_ARCHIVE.to_string(),
                    cause: None,
                }))
            }
            ComponentError::PluginInstallationNotFound { .. } => {
                Self::BadRequest(Json(ErrorsBody {
                    errors: vec![error],
                    code: api::error_code::PLUGIN_INSTALLATION_NOT_FOUND.to_string(),
                    cause: None,
                }))
            }
            ComponentError::AgentConfigDuplicateValue { .. } => {
                Self::BadRequest(Json(ErrorsBody {
                    errors: vec![error],
                    code: api::error_code::AGENT_CONFIG_DUPLICATE_VALUE.to_string(),
                    cause: None,
                }))
            }
            ComponentError::AgentConfigPathSegmentContainsDot { .. } => {
                Self::BadRequest(Json(ErrorsBody {
                    errors: vec![error],
                    code: api::error_code::AGENT_CONFIG_NOT_DECLARED.to_string(),
                    cause: None,
                }))
            }
            ComponentError::AgentConfigTypeMismatch { .. } => Self::BadRequest(Json(ErrorsBody {
                errors: vec![error],
                code: api::error_code::AGENT_CONFIG_TYPE_MISMATCH.to_string(),
                cause: None,
            })),
            ComponentError::EnvironmentPluginNotFound(_) => Self::BadRequest(Json(ErrorsBody {
                errors: vec![error],
                code: api::error_code::ENVIRONMENT_PLUGIN_NOT_FOUND.to_string(),
                cause: None,
            })),
            ComponentError::ComponentWithNameAlreadyExists(_) => {
                Self::conflict(api::error_code::COMPONENT_NAME_ALREADY_EXISTS, error)
            }
            ComponentError::ComponentVersionAlreadyExists(_) => {
                Self::conflict(api::error_code::COMPONENT_VERSION_ALREADY_EXISTS, error)
            }
            ComponentError::ConflictingPluginPriority(_) => {
                Self::conflict(api::error_code::PLUGIN_PRIORITY_CONFLICT, error)
            }
            ComponentError::ConflictingPluginInstallationName(_) => {
                Self::conflict(api::error_code::PLUGIN_INSTALLATION_NAME_CONFLICT, error)
            }
            ComponentError::AgentConfigNotDeclared { .. } => {
                Self::conflict(api::error_code::AGENT_CONFIG_NOT_DECLARED, error)
            }
            ComponentError::AgentConfigProvidedSecretWhereOnlyLocalAllowed { .. } => {
                Self::conflict(api::error_code::AGENT_CONFIG_SECRET_SCOPE_INVALID, error)
            }
            ComponentError::AgentConfigOldConfigNotValid { .. } => {
                Self::conflict(api::error_code::AGENT_CONFIG_OLD_CONFIG_INVALID, error)
            }
            ComponentError::ResetOverrideRequiresCompatibilityCheckDisabled => Self::conflict(
                api::error_code::RESET_OVERRIDE_REQUIRES_COMPATIBILITY_CHECK_DISABLED,
                error,
            ),
            ComponentError::ConcurrentUpdate => {
                Self::conflict(api::error_code::CONCURRENT_UPDATE, error)
            }
            ComponentError::ComponentSourceInUse(_) => {
                Self::conflict(api::error_code::COMPONENT_IN_USE, error)
            }
            ComponentError::ParentEnvironmentNotFound(_) => {
                Self::not_found(api::error_code::ENVIRONMENT_NOT_FOUND, error)
            }
            ComponentError::AgentTypeForNameNotFound(_) => {
                Self::not_found(api::error_code::AGENT_TYPE_NOT_FOUND, error)
            }
            ComponentError::DuplicateAgentTypeName(_) => {
                Self::bad_request(api::error_code::DUPLICATE_AGENT_TYPE_NAME, error)
            }
            ComponentError::AgentMethodNameTooLong { .. } => {
                Self::bad_request(api::error_code::AGENT_METHOD_NAME_TOO_LONG, error)
            }
            ComponentError::DuplicateToolName(_) => {
                Self::bad_request(api::error_code::DUPLICATE_TOOL_NAME, error)
            }
            ComponentError::DeploymentRevisionNotFound(_) => {
                Self::not_found(api::error_code::DEPLOYMENT_NOT_FOUND, error)
            }
            ComponentError::ComponentNotFound(_) => {
                Self::not_found(api::error_code::COMPONENT_NOT_FOUND, error)
            }
            ComponentError::ComponentByNameNotFound(_) => {
                Self::not_found(api::error_code::COMPONENT_NOT_FOUND, error)
            }
            ComponentError::UndeclaredAgentTypeInProvisionConfig(_) => {
                Self::bad_request(api::error_code::AGENT_TYPE_NOT_DECLARED, error)
            }
            ComponentError::MissingAgentTypeProvisionConfig(_) => {
                Self::bad_request(api::error_code::AGENT_TYPE_NOT_DECLARED, error)
            }
            ComponentError::MissingToolName
            | ComponentError::InvalidToolName { .. }
            | ComponentError::InvalidTool { .. } => {
                Self::bad_request(api::error_code::INVALID_TOOL_METADATA, error)
            }
            ComponentError::ToolsRequireSupportedGuestExport { .. } => {
                Self::bad_request(api::error_code::TOOL_GUEST_EXPORT_INVALID, error)
            }
            ComponentError::UndeclaredToolInDeploymentConfig(_) => {
                Self::bad_request(api::error_code::TOOL_NOT_DECLARED, error)
            }
            ComponentError::MissingToolDeploymentConfig(_) => {
                Self::bad_request(api::error_code::TOOL_DEPLOYMENT_CONFIG_MISSING, error)
            }
            ComponentError::ToolFileNotFoundInArchive { .. } => {
                Self::bad_request(api::error_code::INITIAL_COMPONENT_FILE_NOT_FOUND, error)
            }
            ComponentError::ConflictingToolFileTarget { .. } => {
                Self::bad_request(api::error_code::INVALID_COMPONENT_FILE_PATH, error)
            }
            ComponentError::InvalidToolMiddlewareName { .. }
            | ComponentError::DuplicateToolMiddlewareName(_)
            | ComponentError::InvalidToolMiddleware { .. }
            | ComponentError::ToolMiddlewaresRequireSupportedGuestExport { .. }
            | ComponentError::UndeclaredToolMiddlewareInProvisionConfig(_)
            | ComponentError::MissingToolMiddlewareProvisionConfig(_) => {
                Self::bad_request(api::error_code::INVALID_TOOL_METADATA, error)
            }
            ComponentError::NewAgentTypeMissingInitialPermissions(_) => Self::bad_request(
                api::error_code::NEW_AGENT_TYPE_MISSING_INITIAL_PERMISSIONS,
                error,
            ),
            ComponentError::InvalidAgentInitialPermissionCard { .. } => Self::bad_request(
                api::error_code::INVALID_AGENT_INITIAL_PERMISSION_CARD,
                error,
            ),
            ComponentError::Unauthorized(inner) => inner.into(),

            ComponentError::LimitExceeded(inner) => inner.into(),

            ComponentError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

impl From<TokenError> for ApiError {
    fn from(value: TokenError) -> Self {
        let error: String = value.to_safe_string();
        match value {
            TokenError::Unauthorized(inner) => inner.into(),
            TokenError::TokenNotFound(_) => {
                Self::not_found(api::error_code::TOKEN_NOT_FOUND, error)
            }
            TokenError::TokenBySecretNotFound => {
                Self::not_found(api::error_code::TOKEN_NOT_FOUND, error)
            }
            TokenError::ParentAccountNotFound(_) => {
                Self::not_found(api::error_code::ACCOUNT_NOT_FOUND, error)
            }
            TokenError::TokenSecretAlreadyExists => {
                Self::conflict(api::error_code::TOKEN_ALREADY_EXISTS, error)
            }
            TokenError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

impl From<OAuth2Error> for ApiError {
    fn from(value: OAuth2Error) -> Self {
        let error: String = value.to_safe_string();
        match value {
            OAuth2Error::InvalidRedirectDomain(_) => {
                Self::bad_request(api::error_code::INVALID_REDIRECT_URL, error)
            }
            OAuth2Error::OAuth2WebflowStateNotFound(_) => {
                Self::not_found(api::error_code::OAUTH_STATE_NOT_FOUND, error)
            }
            OAuth2Error::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

impl From<PermissionShareError> for ApiError {
    fn from(value: PermissionShareError) -> Self {
        let error: String = value.to_safe_string();
        match value {
            PermissionShareError::ConcurrentModification => {
                Self::conflict(api::error_code::CONCURRENT_UPDATE, error)
            }
            PermissionShareError::PermissionShareAlreadyExists => {
                Self::conflict(api::error_code::PERMISSION_SHARE_ALREADY_EXISTS, error)
            }
            PermissionShareError::PermissionShareNotFound(_) => {
                Self::not_found(api::error_code::PERMISSION_SHARE_NOT_FOUND, error)
            }
            PermissionShareError::PermissionShareByNameNotFound(_) => {
                Self::not_found(api::error_code::PERMISSION_SHARE_NOT_FOUND, error)
            }
            PermissionShareError::TargetAccountNotFound(_) => {
                Self::not_found(api::error_code::ACCOUNT_NOT_FOUND, error)
            }
            PermissionShareError::InvalidGrant { .. }
            | PermissionShareError::InvalidRecipient { .. } => {
                Self::bad_request(api::error_code::INVALID_PERMISSION_SHARE_GRANT, error)
            }
            PermissionShareError::GrantNotDelegable(_) => {
                Self::forbidden(api::error_code::AUTH_FORBIDDEN, error)
            }
            PermissionShareError::Unauthorized(inner) => inner.into(),
            PermissionShareError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

impl From<ReportsError> for ApiError {
    fn from(value: ReportsError) -> Self {
        let error: String = value.to_safe_string();
        match value {
            ReportsError::Unauthorized(inner) => inner.into(),
            ReportsError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

impl From<PluginRegistrationError> for ApiError {
    fn from(value: PluginRegistrationError) -> Self {
        let error: String = value.to_safe_string();
        match value {
            PluginRegistrationError::ParentAccountNotFound(_) => {
                Self::not_found(api::error_code::ACCOUNT_NOT_FOUND, error)
            }
            PluginRegistrationError::PluginRegistrationNotFound(_)
            | PluginRegistrationError::PluginRegistrationByNameNotFound { .. }
            | PluginRegistrationError::PluginRegistrationByEmailNotFound { .. } => {
                Self::not_found(api::error_code::PLUGIN_REGISTRATION_NOT_FOUND, error)
            }

            PluginRegistrationError::OplogProcessorComponentDoesNotExist => {
                Self::BadRequest(Json(ErrorsBody {
                    errors: vec![error],
                    code: api::error_code::OPLOG_PROCESSOR_COMPONENT_NOT_FOUND.to_string(),
                    cause: None,
                }))
            }

            PluginRegistrationError::PluginNameAndVersionAlreadyExists => {
                Self::conflict(api::error_code::PLUGIN_REGISTRATION_ALREADY_EXISTS, error)
            }

            PluginRegistrationError::Unauthorized(inner) => inner.into(),
            PluginRegistrationError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

impl From<EnvironmentPluginGrantError> for ApiError {
    fn from(value: EnvironmentPluginGrantError) -> Self {
        let error: String = value.to_safe_string();
        match value {
            EnvironmentPluginGrantError::ParentEnvironmentNotFound(_) => {
                Self::not_found(api::error_code::ENVIRONMENT_NOT_FOUND, error)
            }
            EnvironmentPluginGrantError::EnvironmentPluginGrantNotFound(_) => {
                Self::not_found(api::error_code::RESOURCE_NOT_FOUND, error)
            }

            EnvironmentPluginGrantError::ReferencedPluginNotFound(_) => {
                Self::BadRequest(Json(ErrorsBody {
                    errors: vec![error],
                    code: api::error_code::REFERENCED_PLUGIN_NOT_FOUND.to_string(),
                    cause: None,
                }))
            }

            EnvironmentPluginGrantError::GrantForPluginAlreadyExists => Self::conflict(
                api::error_code::ENVIRONMENT_PLUGIN_GRANT_ALREADY_EXISTS,
                error,
            ),

            EnvironmentPluginGrantError::CannotDeleteBuiltinPluginGrant(_) => Self::forbidden(
                api::error_code::BUILTIN_PLUGIN_GRANT_CANNOT_BE_DELETED,
                error,
            ),

            EnvironmentPluginGrantError::Unauthorized(inner) => inner.into(),
            EnvironmentPluginGrantError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

impl From<ToolReleaseError> for ApiError {
    fn from(value: ToolReleaseError) -> Self {
        let error = value.to_safe_string();
        match value {
            ToolReleaseError::ToolReleaseNotFound(_) => {
                Self::not_found(api::error_code::TOOL_RELEASE_NOT_FOUND, error)
            }
            ToolReleaseError::ReferencedToolReleaseNotFound => {
                Self::not_found(api::error_code::REFERENCED_TOOL_RELEASE_NOT_FOUND, error)
            }
            ToolReleaseError::ParentAccountNotFound(_) => {
                Self::not_found(api::error_code::ACCOUNT_NOT_FOUND, error)
            }
            ToolReleaseError::PublicationToolNotFound(_) => {
                Self::bad_request(api::error_code::TOOL_PUBLICATION_TOOL_NOT_FOUND, error)
            }
            ToolReleaseError::DuplicatePublication(_) => {
                Self::bad_request(api::error_code::DUPLICATE_TOOL_PUBLICATION, error)
            }
            ToolReleaseError::PublicationOwnerMismatch(_) => {
                Self::bad_request(api::error_code::TOOL_PUBLICATION_OWNER_MISMATCH, error)
            }
            ToolReleaseError::PublicationHostSource(_) => Self::bad_request(
                api::error_code::TOOL_PUBLICATION_HOST_SOURCE_NOT_SUPPORTED,
                error,
            ),
            ToolReleaseError::ImmutableReleaseConflict => {
                Self::conflict(api::error_code::TOOL_RELEASE_IMMUTABLE_CONFLICT, error)
            }
            ToolReleaseError::StrictFollowingGrantConflict => Self::conflict(
                api::error_code::TOOL_RELEASE_STRICT_FOLLOWING_GRANT_CONFLICT,
                error,
            ),
            ToolReleaseError::DePublishedReleaseRequiresExplicitRestore
            | ToolReleaseError::ToolReleaseNotPublished
            | ToolReleaseError::ToolReleaseNotDePublished => {
                Self::conflict(api::error_code::TOOL_RELEASE_LIFECYCLE_CONFLICT, error)
            }
            ToolReleaseError::ProtectedToolRelease => {
                Self::forbidden(api::error_code::AUTH_FORBIDDEN, error)
            }
            ToolReleaseError::Unauthorized(inner) => inner.into(),
            ToolReleaseError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

impl From<EnvironmentToolGrantError> for ApiError {
    fn from(value: EnvironmentToolGrantError) -> Self {
        let error = value.to_safe_string();
        match value {
            EnvironmentToolGrantError::ParentEnvironmentNotFound(_) => {
                Self::not_found(api::error_code::ENVIRONMENT_NOT_FOUND, error)
            }
            EnvironmentToolGrantError::EnvironmentToolGrantNotFound(_) => {
                Self::not_found(api::error_code::ENVIRONMENT_TOOL_GRANT_NOT_FOUND, error)
            }
            EnvironmentToolGrantError::ReferencedToolReleaseNotFound => {
                Self::not_found(api::error_code::REFERENCED_TOOL_RELEASE_NOT_FOUND, error)
            }
            EnvironmentToolGrantError::GrantAlreadyExists => Self::conflict(
                api::error_code::ENVIRONMENT_TOOL_GRANT_ALREADY_EXISTS,
                error,
            ),
            EnvironmentToolGrantError::GrantNotDeleted(_)
            | EnvironmentToolGrantError::AdministratorManagedToolGrant(_) => {
                Self::conflict(api::error_code::ENVIRONMENT_TOOL_GRANT_CONFLICT, error)
            }
            EnvironmentToolGrantError::ConcurrentModification => {
                Self::conflict(api::error_code::CONCURRENT_UPDATE, error)
            }
            EnvironmentToolGrantError::ProtectedToolGrant(_) => {
                Self::forbidden(api::error_code::AUTH_FORBIDDEN, error)
            }
            EnvironmentToolGrantError::Unauthorized(inner) => inner.into(),
            EnvironmentToolGrantError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

impl From<EnvironmentToolValidationError> for ApiError {
    fn from(value: EnvironmentToolValidationError) -> Self {
        match value {
            EnvironmentToolValidationError::Grant(error) => error.into(),
            EnvironmentToolValidationError::Publication(error) => error.into(),
        }
    }
}

impl From<ToolMiddlewareReleaseError> for ApiError {
    fn from(value: ToolMiddlewareReleaseError) -> Self {
        let error = value.to_safe_string();
        match value {
            ToolMiddlewareReleaseError::ToolMiddlewareReleaseNotFound(_) => {
                Self::not_found(api::error_code::TOOL_MIDDLEWARE_RELEASE_NOT_FOUND, error)
            }
            ToolMiddlewareReleaseError::ReferencedToolMiddlewareReleaseNotFound => Self::not_found(
                api::error_code::REFERENCED_TOOL_MIDDLEWARE_RELEASE_NOT_FOUND,
                error,
            ),
            ToolMiddlewareReleaseError::ParentAccountNotFound(_) => {
                Self::not_found(api::error_code::ACCOUNT_NOT_FOUND, error)
            }
            ToolMiddlewareReleaseError::Unauthorized(inner) => inner.into(),
            ToolMiddlewareReleaseError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
            ToolMiddlewareReleaseError::ProtectedToolMiddlewareRelease => {
                Self::forbidden(api::error_code::AUTH_FORBIDDEN, error)
            }
            ToolMiddlewareReleaseError::ImmutableReleaseConflict => Self::conflict(
                api::error_code::TOOL_MIDDLEWARE_RELEASE_IMMUTABLE_CONFLICT,
                error,
            ),
            ToolMiddlewareReleaseError::StrictFollowingGrantConflict => Self::conflict(
                api::error_code::TOOL_MIDDLEWARE_RELEASE_STRICT_FOLLOWING_GRANT_CONFLICT,
                error,
            ),
            ToolMiddlewareReleaseError::PublicationToolNotFound(_) => Self::bad_request(
                api::error_code::TOOL_MIDDLEWARE_PUBLICATION_MIDDLEWARE_NOT_FOUND,
                error,
            ),
            ToolMiddlewareReleaseError::DuplicatePublication(_) => Self::bad_request(
                api::error_code::DUPLICATE_TOOL_MIDDLEWARE_PUBLICATION,
                error,
            ),
            ToolMiddlewareReleaseError::PublicationOwnerMismatch(_) => Self::bad_request(
                api::error_code::TOOL_MIDDLEWARE_PUBLICATION_OWNER_MISMATCH,
                error,
            ),
            ToolMiddlewareReleaseError::PublicationHostSource(_) => Self::bad_request(
                api::error_code::TOOL_MIDDLEWARE_PUBLICATION_HOST_SOURCE_NOT_SUPPORTED,
                error,
            ),
            ToolMiddlewareReleaseError::DePublishedReleaseRequiresExplicitRestore
            | ToolMiddlewareReleaseError::ToolMiddlewareReleaseNotPublished
            | ToolMiddlewareReleaseError::ToolMiddlewareReleaseNotDePublished => Self::conflict(
                api::error_code::TOOL_MIDDLEWARE_RELEASE_LIFECYCLE_CONFLICT,
                error,
            ),
        }
    }
}

impl From<EnvironmentToolMiddlewareGrantError> for ApiError {
    fn from(value: EnvironmentToolMiddlewareGrantError) -> Self {
        let error = value.to_safe_string();
        match value {
            EnvironmentToolMiddlewareGrantError::ParentEnvironmentNotFound(_) => {
                Self::not_found(api::error_code::ENVIRONMENT_NOT_FOUND, error)
            }
            EnvironmentToolMiddlewareGrantError::EnvironmentToolMiddlewareGrantNotFound(_) => {
                Self::not_found(
                    api::error_code::ENVIRONMENT_TOOL_MIDDLEWARE_GRANT_NOT_FOUND,
                    error,
                )
            }
            EnvironmentToolMiddlewareGrantError::ReferencedToolMiddlewareReleaseNotFound => {
                Self::not_found(
                    api::error_code::REFERENCED_TOOL_MIDDLEWARE_RELEASE_NOT_FOUND,
                    error,
                )
            }
            EnvironmentToolMiddlewareGrantError::Unauthorized(inner) => inner.into(),
            EnvironmentToolMiddlewareGrantError::InternalError(_) => {
                Self::InternalError(Json(ErrorBody {
                    error,
                    code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                    cause: Some(value.into_anyhow()),
                }))
            }
            EnvironmentToolMiddlewareGrantError::ProtectedToolGrant(_) => Self::forbidden(
                api::error_code::ENVIRONMENT_TOOL_MIDDLEWARE_GRANT_PROTECTED,
                error,
            ),
            EnvironmentToolMiddlewareGrantError::GrantAlreadyExists => Self::conflict(
                api::error_code::ENVIRONMENT_TOOL_MIDDLEWARE_GRANT_ALREADY_EXISTS,
                error,
            ),
            _ => Self::conflict(
                api::error_code::ENVIRONMENT_TOOL_MIDDLEWARE_GRANT_CONFLICT,
                error,
            ),
        }
    }
}

impl From<EnvironmentToolMiddlewareValidationError> for ApiError {
    fn from(value: EnvironmentToolMiddlewareValidationError) -> Self {
        match value {
            EnvironmentToolMiddlewareValidationError::Grant(error) => error.into(),
            EnvironmentToolMiddlewareValidationError::Publication(error) => error.into(),
        }
    }
}

impl From<DeploymentWriteError> for ApiError {
    fn from(value: DeploymentWriteError) -> Self {
        let error: String = value.to_safe_string();
        match value {
            DeploymentWriteError::ParentEnvironmentNotFound(_) => {
                Self::not_found(api::error_code::ENVIRONMENT_NOT_FOUND, error)
            }
            DeploymentWriteError::DeploymentNotFound(_) => {
                Self::not_found(api::error_code::DEPLOYMENT_NOT_FOUND, error)
            }
            DeploymentWriteError::InvalidNativeToolDeclaration { .. }
            | DeploymentWriteError::DuplicateRouterFileTarget
            | DeploymentWriteError::InvalidProcessorInstallations { .. }
            | DeploymentWriteError::DuplicateRemoteToolName(_) => {
                Self::BadRequest(Json(ErrorsBody {
                    errors: vec![error],
                    code: api::error_code::deployment_validation::FAILED.to_string(),
                    cause: None,
                }))
            }

            DeploymentWriteError::DeploymentValidationFailed(failed_validations) => {
                Self::BadRequest(Json(ErrorsBody {
                    errors: failed_validations
                        .into_iter()
                        .map(|fv| {
                            format!(
                                "{}: {}",
                                deployment_validation_subcode(&fv),
                                fv.to_safe_string()
                            )
                        })
                        .collect(),
                    code: api::error_code::deployment_validation::FAILED.to_string(),
                    cause: None,
                }))
            }

            DeploymentWriteError::ConcurrentDeployment => {
                Self::conflict(api::error_code::CONCURRENT_UPDATE, error)
            }
            DeploymentWriteError::TypeIdSpaceExhausted => {
                Self::bad_request(api::error_code::LIMIT_EXCEEDED, error)
            }
            DeploymentWriteError::NoOpDeployment => {
                Self::conflict(api::error_code::DEPLOYMENT_NOOP, error)
            }
            DeploymentWriteError::VersionAlreadyExists { .. } => {
                Self::conflict(api::error_code::DEPLOYMENT_VERSION_ALREADY_EXISTS, error)
            }
            DeploymentWriteError::DeploymentHashMismatch { .. } => {
                Self::conflict(api::error_code::DEPLOYMENT_HASH_MISMATCH, error)
            }
            DeploymentWriteError::EnvironmentNotYetDeployed => {
                Self::conflict(api::error_code::ENVIRONMENT_NOT_DEPLOYED, error)
            }
            DeploymentWriteError::ToolReleaseImmutableConflict => {
                Self::conflict(api::error_code::TOOL_RELEASE_IMMUTABLE_CONFLICT, error)
            }
            DeploymentWriteError::ToolReleaseDePublishedConflict => {
                Self::conflict(api::error_code::TOOL_RELEASE_LIFECYCLE_CONFLICT, error)
            }
            DeploymentWriteError::ToolMiddlewareReleaseImmutableConflict => Self::conflict(
                api::error_code::TOOL_MIDDLEWARE_RELEASE_IMMUTABLE_CONFLICT,
                error,
            ),
            DeploymentWriteError::ToolMiddlewareReleaseDePublishedConflict => Self::conflict(
                api::error_code::TOOL_MIDDLEWARE_RELEASE_LIFECYCLE_CONFLICT,
                error,
            ),
            DeploymentWriteError::ToolPublication(inner) => inner.into(),
            DeploymentWriteError::ToolMiddlewarePublication(inner) => inner.into(),

            DeploymentWriteError::Unauthorized(inner) => inner.into(),
            DeploymentWriteError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

impl From<DeploymentError> for ApiError {
    fn from(value: DeploymentError) -> Self {
        let error: String = value.to_safe_string();
        match value {
            DeploymentError::ParentEnvironmentNotFound(_) => {
                Self::not_found(api::error_code::ENVIRONMENT_NOT_FOUND, error)
            }
            DeploymentError::DeploymentNotFound(_) => {
                Self::not_found(api::error_code::DEPLOYMENT_NOT_FOUND, error)
            }
            DeploymentError::AgentTypeNotFound(_) => {
                Self::not_found(api::error_code::AGENT_TYPE_NOT_FOUND, error)
            }
            DeploymentError::ToolNotFound(_) | DeploymentError::ToolMiddlewareNotFound(_) => {
                Self::not_found(api::error_code::TOOL_NOT_FOUND, error)
            }

            DeploymentError::Unauthorized(inner) => inner.into(),
            DeploymentError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

impl From<DomainRegistrationError> for ApiError {
    fn from(value: DomainRegistrationError) -> Self {
        let error: String = value.to_safe_string();
        match value {
            DomainRegistrationError::ParentEnvironmentNotFound(_) => {
                Self::not_found(api::error_code::ENVIRONMENT_NOT_FOUND, error)
            }
            DomainRegistrationError::DomainRegistrationNotFound(_) => {
                Self::not_found(api::error_code::DOMAIN_REGISTRATION_NOT_FOUND, error)
            }
            DomainRegistrationError::DomainRegistrationByDomainNotFound(_) => {
                Self::not_found(api::error_code::DOMAIN_REGISTRATION_NOT_FOUND, error)
            }

            DomainRegistrationError::DomainCannotBeProvisioned { .. } => {
                Self::BadRequest(Json(ErrorsBody {
                    errors: vec![error],
                    code: api::error_code::DOMAIN_CANNOT_BE_PROVISIONED.to_string(),
                    cause: None,
                }))
            }

            DomainRegistrationError::DomainAlreadyExists(_) => {
                Self::conflict(api::error_code::DOMAIN_ALREADY_EXISTS, error)
            }

            DomainRegistrationError::DomainReserved(_) => {
                Self::bad_request(api::error_code::DOMAIN_RESERVED, error)
            }

            DomainRegistrationError::InvalidDomain(_) => {
                Self::bad_request(api::error_code::INVALID_DOMAIN, error)
            }

            DomainRegistrationError::DomainNotCanonical { .. } => {
                Self::bad_request(api::error_code::DOMAIN_NOT_CANONICAL, error)
            }

            DomainRegistrationError::DomainNotValidForHttpApi { .. } => {
                Self::bad_request(api::error_code::DOMAIN_NOT_VALID_FOR_HTTP_API, error)
            }

            DomainRegistrationError::DomainNotValidForMcp { .. } => {
                Self::bad_request(api::error_code::DOMAIN_NOT_VALID_FOR_MCP, error)
            }

            DomainRegistrationError::Unauthorized(inner) => inner.into(),
            DomainRegistrationError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

impl From<SecuritySchemeError> for ApiError {
    fn from(value: SecuritySchemeError) -> Self {
        let error: String = value.to_safe_string();
        match value {
            SecuritySchemeError::ParentEnvironmentNotFound(_) => {
                Self::not_found(api::error_code::ENVIRONMENT_NOT_FOUND, error)
            }
            SecuritySchemeError::SecuritySchemeNotFound(_) => {
                Self::not_found(api::error_code::SECURITY_SCHEME_NOT_FOUND, error)
            }
            SecuritySchemeError::SecuritySchemeForNameNotFound(_) => {
                Self::not_found(api::error_code::SECURITY_SCHEME_NOT_FOUND, error)
            }

            SecuritySchemeError::InvalidRedirectUrl => {
                Self::bad_request(api::error_code::INVALID_REDIRECT_URL, error)
            }
            SecuritySchemeError::InvalidLoginConfiguration(_) => {
                Self::bad_request(api::error_code::INVALID_SECURITY_SCHEME_LOGIN, error)
            }
            SecuritySchemeError::InvalidCustomProviderIssuerUrl(_) => {
                Self::bad_request(api::error_code::INVALID_CUSTOM_PROVIDER_ISSUER_URL, error)
            }

            SecuritySchemeError::SecuritySchemeWithNameAlreadyExists(_) => {
                Self::conflict(api::error_code::SECURITY_SCHEME_ALREADY_EXISTS, error)
            }
            SecuritySchemeError::ConcurrentUpdateAttempt => {
                Self::conflict(api::error_code::CONCURRENT_UPDATE, error)
            }

            SecuritySchemeError::Unauthorized(inner) => inner.into(),
            SecuritySchemeError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

impl From<McpOAuthError> for ApiError {
    fn from(value: McpOAuthError) -> Self {
        Arc::new(value).into()
    }
}

impl From<Arc<McpOAuthError>> for ApiError {
    fn from(value: Arc<McpOAuthError>) -> Self {
        let error = value.to_safe_string();
        match value.as_ref() {
            McpOAuthError::ImportNotFound => {
                Self::not_found(api::error_code::DEPLOYMENT_NOT_FOUND, error)
            }
            McpOAuthError::SchemeNotFound => {
                Self::not_found(api::error_code::SECURITY_SCHEME_NOT_FOUND, error)
            }
            McpOAuthError::NotOAuth
            | McpOAuthError::InvalidCallback
            | McpOAuthError::ConsentDenied => {
                Self::bad_request(api::error_code::INVALID_OAUTH_SESSION, error)
            }
            McpOAuthError::ContextChanged | McpOAuthError::RefreshUnresolved(_) => {
                Self::conflict(api::error_code::CONCURRENT_UPDATE, error)
            }
            McpOAuthError::AuthorizationRequired(_) => {
                Self::conflict(api::error_code::INVALID_OAUTH_SESSION, error)
            }
            McpOAuthError::OwnerMismatch | McpOAuthError::Unauthorized(_) => {
                Self::forbidden(api::error_code::AUTH_FORBIDDEN, error)
            }
            McpOAuthError::AccountUsage(inner) => match inner {
                AccountUsageError::LimitExceeded(_) => Self::LimitExceeded(Json(ErrorBody {
                    error,
                    code: api::error_code::LIMIT_EXCEEDED.to_string(),
                    cause: None,
                })),
                AccountUsageError::ComponentTooLarge(_) => {
                    Self::bad_request(api::error_code::LIMIT_EXCEEDED, error)
                }
                AccountUsageError::AccountNotfound(_) => {
                    Self::not_found(api::error_code::ACCOUNT_NOT_FOUND, error)
                }
                AccountUsageError::OverageNotEligible => {
                    Self::bad_request(api::error_code::MONTHLY_USAGE_MODE_NOT_ELIGIBLE, error)
                }
                AccountUsageError::MonthlyUsageModeUnchanged(_) => {
                    Self::bad_request(api::error_code::MONTHLY_USAGE_MODE_UNCHANGED, error)
                }
                AccountUsageError::MonthlyUsageModeChangeNotAllowed => Self::forbidden(
                    api::error_code::MONTHLY_USAGE_MODE_CHANGE_NOT_ALLOWED,
                    error,
                ),
                AccountUsageError::Unauthorized(_) => {
                    Self::forbidden(api::error_code::AUTH_FORBIDDEN, error)
                }
                AccountUsageError::InternalError(_) => Self::internal(
                    api::error_code::INTERNAL_UNKNOWN,
                    error,
                    Some(anyhow::Error::new(value)),
                ),
            },
            McpOAuthError::Transport(golem_mcp_import::transport::TransportError::Denied) => {
                Self::forbidden(api::error_code::AUTH_FORBIDDEN, error)
            }
            McpOAuthError::Transport(
                golem_mcp_import::transport::TransportError::Configuration(_)
                | golem_mcp_import::transport::TransportError::InvalidInput(_),
            ) => Self::bad_request(api::error_code::INVALID_OAUTH_SESSION, error),
            McpOAuthError::Transport(
                golem_mcp_import::transport::TransportError::OAuthGrantRejected
                | golem_mcp_import::transport::TransportError::AuthorizationRequired(_),
            ) => Self::internal(api::error_code::MCP_IMPORT_UPSTREAM_REJECTED, error, None),
            McpOAuthError::Transport(_) => Self::internal(
                api::error_code::MCP_IMPORT_UPSTREAM_UNAVAILABLE,
                error,
                None,
            ),
            McpOAuthError::InternalError(_) => Self::internal(
                api::error_code::INTERNAL_UNKNOWN,
                error,
                Some(anyhow::Error::new(value)),
            ),
        }
    }
}

impl From<McpImportResolverError> for ApiError {
    fn from(value: McpImportResolverError) -> Self {
        match value {
            McpImportResolverError::OAuth(error) => error.into(),
            McpImportResolverError::SourceUnavailable {
                import_index,
                error,
            } => {
                let mut error = Self::from(*error);
                match &mut error {
                    Self::BadRequest(body) => {
                        for message in &mut body.0.errors {
                            *message = format!("MCP import {import_index}: {message}");
                        }
                    }
                    Self::Forbidden(body) => {
                        body.0.error = format!("MCP import {import_index}: {}", body.0.error);
                    }
                    Self::Unauthorized(body)
                    | Self::NotFound(body)
                    | Self::Conflict(body)
                    | Self::LimitExceeded(body)
                    | Self::ServiceUnavailable(body, _)
                    | Self::InternalError(body) => {
                        body.0.error = format!("MCP import {import_index}: {}", body.0.error);
                    }
                }
                error
            }
            McpImportResolverError::Projection(error) => {
                Self::internal(api::error_code::MCP_IMPORT_PROJECTION_FAILED, error, None)
            }
            McpImportResolverError::Fetch(error) => {
                Self::internal(api::error_code::INTERNAL_UNKNOWN, error, None)
            }
            other => Self::internal(
                api::error_code::MCP_IMPORT_UPSTREAM_UNAVAILABLE,
                other.to_string(),
                None,
            ),
        }
    }
}

impl From<HttpApiDeploymentError> for ApiError {
    fn from(value: HttpApiDeploymentError) -> Self {
        let error: String = value.to_safe_string();
        match value {
            HttpApiDeploymentError::ParentEnvironmentNotFound(_) => {
                Self::not_found(api::error_code::ENVIRONMENT_NOT_FOUND, error)
            }
            HttpApiDeploymentError::DeploymentRevisionNotFound(_) => {
                Self::not_found(api::error_code::DEPLOYMENT_NOT_FOUND, error)
            }
            HttpApiDeploymentError::HttpApiDeploymentNotFound(_) => {
                Self::not_found(api::error_code::DEPLOYMENT_NOT_FOUND, error)
            }
            HttpApiDeploymentError::HttpApiDeploymentByDomainNotFound(_) => {
                Self::not_found(api::error_code::DEPLOYMENT_NOT_FOUND, error)
            }

            HttpApiDeploymentError::DomainNotRegistered(_) => Self::Conflict(Json(ErrorBody {
                error,
                code: api::error_code::DOMAIN_NOT_REGISTERED.to_string(),
                cause: None,
            })),

            HttpApiDeploymentError::DomainNotValidForHttpApi { .. } => {
                Self::bad_request(api::error_code::DOMAIN_NOT_VALID_FOR_HTTP_API, error)
            }

            HttpApiDeploymentError::HttpApiDeploymentForDomainAlreadyExists(_) => {
                Self::conflict(api::error_code::HTTP_API_DEPLOYMENT_ALREADY_EXISTS, error)
            }
            HttpApiDeploymentError::DomainHasMcpDeployment(_) => {
                Self::conflict(api::error_code::DOMAIN_HAS_MCP_DEPLOYMENT, error)
            }
            HttpApiDeploymentError::ConcurrentUpdate => {
                Self::conflict(api::error_code::CONCURRENT_UPDATE, error)
            }

            HttpApiDeploymentError::Unauthorized(inner) => inner.into(),
            HttpApiDeploymentError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

impl From<McpDeploymentError> for ApiError {
    fn from(value: McpDeploymentError) -> Self {
        let error: String = value.to_safe_string();
        match value {
            McpDeploymentError::ParentEnvironmentNotFound(_) => {
                Self::not_found(api::error_code::ENVIRONMENT_NOT_FOUND, error)
            }
            McpDeploymentError::DeploymentRevisionNotFound(_) => {
                Self::not_found(api::error_code::DEPLOYMENT_NOT_FOUND, error)
            }
            McpDeploymentError::McpDeploymentNotFound(_) => {
                Self::not_found(api::error_code::DEPLOYMENT_NOT_FOUND, error)
            }
            McpDeploymentError::McpDeploymentByDomainNotFound(_) => {
                Self::not_found(api::error_code::DEPLOYMENT_NOT_FOUND, error)
            }

            McpDeploymentError::DomainNotRegistered(_) => Self::Conflict(Json(ErrorBody {
                error,
                code: api::error_code::DOMAIN_NOT_REGISTERED.to_string(),
                cause: None,
            })),

            McpDeploymentError::DomainNotValidForMcp { .. } => {
                Self::bad_request(api::error_code::DOMAIN_NOT_VALID_FOR_MCP, error)
            }

            McpDeploymentError::McpDeploymentForDomainAlreadyExists(_) => {
                Self::conflict(api::error_code::MCP_DEPLOYMENT_ALREADY_EXISTS, error)
            }
            McpDeploymentError::DomainHasHttpApiDeployment(_) => {
                Self::conflict(api::error_code::DOMAIN_HAS_HTTP_API_DEPLOYMENT, error)
            }
            McpDeploymentError::ConcurrentUpdate => {
                Self::conflict(api::error_code::CONCURRENT_UPDATE, error)
            }

            McpDeploymentError::Unauthorized(inner) => inner.into(),
            McpDeploymentError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

impl From<AgentSecretError> for ApiError {
    fn from(value: AgentSecretError) -> Self {
        let error: String = value.to_safe_string();
        match value {
            AgentSecretError::ConcurrentModification => {
                Self::conflict(api::error_code::CONCURRENT_UPDATE, error)
            }
            AgentSecretError::AgentSecretForPathAlreadyExists { .. } => {
                Self::conflict(api::error_code::AGENT_SECRET_ALREADY_EXISTS, error)
            }
            AgentSecretError::AgentSecretValueDoesNotMatchType { .. } => {
                Self::bad_request(api::error_code::AGENT_SECRET_VALUE_TYPE_MISMATCH, error)
            }
            AgentSecretError::InvalidOAuthSecret(_)
            | AgentSecretError::OAuthClientSecretCycle { .. } => {
                Self::bad_request(api::error_code::AGENT_SECRET_INVALID_OAUTH, error)
            }
            AgentSecretError::AgentSecretNotFound(_)
            | AgentSecretError::AgentSecretByPathNotFound { .. } => {
                Self::not_found(api::error_code::AGENT_SECRET_NOT_FOUND, error)
            }
            AgentSecretError::ParentEnvironmentNotFound(_) => {
                Self::not_found(api::error_code::ENVIRONMENT_NOT_FOUND, error)
            }
            AgentSecretError::Unauthorized(inner) => inner.into(),
            AgentSecretError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

impl From<OAuthSecretError> for ApiError {
    fn from(value: OAuthSecretError) -> Self {
        let error: String = value.to_safe_string();
        match value {
            OAuthSecretError::NotOAuth(_)
            | OAuthSecretError::ClientSecretUnavailable(_)
            | OAuthSecretError::ClientSecretDestination(_)
            | OAuthSecretError::Transport(TransportError::Denied) => {
                Self::bad_request(api::error_code::AGENT_SECRET_INVALID_OAUTH, error)
            }
            OAuthSecretError::InvalidCallback
            | OAuthSecretError::ConsentDenied
            | OAuthSecretError::Transport(
                TransportError::Configuration(_)
                | TransportError::InvalidInput(_)
                | TransportError::OAuthGrantRejected,
            ) => Self::bad_request(api::error_code::INVALID_OAUTH_SESSION, error),
            OAuthSecretError::Changed => Self::conflict(api::error_code::CONCURRENT_UPDATE, error),
            OAuthSecretError::ConsentRequired => {
                Self::conflict(api::error_code::INVALID_OAUTH_SESSION, error)
            }
            OAuthSecretError::Secret(inner) => inner.into(),
            OAuthSecretError::AccountUsage(inner) => inner.into(),
            OAuthSecretError::Transport(_) => {
                Self::internal(api::error_code::OAUTH_SERVER_REQUEST_FAILED, error, None)
            }
            OAuthSecretError::InternalError(_) => Self::internal(
                api::error_code::INTERNAL_UNKNOWN,
                error,
                Some(value.into_anyhow()),
            ),
        }
    }
}

impl From<RetryPolicyError> for ApiError {
    fn from(value: RetryPolicyError) -> Self {
        let error: String = value.to_safe_string();
        match value {
            RetryPolicyError::InvalidPredicateJson(_) => {
                Self::bad_request(api::error_code::RETRY_POLICY_INVALID_PREDICATE_JSON, error)
            }
            RetryPolicyError::InvalidPolicyJson(_) => {
                Self::bad_request(api::error_code::RETRY_POLICY_INVALID_POLICY_JSON, error)
            }
            RetryPolicyError::ConcurrentModification => {
                Self::conflict(api::error_code::CONCURRENT_UPDATE, error)
            }
            RetryPolicyError::RetryPolicyForNameAlreadyExists { .. } => {
                Self::conflict(api::error_code::RETRY_POLICY_ALREADY_EXISTS, error)
            }
            RetryPolicyError::RetryPolicyNotFound(_)
            | RetryPolicyError::RetryPolicyByNameNotFound { .. } => {
                Self::not_found(api::error_code::RETRY_POLICY_NOT_FOUND, error)
            }
            RetryPolicyError::ParentEnvironmentNotFound(_) => {
                Self::not_found(api::error_code::ENVIRONMENT_NOT_FOUND, error)
            }
            RetryPolicyError::Unauthorized(inner) => inner.into(),
            RetryPolicyError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                error,
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

impl From<ResourceDefinitionError> for ApiError {
    fn from(value: ResourceDefinitionError) -> Self {
        let error: String = value.to_safe_string();
        match value {
            ResourceDefinitionError::ConcurrentUpdate => {
                Self::conflict(api::error_code::CONCURRENT_UPDATE, error)
            }
            ResourceDefinitionError::LimitTypeCannotBeChanged => {
                Self::bad_request(api::error_code::RESOURCE_LIMIT_TYPE_IMMUTABLE, error)
            }
            ResourceDefinitionError::ResourceDefinitionForNameAlreadyExists(_) => {
                Self::conflict(api::error_code::RESOURCE_DEFINITION_ALREADY_EXISTS, error)
            }
            ResourceDefinitionError::ResourceDefinitionNotFound(_) => {
                Self::not_found(api::error_code::RESOURCE_DEFINITION_NOT_FOUND, error)
            }
            ResourceDefinitionError::ResourceDefinitionByNameNotFound(_) => {
                Self::not_found(api::error_code::RESOURCE_DEFINITION_NOT_FOUND, error)
            }
            ResourceDefinitionError::ParentEnvironmentNotFound(_) => {
                Self::not_found(api::error_code::ENVIRONMENT_NOT_FOUND, error)
            }
            ResourceDefinitionError::Unauthorized(inner) => inner.into(),
            ResourceDefinitionError::InternalError(_) => Self::InternalError(Json(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            })),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::model::card::CardRepoError;
    use crate::services::component::ComponentError;
    use golem_common::base_model::agent_secret::CanonicalAgentSecretPath;
    use golem_common::base_model::quota::ResourceName;
    use test_r::test;

    #[test]
    fn an_unavailable_audit_maps_to_a_retryable_503() {
        use golem_service_base::model::auth::AuthorizationError;
        use golem_service_base::model::auth::audit::AuditUnavailable;

        let api_error: ApiError = AuthorizationError::AuditUnavailable(AuditUnavailable {
            retry_after: std::time::Duration::from_secs(5),
        })
        .into();

        match api_error {
            ApiError::ServiceUnavailable(Json(body), retry_after) => {
                assert_eq!(body.code, api::error_code::AUDIT_UNAVAILABLE);
                assert_eq!(retry_after, "5");
            }
            other => panic!("expected ServiceUnavailable, got: {other:?}"),
        }
    }

    #[test]
    fn a_card_operation_whose_audit_record_cannot_be_written_is_a_retryable_503() {
        use golem_service_base::model::auth::AuthorizationError;
        use golem_service_base::model::auth::audit::AuditUnavailable;

        let api_error: ApiError =
            CardError::Unauthorized(AuthorizationError::AuditUnavailable(AuditUnavailable {
                retry_after: std::time::Duration::from_secs(5),
            }))
            .into();

        assert!(
            matches!(api_error, ApiError::ServiceUnavailable(..)),
            "{api_error:?}"
        );
    }

    #[test]
    fn a_card_refusal_stays_a_403() {
        use golem_service_base::model::auth::AuthorizationError;

        let api_error: ApiError = CardError::Unauthorized(
            AuthorizationError::SystemOnlyActionNotAllowed("revoke".to_string()),
        )
        .into();

        assert!(matches!(api_error, ApiError::Forbidden(_)), "{api_error:?}");
    }

    #[test]
    fn router_index_errors_preserve_failure_categories() {
        assert!(matches!(
            ApiError::from(DeploymentWriteError::DuplicateRouterFileTarget),
            ApiError::BadRequest(_)
        ));
        assert!(matches!(
            ApiError::from(DeploymentWriteError::from(anyhow::anyhow!(
                "storage failure"
            ))),
            ApiError::InternalError(_)
        ));
    }

    #[test]
    fn an_mcp_tool_with_the_name_of_a_default_tool_is_a_deployment_bad_request() {
        let body = bad_request_from_validations(vec![
            DeployValidationError::McpImportToolHasDefaultToolName {
                index: 1,
                tool_name: "bash".into(),
            },
        ]);
        assert_eq!(body.code, api::error_code::deployment_validation::FAILED);
        assert_eq!(body.errors.len(), 1);
        assert!(body.errors[0].contains(
            "MCP import 1 supplies a tool named 'bash', which is the name of a default tool"
        ));
    }

    #[test]
    fn an_mcp_import_that_cannot_be_read_and_can_supply_a_default_tool_name_is_a_deployment_bad_request()
     {
        let body = bad_request_from_validations(vec![
            DeployValidationError::McpImportNotReadWithDefaultToolName {
                index: 2,
                tool_name: "bash".into(),
                reason: "upstream is unavailable".into(),
            },
        ]);
        assert_eq!(body.code, api::error_code::deployment_validation::FAILED);
        assert_eq!(body.errors.len(), 1);
        assert!(body.errors[0].contains("MCP import 2 can supply a tool named 'bash'"));
        assert!(body.errors[0].contains("upstream is unavailable"));
    }

    #[test]
    fn invalid_mcp_import_is_a_deployment_bad_request() {
        let body = bad_request_from_validations(vec![DeployValidationError::InvalidMcpImport {
            index: 3,
            reason: "auth and securityScheme are mutually exclusive".into(),
        }]);
        assert_eq!(body.code, api::error_code::deployment_validation::FAILED);
        assert_eq!(body.errors.len(), 1);
        assert!(body.errors[0].contains("Invalid MCP import 3"));
        assert!(body.errors[0].contains("mutually exclusive"));
    }

    #[test]
    fn resource_override_errors_use_distinct_http_statuses() {
        assert!(matches!(
            ApiError::from(AccountResourceOverrideError::NotUserConfigurable(
                "Storage limit",
            )),
            ApiError::BadRequest(_)
        ));
        assert!(matches!(
            ApiError::from(AccountResourceOverrideError::ExceedsPlanCeiling(
                "Storage limit",
                10,
            )),
            ApiError::LimitExceeded(_)
        ));
        assert!(matches!(
            ApiError::from(AccountResourceOverrideError::FeatureDisabled(
                "Maximum storage per agent"
            )),
            ApiError::BadRequest(_)
        ));
        assert!(matches!(
            ApiError::from(AccountResourceOverrideError::OwnerOnly),
            ApiError::Forbidden(_)
        ));
        assert!(matches!(
            ApiError::from(AccountResourceOverrideError::AccountNotFound(
                golem_common::model::account::AccountId::new()
            )),
            ApiError::NotFound(_)
        ));
    }

    fn bad_request_from_validations(errors: Vec<DeployValidationError>) -> ErrorsBody {
        let api_error = ApiError::from(DeploymentWriteError::DeploymentValidationFailed(errors));

        match api_error {
            ApiError::BadRequest(body) => body.0,
            other => panic!("Expected BadRequest, got: {other:?}"),
        }
    }

    #[test]
    fn deployment_validation_single_error_uses_specific_code() {
        let body =
            bad_request_from_validations(vec![DeployValidationError::AgentSecretTypeConflict {
                path: CanonicalAgentSecretPath(vec!["apiKey".to_string()]),
            }]);

        assert_eq!(body.code, api::error_code::deployment_validation::FAILED);
        assert_eq!(body.errors.len(), 1);
        assert!(body.errors[0].starts_with(&format!(
            "{}: ",
            api::error_code::deployment_validation::AGENT_SECRET_TYPE_CONFLICT
        )));
    }

    #[test]
    fn deployment_validation_homogeneous_multi_error_uses_failed_top_level_code() {
        let body = bad_request_from_validations(vec![
            DeployValidationError::AgentSecretTypeConflict {
                path: CanonicalAgentSecretPath(vec!["apiKey".to_string()]),
            },
            DeployValidationError::AgentSecretTypeConflict {
                path: CanonicalAgentSecretPath(vec!["dbPassword".to_string()]),
            },
        ]);

        assert_eq!(body.code, api::error_code::deployment_validation::FAILED);
        assert_eq!(body.errors.len(), 2);
        assert!(body.errors.iter().all(|error| {
            error.starts_with(&format!(
                "{}: ",
                api::error_code::deployment_validation::AGENT_SECRET_TYPE_CONFLICT
            ))
        }));
    }

    #[test]
    fn deployment_validation_mixed_multi_error_uses_failed_top_level_code() {
        let body = bad_request_from_validations(vec![
            DeployValidationError::AgentSecretTypeConflict {
                path: CanonicalAgentSecretPath(vec!["apiKey".to_string()]),
            },
            DeployValidationError::ConflictingResourceDefinitions {
                name: ResourceName("cpu".to_string()),
            },
        ]);

        assert_eq!(body.code, api::error_code::deployment_validation::FAILED);
        assert_eq!(body.errors.len(), 2);
        assert!(body.errors.iter().any(|error| {
            error.starts_with(&format!(
                "{}: ",
                api::error_code::deployment_validation::AGENT_SECRET_TYPE_CONFLICT
            ))
        }));
        assert!(body.errors.iter().any(|error| {
            error.starts_with(&format!(
                "{}: ",
                api::error_code::deployment_validation::CONFLICTING_RESOURCE_DEFINITIONS
            ))
        }));
    }

    #[test]
    fn deployment_validation_reset_override_uses_specific_subcode() {
        let body = bad_request_from_validations(vec![
            DeployValidationError::ResetOverrideRequiresCompatibilityCheckDisabled,
        ]);

        assert_eq!(body.code, api::error_code::deployment_validation::FAILED);
        assert_eq!(body.errors.len(), 1);
        assert!(body.errors[0].starts_with(&format!(
            "{}: ",
            api::error_code::deployment_validation::RESET_OVERRIDE_REQUIRES_COMPATIBILITY_CHECK_DISABLED
        )));
    }

    #[test]
    fn component_reset_override_disabled_maps_to_specific_code() {
        let api_error =
            ApiError::from(ComponentError::ResetOverrideRequiresCompatibilityCheckDisabled);

        match api_error {
            ApiError::Conflict(body) => {
                assert_eq!(
                    body.0.code,
                    api::error_code::RESET_OVERRIDE_REQUIRES_COMPATIBILITY_CHECK_DISABLED
                );
            }
            other => panic!("Expected Conflict, got: {other:?}"),
        }
    }

    #[test]
    fn card_tree_changed_during_revoke_maps_to_concurrent_update() {
        let api_error = ApiError::from(CardError::from(CardRepoError::CardTreeChangedDuringDelete));

        match api_error {
            ApiError::Conflict(body) => {
                assert_eq!(body.0.code, api::error_code::CONCURRENT_UPDATE);
            }
            other => panic!("Expected Conflict, got: {other:?}"),
        }
    }

    fn status_and_code(api_error: ApiError) -> (&'static str, String) {
        match api_error {
            ApiError::BadRequest(body) => ("bad_request", body.0.code),
            ApiError::NotFound(body) => ("not_found", body.0.code),
            ApiError::Conflict(body) => ("conflict", body.0.code),
            ApiError::Forbidden(body) => ("forbidden", body.0.code),
            other => panic!("Expected client error, got: {other:?}"),
        }
    }

    #[test]
    fn tool_release_errors_use_specific_codes() {
        use golem_common::model::tool::ToolName;
        use golem_common::model::tool_release::ToolReleaseId;

        let tool_name = ToolName::try_from("echo").unwrap();
        let cases = [
            (
                ToolReleaseError::ImmutableReleaseConflict,
                "conflict",
                api::error_code::TOOL_RELEASE_IMMUTABLE_CONFLICT,
            ),
            (
                ToolReleaseError::StrictFollowingGrantConflict,
                "conflict",
                api::error_code::TOOL_RELEASE_STRICT_FOLLOWING_GRANT_CONFLICT,
            ),
            (
                ToolReleaseError::ToolReleaseNotFound(ToolReleaseId::new()),
                "not_found",
                api::error_code::TOOL_RELEASE_NOT_FOUND,
            ),
            (
                ToolReleaseError::ReferencedToolReleaseNotFound,
                "not_found",
                api::error_code::REFERENCED_TOOL_RELEASE_NOT_FOUND,
            ),
            (
                ToolReleaseError::PublicationToolNotFound(tool_name.clone()),
                "bad_request",
                api::error_code::TOOL_PUBLICATION_TOOL_NOT_FOUND,
            ),
            (
                ToolReleaseError::DuplicatePublication(tool_name.clone()),
                "bad_request",
                api::error_code::DUPLICATE_TOOL_PUBLICATION,
            ),
            (
                ToolReleaseError::PublicationOwnerMismatch(tool_name.clone()),
                "bad_request",
                api::error_code::TOOL_PUBLICATION_OWNER_MISMATCH,
            ),
            (
                ToolReleaseError::PublicationHostSource(tool_name),
                "bad_request",
                api::error_code::TOOL_PUBLICATION_HOST_SOURCE_NOT_SUPPORTED,
            ),
        ];

        for (error, expected_status, expected_code) in cases {
            let (status, code) = status_and_code(error.into());
            assert_eq!(status, expected_status);
            assert_eq!(code, expected_code);
        }
    }

    #[test]
    fn environment_tool_grant_errors_distinguish_grants_from_releases() {
        use golem_common::model::environment_tool_grant::EnvironmentToolGrantId;

        let (status, code) = status_and_code(
            EnvironmentToolGrantError::EnvironmentToolGrantNotFound(EnvironmentToolGrantId::new())
                .into(),
        );
        assert_eq!(status, "not_found");
        assert_eq!(code, api::error_code::ENVIRONMENT_TOOL_GRANT_NOT_FOUND);

        let (status, code) =
            status_and_code(EnvironmentToolGrantError::ReferencedToolReleaseNotFound.into());
        assert_eq!(status, "not_found");
        assert_eq!(code, api::error_code::REFERENCED_TOOL_RELEASE_NOT_FOUND);
    }

    #[test]
    fn tool_middleware_release_errors_use_specific_codes() {
        use golem_common::model::tool_middleware::ToolMiddlewareName;
        use golem_common::model::tool_middleware_release::ToolMiddlewareReleaseId;

        let name = ToolMiddlewareName::try_from("audit-log").unwrap();
        let cases = [
            (
                ToolMiddlewareReleaseError::ToolMiddlewareReleaseNotFound(
                    ToolMiddlewareReleaseId::new(),
                ),
                "not_found",
                api::error_code::TOOL_MIDDLEWARE_RELEASE_NOT_FOUND,
            ),
            (
                ToolMiddlewareReleaseError::ReferencedToolMiddlewareReleaseNotFound,
                "not_found",
                api::error_code::REFERENCED_TOOL_MIDDLEWARE_RELEASE_NOT_FOUND,
            ),
            (
                ToolMiddlewareReleaseError::StrictFollowingGrantConflict,
                "conflict",
                api::error_code::TOOL_MIDDLEWARE_RELEASE_STRICT_FOLLOWING_GRANT_CONFLICT,
            ),
            (
                ToolMiddlewareReleaseError::ImmutableReleaseConflict,
                "conflict",
                api::error_code::TOOL_MIDDLEWARE_RELEASE_IMMUTABLE_CONFLICT,
            ),
            (
                ToolMiddlewareReleaseError::ToolMiddlewareReleaseNotPublished,
                "conflict",
                api::error_code::TOOL_MIDDLEWARE_RELEASE_LIFECYCLE_CONFLICT,
            ),
            (
                ToolMiddlewareReleaseError::PublicationToolNotFound(name.clone()),
                "bad_request",
                api::error_code::TOOL_MIDDLEWARE_PUBLICATION_MIDDLEWARE_NOT_FOUND,
            ),
            (
                ToolMiddlewareReleaseError::DuplicatePublication(name.clone()),
                "bad_request",
                api::error_code::DUPLICATE_TOOL_MIDDLEWARE_PUBLICATION,
            ),
            (
                ToolMiddlewareReleaseError::PublicationOwnerMismatch(name.clone()),
                "bad_request",
                api::error_code::TOOL_MIDDLEWARE_PUBLICATION_OWNER_MISMATCH,
            ),
            (
                ToolMiddlewareReleaseError::PublicationHostSource(name),
                "bad_request",
                api::error_code::TOOL_MIDDLEWARE_PUBLICATION_HOST_SOURCE_NOT_SUPPORTED,
            ),
            (
                ToolMiddlewareReleaseError::DePublishedReleaseRequiresExplicitRestore,
                "conflict",
                api::error_code::TOOL_MIDDLEWARE_RELEASE_LIFECYCLE_CONFLICT,
            ),
            (
                ToolMiddlewareReleaseError::ToolMiddlewareReleaseNotDePublished,
                "conflict",
                api::error_code::TOOL_MIDDLEWARE_RELEASE_LIFECYCLE_CONFLICT,
            ),
        ];

        for (error, expected_status, expected_code) in cases {
            let (status, code) = status_and_code(error.into());
            assert_eq!(status, expected_status);
            assert_eq!(code, expected_code);
        }
    }

    #[test]
    fn environment_tool_middleware_grant_errors_use_specific_codes() {
        use golem_common::model::environment_tool_middleware_grant::EnvironmentToolMiddlewareGrantId;

        let grant_id = EnvironmentToolMiddlewareGrantId::new();
        let cases = [
            (
                EnvironmentToolMiddlewareGrantError::EnvironmentToolMiddlewareGrantNotFound(
                    grant_id,
                ),
                "not_found",
                api::error_code::ENVIRONMENT_TOOL_MIDDLEWARE_GRANT_NOT_FOUND,
            ),
            (
                EnvironmentToolMiddlewareGrantError::GrantAlreadyExists,
                "conflict",
                api::error_code::ENVIRONMENT_TOOL_MIDDLEWARE_GRANT_ALREADY_EXISTS,
            ),
            (
                EnvironmentToolMiddlewareGrantError::GrantNotDeleted(grant_id),
                "conflict",
                api::error_code::ENVIRONMENT_TOOL_MIDDLEWARE_GRANT_CONFLICT,
            ),
            (
                EnvironmentToolMiddlewareGrantError::ProtectedToolGrant(grant_id),
                "forbidden",
                api::error_code::ENVIRONMENT_TOOL_MIDDLEWARE_GRANT_PROTECTED,
            ),
        ];

        for (error, expected_status, expected_code) in cases {
            let (status, code) = status_and_code(error.into());
            assert_eq!(status, expected_status);
            assert_eq!(code, expected_code);
        }

        let (status, code) = status_and_code(
            EnvironmentToolMiddlewareGrantError::ReferencedToolMiddlewareReleaseNotFound.into(),
        );
        assert_eq!(status, "not_found");
        assert_eq!(
            code,
            api::error_code::REFERENCED_TOOL_MIDDLEWARE_RELEASE_NOT_FOUND
        );
    }

    #[test]
    fn deployment_tool_not_found_keeps_tool_not_found_code() {
        use golem_common::model::tool::ToolName;

        let (status, code) = status_and_code(
            DeploymentError::ToolNotFound(ToolName::try_from("echo").unwrap()).into(),
        );
        assert_eq!(status, "not_found");
        assert_eq!(code, api::error_code::TOOL_NOT_FOUND);
    }

    #[test]
    fn deployment_tool_middleware_not_found_keeps_tool_not_found_code() {
        use golem_common::model::tool_middleware::ToolMiddlewareName;

        let error = DeploymentError::ToolMiddlewareNotFound(
            ToolMiddlewareName::try_from("audit-log").unwrap(),
        );
        assert_eq!(
            error.to_safe_string(),
            "Tool middleware audit-log not found"
        );
        let (status, code) = status_and_code(error.into());
        assert_eq!(status, "not_found");
        assert_eq!(code, api::error_code::TOOL_NOT_FOUND);
    }

    #[test]
    fn mcp_import_errors_distinguish_upstream_projection_and_internal_failures() {
        use golem_mcp_import::transport::TransportError;

        for (error, expected_code) in [
            (
                McpImportResolverError::Timeout,
                api::error_code::MCP_IMPORT_UPSTREAM_UNAVAILABLE,
            ),
            (
                McpOAuthError::Transport(TransportError::Unreachable).into(),
                api::error_code::MCP_IMPORT_UPSTREAM_UNAVAILABLE,
            ),
            (
                McpOAuthError::Transport(TransportError::Network).into(),
                api::error_code::MCP_IMPORT_UPSTREAM_UNAVAILABLE,
            ),
            (
                McpOAuthError::Transport(TransportError::AuthorizationRequired(401)).into(),
                api::error_code::MCP_IMPORT_UPSTREAM_REJECTED,
            ),
            (
                McpImportResolverError::Projection("listing exceeds limit".into()),
                api::error_code::MCP_IMPORT_PROJECTION_FAILED,
            ),
            (
                McpOAuthError::InternalError(anyhow::anyhow!("private-token")).into(),
                api::error_code::INTERNAL_UNKNOWN,
            ),
        ] {
            let api_error = ApiError::from(error);
            assert_eq!(
                api_error.is_expected(),
                expected_code != api::error_code::INTERNAL_UNKNOWN
            );
            match &api_error {
                ApiError::InternalError(body) => {
                    assert_eq!(body.code, expected_code);
                    assert!(!body.error.contains("private-token"));
                }
                other => panic!("expected server-side error, got {other:?}"),
            }
        }
    }

    #[test]
    fn failed_oauth_server_of_a_secret_is_not_a_registry_failure() {
        use golem_mcp_import::transport::TransportError;

        let failed = ApiError::from(OAuthSecretError::Transport(TransportError::Unreachable));
        assert!(failed.is_expected());
        let internal = ApiError::from(OAuthSecretError::InternalError(anyhow::anyhow!("private")));
        assert!(!internal.is_expected());
        match ApiError::from(OAuthSecretError::Transport(TransportError::Denied)) {
            ApiError::BadRequest(body) => {
                assert_eq!(body.code, api::error_code::AGENT_SECRET_INVALID_OAUTH)
            }
            other => panic!("expected a bad request, got {other:?}"),
        }
    }

    #[test]
    fn deployment_tool_release_immutable_conflict_uses_specific_code() {
        let api_error = ApiError::from(DeploymentWriteError::ToolReleaseImmutableConflict);

        match api_error {
            ApiError::Conflict(body) => {
                assert_eq!(
                    body.0.code,
                    api::error_code::TOOL_RELEASE_IMMUTABLE_CONFLICT
                );
            }
            other => panic!("Expected Conflict, got: {other:?}"),
        }
    }

    #[test]
    fn deployment_tool_release_de_published_conflict_uses_specific_code() {
        let api_error = ApiError::from(DeploymentWriteError::ToolReleaseDePublishedConflict);

        match api_error {
            ApiError::Conflict(body) => {
                assert_eq!(
                    body.0.code,
                    api::error_code::TOOL_RELEASE_LIFECYCLE_CONFLICT
                );
                assert!(body.0.error.contains("de-published"));
            }
            other => panic!("Expected Conflict, got: {other:?}"),
        }
    }

    #[test]
    fn deployment_tool_middleware_release_conflicts_use_specific_codes() {
        let cases = [
            (
                DeploymentWriteError::ToolMiddlewareReleaseImmutableConflict,
                api::error_code::TOOL_MIDDLEWARE_RELEASE_IMMUTABLE_CONFLICT,
            ),
            (
                DeploymentWriteError::ToolMiddlewareReleaseDePublishedConflict,
                api::error_code::TOOL_MIDDLEWARE_RELEASE_LIFECYCLE_CONFLICT,
            ),
        ];

        for (error, expected_code) in cases {
            let (status, code) = status_and_code(error.into());
            assert_eq!(status, "conflict");
            assert_eq!(code, expected_code);
        }
    }

    fn status_code_and_messages(api_error: ApiError) -> (&'static str, String, Vec<String>) {
        match api_error {
            ApiError::BadRequest(body) => ("bad_request", body.0.code, body.0.errors),
            ApiError::Forbidden(body) => ("forbidden", body.0.code, vec![body.0.error]),
            ApiError::NotFound(body) => ("not_found", body.0.code, vec![body.0.error]),
            ApiError::Conflict(body) => ("conflict", body.0.code, vec![body.0.error]),
            other => panic!("Expected client error, got: {other:?}"),
        }
    }

    fn deploy_tool_publication_client_errors() -> Vec<ToolReleaseError> {
        use golem_common::model::tool::ToolName;
        let name = ToolName::try_from("report-v2").unwrap();
        vec![
            ToolReleaseError::PublicationToolNotFound(name.clone()),
            ToolReleaseError::DuplicatePublication(name.clone()),
            ToolReleaseError::PublicationOwnerMismatch(name.clone()),
            ToolReleaseError::PublicationHostSource(name),
            ToolReleaseError::ImmutableReleaseConflict,
            ToolReleaseError::StrictFollowingGrantConflict,
            ToolReleaseError::DePublishedReleaseRequiresExplicitRestore,
            ToolReleaseError::Unauthorized(AuthorizationError::SystemOnlyActionNotAllowed(
                "publish".to_string(),
            )),
        ]
    }

    fn deploy_tool_middleware_publication_client_errors() -> Vec<ToolMiddlewareReleaseError> {
        use golem_common::model::tool_middleware::ToolMiddlewareName;
        let name = ToolMiddlewareName::try_from("audit-log").unwrap();
        vec![
            ToolMiddlewareReleaseError::PublicationToolNotFound(name.clone()),
            ToolMiddlewareReleaseError::DuplicatePublication(name.clone()),
            ToolMiddlewareReleaseError::PublicationOwnerMismatch(name.clone()),
            ToolMiddlewareReleaseError::PublicationHostSource(name),
            ToolMiddlewareReleaseError::ImmutableReleaseConflict,
            ToolMiddlewareReleaseError::StrictFollowingGrantConflict,
            ToolMiddlewareReleaseError::DePublishedReleaseRequiresExplicitRestore,
            ToolMiddlewareReleaseError::Unauthorized(
                AuthorizationError::SystemOnlyActionNotAllowed("publish".to_string()),
            ),
        ]
    }

    #[test]
    fn deployment_tool_publication_errors_keep_the_release_status_code_and_message() {
        use golem_common::model::tool::ToolName;

        for (a, b) in deploy_tool_publication_client_errors()
            .into_iter()
            .zip(deploy_tool_publication_client_errors())
        {
            assert_eq!(
                status_code_and_messages(DeploymentWriteError::from(a).into()),
                status_code_and_messages(b.into())
            );
        }

        let name = ToolName::try_from("report-v2").unwrap();
        assert_eq!(
            status_code_and_messages(
                DeploymentWriteError::from(ToolReleaseError::PublicationToolNotFound(name)).into()
            ),
            (
                "bad_request",
                api::error_code::TOOL_PUBLICATION_TOOL_NOT_FOUND.to_string(),
                vec![
                    "Tool report-v2 selected for publication is not implemented by this deployment"
                        .to_string()
                ]
            )
        );
    }

    #[test]
    fn deployment_tool_middleware_publication_errors_keep_the_release_status_code_and_message() {
        for (a, b) in deploy_tool_middleware_publication_client_errors()
            .into_iter()
            .zip(deploy_tool_middleware_publication_client_errors())
        {
            assert_eq!(
                status_code_and_messages(DeploymentWriteError::from(a).into()),
                status_code_and_messages(b.into())
            );
        }
    }

    #[test]
    fn strict_following_grant_conflicts_have_their_own_code_and_message() {
        assert_eq!(
            status_code_and_messages(
                DeploymentWriteError::from(ToolReleaseError::StrictFollowingGrantConflict).into()
            ),
            (
                "conflict",
                api::error_code::TOOL_RELEASE_STRICT_FOLLOWING_GRANT_CONFLICT.to_string(),
                vec![
                    "Tool release coordinate is followed by a grant in a version-checked environment; use a new version"
                        .to_string()
                ]
            )
        );
        assert_eq!(
            status_code_and_messages(
                DeploymentWriteError::from(ToolReleaseError::ImmutableReleaseConflict).into()
            ),
            (
                "conflict",
                api::error_code::TOOL_RELEASE_IMMUTABLE_CONFLICT.to_string(),
                vec![
                    "Tool release coordinate already exists with different immutable metadata"
                        .to_string()
                ]
            )
        );
        assert_eq!(
            status_code_and_messages(
                DeploymentWriteError::from(ToolMiddlewareReleaseError::StrictFollowingGrantConflict)
                    .into()
            ),
            (
                "conflict",
                api::error_code::TOOL_MIDDLEWARE_RELEASE_STRICT_FOLLOWING_GRANT_CONFLICT
                    .to_string(),
                vec![
                    "ToolMiddleware release coordinate is followed by a grant in a version-checked environment; use a new version"
                        .to_string()
                ]
            )
        );
        assert_eq!(
            status_code_and_messages(
                DeploymentWriteError::from(ToolMiddlewareReleaseError::ImmutableReleaseConflict)
                    .into()
            ),
            (
                "conflict",
                api::error_code::TOOL_MIDDLEWARE_RELEASE_IMMUTABLE_CONFLICT.to_string(),
                vec![
                    "ToolMiddleware release coordinate already exists with different immutable metadata"
                        .to_string()
                ]
            )
        );
    }

    #[test]
    fn deployment_publication_internal_errors_stay_internal() {
        let errors: Vec<DeploymentWriteError> = vec![
            ToolReleaseError::InternalError(anyhow::anyhow!("tool release storage failure")).into(),
            ToolMiddlewareReleaseError::InternalError(anyhow::anyhow!(
                "tool middleware release storage failure"
            ))
            .into(),
        ];
        for error in errors {
            assert_eq!(error.to_safe_string(), "Internal error");
            match ApiError::from(error) {
                ApiError::InternalError(body) => {
                    assert_eq!(body.0.code, api::error_code::INTERNAL_UNKNOWN);
                    assert_eq!(body.0.error, "Internal error");
                    let cause = body.0.cause.expect("the cause stays for the log");
                    assert!(format!("{cause:?}").contains("storage failure"));
                }
                other => panic!("Expected InternalError, got: {other:?}"),
            }
        }
    }

    #[test]
    fn tool_middleware_validation_publication_errors_are_bad_requests() {
        use golem_common::model::tool_middleware::ToolMiddlewareName;

        let name = ToolMiddlewareName::try_from("audit-log").unwrap();
        let (status, code) = status_and_code(
            EnvironmentToolMiddlewareValidationError::Publication(
                ToolMiddlewareReleaseError::PublicationToolNotFound(name),
            )
            .into(),
        );
        assert_eq!(status, "bad_request");
        assert_eq!(
            code,
            api::error_code::TOOL_MIDDLEWARE_PUBLICATION_MIDDLEWARE_NOT_FOUND
        );
    }

    /// A 1.6 permission target whose text holds the owner's account.
    fn target_of_another_account() -> Box<golem_common::model::card::PermissionTarget> {
        use golem_common::model::account::AccountEmail;
        use golem_common::model::card::owner::AgentOwnerPattern;
        use golem_common::model::card::{
            AgentResourcePattern, AgentVerb, ClassPermissionTarget, PermissionTarget,
        };

        Box::new(PermissionTarget::Agent(ClassPermissionTarget {
            owner: AgentOwnerPattern::AccountAgents {
                account: AccountEmail::new("owner@example.com"),
            },
            verb: Some(AgentVerb::Invoke),
            resource: AgentResourcePattern::Any,
        }))
    }

    #[test]
    fn a_denied_permission_is_a_403_that_shows_no_target() {
        use golem_service_base::model::auth::denial::FORBIDDEN_MESSAGE;

        for error in [
            ApiError::from(AuthorizationError::PermissionNotAllowed(
                target_of_another_account(),
            )),
            ApiError::from(DeploymentError::Unauthorized(
                AuthorizationError::PermissionNotAllowed(target_of_another_account()),
            )),
        ] {
            match error {
                ApiError::Forbidden(body) => {
                    assert_eq!(body.0.code, api::error_code::AUTH_FORBIDDEN);
                    assert_eq!(body.0.error, FORBIDDEN_MESSAGE);
                }
                other => panic!("expected 403, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_denied_permission_gets_the_bytes_of_the_registry_renderers_403() {
        use golem_common::model::card::CardAlgebraError;
        use golem_service_base::model::auth::denial::{DenialRenderer, FORBIDDEN_MESSAGE};

        fn body(error: ApiError) -> serde_json::Value {
            match error {
                ApiError::Forbidden(body) => serde_json::to_value(&body.0).unwrap(),
                other => panic!("expected 403, got {other:?}"),
            }
        }

        let rendered = body(RegistryDenials.forbidden(None));
        assert_eq!(
            rendered,
            serde_json::json!({"code": api::error_code::AUTH_FORBIDDEN, "error": FORBIDDEN_MESSAGE})
        );
        for error in [
            AuthorizationError::PermissionNotAllowed(target_of_another_account()),
            AuthorizationError::PermissionEvaluationFailed {
                target: target_of_another_account(),
                error: CardAlgebraError::InvalidOwnerPath("owner@example.com/app".to_string()),
            },
        ] {
            assert_eq!(body(ApiError::from(error)), rendered);
        }
    }

    #[test]
    fn the_registry_renderer_names_a_grant_only_when_the_authorizer_gives_one() {
        use golem_common::model::authority::{Denial, GrantText};
        use golem_service_base::model::auth::denial::{DenialRenderer, FORBIDDEN_MESSAGE};

        for (missing_grant, expected) in [
            (None, None),
            (
                Some(GrantText("tool(E/grep) : invoke".to_string())),
                Some("tool(E/grep) : invoke"),
            ),
        ] {
            match RegistryDenials.render(&Denial::Forbidden { missing_grant }, &[]) {
                ApiError::Forbidden(body) => {
                    assert_eq!(body.0.code, api::error_code::AUTH_FORBIDDEN);
                    assert_eq!(body.0.error, FORBIDDEN_MESSAGE);
                    assert_eq!(body.0.missing_grant.as_deref(), expected);
                }
                other => panic!("expected 403, got {other:?}"),
            }
        }
    }

    #[test]
    fn every_designated_kind_answers_the_registry_with_its_own_not_found() {
        use golem_common::model::authority::{Denial, DesignatedKind};
        use golem_service_base::model::auth::denial::{DenialRenderer, UnknownId};

        for kind in [
            DesignatedKind::Agent,
            DesignatedKind::Invocation,
            DesignatedKind::Task,
            DesignatedKind::Stream,
            DesignatedKind::Promise,
            DesignatedKind::Webhook,
            DesignatedKind::Artifact,
        ] {
            let id = UnknownId::new(kind, "id-7");
            match RegistryDenials.render(&Denial::LooksUnknown { kind }, std::slice::from_ref(&id))
            {
                ApiError::NotFound(body) => {
                    assert_eq!(body.0.code, id.code(), "{kind:?}");
                    assert_eq!(body.0.error, id.message(), "{kind:?}");
                }
                other => panic!("{kind:?}: expected 404, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_self_target_refusal_is_the_registrys_bad_request() {
        use golem_common::model::authority::Denial;
        use golem_service_base::model::auth::denial::{DenialRenderer, SELF_TARGET_MESSAGE};

        fn body(error: ApiError) -> serde_json::Value {
            match error {
                ApiError::BadRequest(body) => serde_json::to_value(&body.0).unwrap(),
                other => panic!("expected 400, got {other:?}"),
            }
        }

        let rendered = body(RegistryDenials.render(&Denial::SelfTarget, &[]));
        assert_eq!(
            rendered,
            serde_json::json!({"errors": [SELF_TARGET_MESSAGE], "code": "SELF_TARGET"})
        );
        assert_eq!(
            body(ApiError::from(AuthorizationError::SelfTarget)),
            rendered
        );
    }

    #[test]
    fn an_unknown_tool_stays_not_found() {
        let tool_name = golem_common::model::tool::ToolName::try_from("grep").unwrap();
        let (status, code) = status_and_code(DeploymentError::ToolNotFound(tool_name).into());
        assert_eq!(status, "not_found");
        assert_eq!(code, api::error_code::TOOL_NOT_FOUND);
    }
}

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

use crate::repo::model::card::CardRepoError;
use crate::services::account_usage::error::{AccountUsageError, LimitExceededError};
use crate::services::auth::AuthError;
use crate::services::card::CardError;
use crate::services::component::ComponentError;
use crate::services::component_resolver::ComponentResolverError;
use crate::services::deployment::{DeployedMcpError, DeployedRoutesError, DeploymentError};
use crate::services::environment::EnvironmentError;
use crate::services::environment_state::EnvironmentStateError;
use crate::services::mcp_import::McpImportResolverError;
use crate::services::mcp_oauth::McpOAuthError;
use crate::services::resource_definition::ResourceDefinitionError;
use golem_common::base_model::api;
use golem_common::metrics::api::ApiErrorDetails;
use golem_common::model::error::{ErrorBody, ErrorsBody};
use golem_common::{IntoAnyhow, SafeDisplay};
use golem_service_base::model::auth::AuthorizationError;

#[derive(Debug)]
pub enum GrpcApiError {
    BadRequest(ErrorsBody),
    Unauthorized(ErrorBody),
    LimitExceeded(ErrorBody),
    NotFound(ErrorBody),
    AlreadyExists(ErrorBody),
    InternalError(ErrorBody),
    CouldNotAuthenticate(ErrorBody),
}

impl ApiErrorDetails for GrpcApiError {
    fn trace_error_kind(&self) -> &'static str {
        match &self {
            Self::BadRequest(_) => "BadRequest",
            Self::NotFound(_) => "NotFound",
            Self::Unauthorized(_) => "Unauthorized",
            Self::InternalError(_) => "InternalError",
            Self::AlreadyExists(_) => "AlreadyExists",
            Self::CouldNotAuthenticate(_) => "CouldNotAuthenticate",
            Self::LimitExceeded(_) => "LimitExceeded",
        }
    }

    fn is_expected(&self) -> bool {
        match &self {
            Self::BadRequest(_) => true,
            Self::NotFound(_) => true,
            Self::Unauthorized(_) => true,
            Self::InternalError(_) => false,
            Self::AlreadyExists(_) => true,
            Self::CouldNotAuthenticate(_) => true,
            Self::LimitExceeded(_) => true,
        }
    }

    fn take_cause(&mut self) -> Option<anyhow::Error> {
        match self {
            Self::BadRequest(inner) => inner.cause.take(),
            Self::NotFound(inner) => inner.cause.take(),
            Self::Unauthorized(inner) => inner.cause.take(),
            Self::InternalError(inner) => inner.cause.take(),
            Self::AlreadyExists(inner) => inner.cause.take(),
            Self::CouldNotAuthenticate(inner) => inner.cause.take(),
            Self::LimitExceeded(inner) => inner.cause.take(),
        }
    }
}

impl From<String> for GrpcApiError {
    fn from(value: String) -> Self {
        Self::InternalError(ErrorBody {
            error: value,
            code: api::error_code::INTERNAL_UNKNOWN.to_string(),
            cause: None,
        })
    }
}

impl From<&'static str> for GrpcApiError {
    fn from(value: &'static str) -> Self {
        Self::from(value.to_string())
    }
}

impl From<AuthorizationError> for GrpcApiError {
    /// The worker service relays this text in its own REST answers, so it is the safe text: it
    /// names no permission target, whose text holds the owner's account.
    fn from(value: AuthorizationError) -> Self {
        Self::Unauthorized(ErrorBody {
            error: value.to_safe_string(),
            code: api::error_code::AUTH_UNAUTHORIZED.to_string(),
            cause: None,
        })
    }
}

impl From<LimitExceededError> for GrpcApiError {
    fn from(value: LimitExceededError) -> Self {
        Self::LimitExceeded(ErrorBody {
            error: value.to_string(),
            code: api::error_code::LIMIT_EXCEEDED.to_string(),
            cause: None,
        })
    }
}

impl From<CardRepoError> for GrpcApiError {
    fn from(value: CardRepoError) -> Self {
        Self::InternalError(ErrorBody {
            error: value.to_string(),
            code: api::error_code::INTERNAL_UNKNOWN.to_string(),
            cause: Some(value.into_anyhow()),
        })
    }
}

impl From<CardError> for GrpcApiError {
    fn from(value: CardError) -> Self {
        let error = value.to_string();
        match value {
            CardError::CardNotFound(_) => Self::NotFound(ErrorBody {
                error,
                code: api::error_code::CARD_NOT_FOUND.to_string(),
                cause: None,
            }),
            CardError::CannotRevokeSystemCard
            | CardError::CannotRevokePermissionShareCard
            | CardError::CannotRevokeEnvironmentDefaultCard
            | CardError::CardOwnerNotFound(_)
            | CardError::Unauthorized(_) => Self::Unauthorized(ErrorBody {
                error,
                code: api::error_code::AUTH_FORBIDDEN.to_string(),
                cause: None,
            }),
            CardError::RuntimeCardConflict(_) => Self::AlreadyExists(ErrorBody {
                error,
                code: api::error_code::CONCURRENT_UPDATE.to_string(),
                cause: None,
            }),
            CardError::RuntimeCardRevoked(_) => Self::AlreadyExists(ErrorBody {
                error,
                code: api::error_code::RUNTIME_CARD_REVOKED.to_string(),
                cause: None,
            }),
            CardError::RuntimeCardCannotBeSystemCard => Self::BadRequest(ErrorsBody {
                errors: vec![error],
                code: api::error_code::INVALID_RUNTIME_CARD.to_string(),
                cause: None,
            }),
            CardError::ConcurrentModification => Self::InternalError(ErrorBody {
                error,
                code: api::error_code::CONCURRENT_UPDATE.to_string(),
                cause: None,
            }),
            CardError::AccountNotFound(_) => Self::NotFound(ErrorBody {
                error,
                code: api::error_code::ACCOUNT_NOT_FOUND.to_string(),
                cause: None,
            }),
            other @ CardError::InternalError(_) => Self::InternalError(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(other.into_anyhow()),
            }),
        }
    }
}

impl From<AuthError> for GrpcApiError {
    fn from(value: AuthError) -> Self {
        let error: String = value.to_string();
        match value {
            AuthError::CouldNotAuthenticate => Self::CouldNotAuthenticate(ErrorBody {
                error,
                code: api::error_code::AUTH_UNAUTHORIZED.to_string(),
                cause: None,
            }),
            _ => Self::InternalError(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            }),
        }
    }
}

impl From<AccountUsageError> for GrpcApiError {
    fn from(value: AccountUsageError) -> Self {
        let error: String = value.to_string();
        match value {
            AccountUsageError::AccountNotfound(_) => Self::NotFound(ErrorBody {
                error,
                code: api::error_code::ACCOUNT_NOT_FOUND.to_string(),
                cause: None,
            }),
            AccountUsageError::Unauthorized(inner) => inner.into(),
            AccountUsageError::LimitExceeded(inner) => inner.into(),
            _ => Self::InternalError(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            }),
        }
    }
}

impl From<McpOAuthError> for GrpcApiError {
    fn from(value: McpOAuthError) -> Self {
        std::sync::Arc::new(value).into()
    }
}

impl From<std::sync::Arc<McpOAuthError>> for GrpcApiError {
    fn from(value: std::sync::Arc<McpOAuthError>) -> Self {
        let error = value.to_safe_string();
        match value.as_ref() {
            McpOAuthError::ImportNotFound | McpOAuthError::SchemeNotFound => {
                Self::NotFound(ErrorBody {
                    error,
                    code: api::error_code::DEPLOYMENT_NOT_FOUND.to_string(),
                    cause: None,
                })
            }
            McpOAuthError::Unauthorized(_)
            | McpOAuthError::AccountUsage(AccountUsageError::Unauthorized(_)) => {
                Self::Unauthorized(ErrorBody {
                    error,
                    code: api::error_code::AUTH_UNAUTHORIZED.to_string(),
                    cause: None,
                })
            }
            McpOAuthError::OwnerMismatch
            | McpOAuthError::Transport(golem_mcp_import::transport::TransportError::Denied) => {
                Self::Unauthorized(ErrorBody {
                    error,
                    code: api::error_code::AUTH_FORBIDDEN.to_string(),
                    cause: None,
                })
            }
            McpOAuthError::AccountUsage(AccountUsageError::AccountNotfound(_)) => {
                Self::NotFound(ErrorBody {
                    error,
                    code: api::error_code::ACCOUNT_NOT_FOUND.to_string(),
                    cause: None,
                })
            }
            McpOAuthError::AccountUsage(AccountUsageError::LimitExceeded(_)) => {
                Self::LimitExceeded(ErrorBody {
                    error,
                    code: api::error_code::LIMIT_EXCEEDED.to_string(),
                    cause: None,
                })
            }
            McpOAuthError::NotOAuth
            | McpOAuthError::ContextChanged
            | McpOAuthError::AuthorizationRequired(_)
            | McpOAuthError::RefreshUnresolved(_)
            | McpOAuthError::InvalidCallback
            | McpOAuthError::ConsentDenied => Self::BadRequest(ErrorsBody {
                errors: vec![error],
                code: api::error_code::VALIDATION_ERROR.to_string(),
                cause: None,
            }),
            McpOAuthError::Transport(transport)
                if !matches!(
                    transport,
                    golem_mcp_import::transport::TransportError::Network
                        | golem_mcp_import::transport::TransportError::Timeout
                ) && !matches!(transport, golem_mcp_import::transport::TransportError::HttpStatus(status) if *status == 429 || *status >= 500) =>
            {
                Self::BadRequest(ErrorsBody {
                    errors: vec![error],
                    code: api::error_code::VALIDATION_ERROR.to_string(),
                    cause: None,
                })
            }
            _ => Self::InternalError(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(anyhow::Error::new(value)),
            }),
        }
    }
}

impl From<McpImportResolverError> for GrpcApiError {
    fn from(value: McpImportResolverError) -> Self {
        match value {
            McpImportResolverError::OAuth(error) => error.into(),
            McpImportResolverError::SourceUnavailable { error, .. } => (*error).into(),
            McpImportResolverError::Projection(error) => Self::BadRequest(ErrorsBody {
                errors: vec![error],
                code: api::error_code::VALIDATION_ERROR.to_string(),
                cause: None,
            }),
            other => Self::InternalError(ErrorBody {
                error: other.to_string(),
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: None,
            }),
        }
    }
}

impl From<ComponentError> for GrpcApiError {
    fn from(value: ComponentError) -> Self {
        let error: String = value.to_string();
        match value {
            ComponentError::Unauthorized(inner) => inner.into(),
            ComponentError::LimitExceeded(inner) => inner.into(),

            ComponentError::ParentEnvironmentNotFound(_) => Self::NotFound(ErrorBody {
                error,
                code: api::error_code::ENVIRONMENT_NOT_FOUND.to_string(),
                cause: None,
            }),
            ComponentError::AgentTypeForNameNotFound(_) => Self::NotFound(ErrorBody {
                error,
                code: api::error_code::AGENT_TYPE_NOT_FOUND.to_string(),
                cause: None,
            }),
            ComponentError::DeploymentRevisionNotFound(_) => Self::NotFound(ErrorBody {
                error,
                code: api::error_code::DEPLOYMENT_NOT_FOUND.to_string(),
                cause: None,
            }),
            ComponentError::ComponentNotFound(_) => Self::NotFound(ErrorBody {
                error,
                code: api::error_code::COMPONENT_NOT_FOUND.to_string(),
                cause: None,
            }),
            ComponentError::ComponentByNameNotFound(_) => Self::NotFound(ErrorBody {
                error,
                code: api::error_code::COMPONENT_NOT_FOUND.to_string(),
                cause: None,
            }),

            _ => Self::InternalError(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            }),
        }
    }
}

impl From<ComponentResolverError> for GrpcApiError {
    fn from(value: ComponentResolverError) -> Self {
        let error: String = value.to_string();
        match value {
            ComponentResolverError::InvalidComponentReference { .. } => {
                Self::BadRequest(ErrorsBody {
                    errors: vec![error],
                    code: api::error_code::INVALID_COMPONENT_REFERENCE.to_string(),
                    cause: None,
                })
            }
            ComponentResolverError::ComponentNotFound => Self::NotFound(ErrorBody {
                error,
                code: api::error_code::COMPONENT_NOT_FOUND.to_string(),
                cause: None,
            }),
            _ => Self::InternalError(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            }),
        }
    }
}

impl From<DeploymentError> for GrpcApiError {
    fn from(value: DeploymentError) -> Self {
        let error: String = value.to_string();
        match value {
            DeploymentError::ParentEnvironmentNotFound(_) => Self::NotFound(ErrorBody {
                error,
                code: api::error_code::ENVIRONMENT_NOT_FOUND.to_string(),
                cause: None,
            }),
            DeploymentError::DeploymentNotFound(_) => Self::NotFound(ErrorBody {
                error,
                code: api::error_code::DEPLOYMENT_NOT_FOUND.to_string(),
                cause: None,
            }),
            DeploymentError::AgentTypeNotFound(_) => Self::NotFound(ErrorBody {
                error,
                code: api::error_code::AGENT_TYPE_NOT_FOUND.to_string(),
                cause: None,
            }),
            DeploymentError::ToolNotFound(_) | DeploymentError::ToolMiddlewareNotFound(_) => {
                Self::NotFound(ErrorBody {
                    error,
                    code: api::error_code::TOOL_NOT_FOUND.to_string(),
                    cause: None,
                })
            }

            DeploymentError::Unauthorized(inner) => inner.into(),

            DeploymentError::InternalError(_) => Self::InternalError(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            }),
        }
    }
}

impl From<DeployedRoutesError> for GrpcApiError {
    fn from(value: DeployedRoutesError) -> Self {
        let error: String = value.to_string();
        match value {
            DeployedRoutesError::NoActiveRoutesForDomain(_) => Self::NotFound(ErrorBody {
                error,
                code: api::error_code::DEPLOYMENT_NOT_FOUND.to_string(),
                cause: None,
            }),
            DeployedRoutesError::DeploymentRevisionNotFound(_) => Self::NotFound(ErrorBody {
                error,
                code: api::error_code::DEPLOYMENT_NOT_FOUND.to_string(),
                cause: None,
            }),
            DeployedRoutesError::InternalError(_) => Self::InternalError(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            }),
        }
    }
}

impl From<DeployedMcpError> for GrpcApiError {
    fn from(value: DeployedMcpError) -> Self {
        let error: String = value.to_string();

        match value {
            DeployedMcpError::NoActiveMcpForDomain(_) => Self::NotFound(ErrorBody {
                error,
                code: api::error_code::DEPLOYMENT_NOT_FOUND.to_string(),
                cause: None,
            }),
            DeployedMcpError::InternalError(_) => Self::InternalError(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            }),
        }
    }
}

impl From<EnvironmentError> for GrpcApiError {
    fn from(value: EnvironmentError) -> Self {
        let error: String = value.to_string();
        match value {
            EnvironmentError::EnvironmentNotFound(_) => Self::NotFound(ErrorBody {
                error,
                code: api::error_code::ENVIRONMENT_NOT_FOUND.to_string(),
                cause: None,
            }),
            EnvironmentError::EnvironmentByNameNotFound(_) => Self::NotFound(ErrorBody {
                error,
                code: api::error_code::ENVIRONMENT_NOT_FOUND.to_string(),
                cause: None,
            }),
            EnvironmentError::ParentApplicationNotFound(_) => Self::NotFound(ErrorBody {
                error,
                code: api::error_code::APPLICATION_NOT_FOUND.to_string(),
                cause: None,
            }),

            EnvironmentError::Unauthorized(inner) => inner.into(),

            EnvironmentError::LimitExceeded(inner) => inner.into(),

            EnvironmentError::InternalError(_) => Self::InternalError(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            }),
            EnvironmentError::EnvironmentWithNameAlreadyExists => Self::AlreadyExists(ErrorBody {
                error,
                code: api::error_code::ENVIRONMENT_ALREADY_EXISTS.to_string(),
                cause: None,
            }),
            EnvironmentError::MutableToolGrantsInVersionCheckedEnvironment => {
                Self::BadRequest(ErrorsBody {
                    errors: vec![error],
                    code: api::error_code::ENVIRONMENT_TOOL_GRANT_CONFLICT.to_string(),
                    cause: None,
                })
            }
            EnvironmentError::ConcurrentModification => Self::AlreadyExists(ErrorBody {
                error,
                code: api::error_code::CONCURRENT_UPDATE.to_string(),
                cause: None,
            }),
            EnvironmentError::EnvironmentNotDeleted(_) => Self::AlreadyExists(ErrorBody {
                error,
                code: api::error_code::ENVIRONMENT_NOT_DELETED.to_string(),
                cause: None,
            }),
            EnvironmentError::RestoreDeadlinePassed(_) => Self::AlreadyExists(ErrorBody {
                error,
                code: api::error_code::ENVIRONMENT_RESTORE_DEADLINE_PASSED.to_string(),
                cause: None,
            }),
            EnvironmentError::ApplicationOfEnvironmentDeleted(_) => {
                Self::AlreadyExists(ErrorBody {
                    error,
                    code: api::error_code::ENVIRONMENT_APPLICATION_DELETED.to_string(),
                    cause: None,
                })
            }
            EnvironmentError::AccountOfEnvironmentDeleted(_) => Self::AlreadyExists(ErrorBody {
                error,
                code: api::error_code::ENVIRONMENT_ACCOUNT_DELETED.to_string(),
                cause: None,
            }),
        }
    }
}

impl From<EnvironmentStateError> for GrpcApiError {
    fn from(value: EnvironmentStateError) -> Self {
        let error: String = value.to_string();
        match value {
            EnvironmentStateError::InternalError(_) => Self::InternalError(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            }),
        }
    }
}

impl From<ResourceDefinitionError> for GrpcApiError {
    fn from(value: ResourceDefinitionError) -> Self {
        let error: String = value.to_string();
        match value {
            ResourceDefinitionError::ResourceDefinitionByNameNotFound(_) => {
                Self::NotFound(ErrorBody {
                    error,
                    code: api::error_code::RESOURCE_DEFINITION_NOT_FOUND.to_string(),
                    cause: None,
                })
            }
            ResourceDefinitionError::ResourceDefinitionNotFound(_) => Self::NotFound(ErrorBody {
                error,
                code: api::error_code::RESOURCE_DEFINITION_NOT_FOUND.to_string(),
                cause: None,
            }),
            ResourceDefinitionError::ParentEnvironmentNotFound(_) => Self::NotFound(ErrorBody {
                error,
                code: api::error_code::ENVIRONMENT_NOT_FOUND.to_string(),
                cause: None,
            }),

            ResourceDefinitionError::LimitTypeCannotBeChanged => Self::BadRequest(ErrorsBody {
                errors: vec![error],
                code: api::error_code::RESOURCE_LIMIT_TYPE_IMMUTABLE.to_string(),
                cause: None,
            }),

            ResourceDefinitionError::ResourceDefinitionForNameAlreadyExists(_) => {
                Self::AlreadyExists(ErrorBody {
                    error,
                    code: api::error_code::RESOURCE_DEFINITION_ALREADY_EXISTS.to_string(),
                    cause: None,
                })
            }

            ResourceDefinitionError::Unauthorized(inner) => inner.into(),

            ResourceDefinitionError::InternalError(_) => Self::InternalError(ErrorBody {
                error,
                code: api::error_code::INTERNAL_UNKNOWN.to_string(),
                cause: Some(value.into_anyhow()),
            }),
            ResourceDefinitionError::ConcurrentUpdate => Self::AlreadyExists(ErrorBody {
                error,
                code: api::error_code::CONCURRENT_UPDATE.to_string(),
                cause: None,
            }),
        }
    }
}

impl From<GrpcApiError>
    for golem_api_grpc::proto::golem::registry::v1::registry_service_error::Error
{
    fn from(value: GrpcApiError) -> Self {
        match value {
            GrpcApiError::AlreadyExists(error) => Self::AlreadyExists(error.into()),
            GrpcApiError::BadRequest(error) => Self::BadRequest(error.into()),
            GrpcApiError::CouldNotAuthenticate(error) => Self::CouldNotAuthenticate(error.into()),
            GrpcApiError::InternalError(error) => Self::InternalError(error.into()),
            GrpcApiError::LimitExceeded(error) => Self::LimitExceeded(error.into()),
            GrpcApiError::NotFound(error) => Self::NotFound(error.into()),
            GrpcApiError::Unauthorized(error) => Self::Unauthorized(error.into()),
        }
    }
}

impl From<GrpcApiError> for golem_api_grpc::proto::golem::registry::v1::RegistryServiceError {
    fn from(value: GrpcApiError) -> Self {
        Self {
            error: Some(value.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::security_scheme::SecuritySchemeName;
    use golem_mcp_import::transport::TransportError;
    use golem_service_base::clients::registry::RegistryServiceError;
    use test_r::test;

    fn through_wire(error: McpOAuthError) -> RegistryServiceError {
        let wire: golem_api_grpc::proto::golem::registry::v1::RegistryServiceError =
            GrpcApiError::from(error).into();
        wire.into()
    }

    #[test]
    fn mcp_errors_preserve_quota_terminal_and_transient_categories_without_secrets() {
        assert!(matches!(
            through_wire(McpOAuthError::AccountUsage(
                AccountUsageError::LimitExceeded(LimitExceededError {
                    limit_name: "monthly-http".into(),
                    limit_value: 0,
                    current_value: 1,
                })
            )),
            RegistryServiceError::LimitExceeded(_)
        ));
        for error in [
            McpOAuthError::AuthorizationRequired(SecuritySchemeName("provider".into())),
            McpOAuthError::RefreshUnresolved(SecuritySchemeName("provider".into())),
            McpOAuthError::ContextChanged,
            TransportError::OAuthGrantRejected.into(),
            TransportError::Configuration("unsupported protocol".into()).into(),
            TransportError::HttpStatus(404).into(),
            TransportError::Protocol("invalid token response".into()).into(),
        ] {
            assert!(matches!(
                through_wire(error),
                RegistryServiceError::BadRequest(_)
            ));
        }
        for error in [
            TransportError::Network,
            TransportError::Timeout,
            TransportError::HttpStatus(503),
            TransportError::HttpStatus(429),
        ] {
            assert!(matches!(
                through_wire(error.into()),
                RegistryServiceError::InternalServerError(_)
            ));
        }
        let internal = through_wire(McpOAuthError::InternalError(anyhow::anyhow!(
            "private-secret"
        )));
        assert!(!internal.to_string().contains("private-secret"));
    }

    /// The worker service relays this text in its own REST answers, so it holds no permission
    /// target: a 1.6 target holds the owner's account.
    #[test]
    fn a_denied_permission_reaches_the_worker_service_without_its_target() {
        use golem_common::model::account::AccountEmail;
        use golem_common::model::card::owner::AgentOwnerPattern;
        use golem_common::model::card::{
            AgentResourcePattern, AgentVerb, ClassPermissionTarget, PermissionTarget,
        };

        let denied = AuthorizationError::PermissionNotAllowed(Box::new(PermissionTarget::Agent(
            ClassPermissionTarget {
                owner: AgentOwnerPattern::AccountAgents {
                    account: AccountEmail::new("owner@example.com"),
                },
                verb: Some(AgentVerb::Invoke),
                resource: AgentResourcePattern::Any,
            },
        )));
        let wire: golem_api_grpc::proto::golem::registry::v1::RegistryServiceError =
            GrpcApiError::from(denied).into();
        let received = RegistryServiceError::from(wire);
        assert!(
            matches!(received, RegistryServiceError::Unauthorized(_)),
            "{received:?}"
        );
        assert!(
            !received.to_string().contains("owner@example.com"),
            "{received}"
        );
    }
}

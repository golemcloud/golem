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

use super::environment::{EnvironmentError, EnvironmentService};
use crate::repo::model::shared_config::{SharedConfigCreationRecord, SharedConfigRepoError};
use crate::repo::shared_config::SharedConfigRepo;
use crate::services::decision::{Decisions, environment_target};
use golem_common::model::agent_config::SharedConfigId;
use golem_common::model::authority::{CatalogOperation, Operation, Resource};
use golem_common::model::card::owner::EnvironmentOwnerPattern;
use golem_common::model::card::{
    ClassPermissionTarget, EnvironmentSharedConfigKeyPathPattern,
    EnvironmentSharedConfigKeySegmentPattern, EnvironmentSharedConfigResourcePattern,
    EnvironmentSharedConfigVerb, PermissionTarget,
};
use golem_common::model::environment::{Environment, EnvironmentId};
use golem_common::model::shared_config::{
    SharedConfig, SharedConfigCreation, SharedConfigPath, stored_value_schema,
};
use golem_common::schema::agent::reachable_defs;
use golem_common::schema::config::{
    ConfigFieldKind, ConfigFieldSchema, ConfigOrigin, ConfigSchema, valid_catalog_name,
};
use golem_common::schema::validation::{validate_graph, validate_value};
use golem_common::schema::{ExternalSchemaValue, SchemaGraph, SchemaValue};
use golem_common::{SafeDisplay, error_forwarding};
use golem_service_base::model::auth::{AuthCtx, AuthorizationError};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum SharedConfigError {
    #[error("Invalid shared config path {path}: each segment must match [A-Za-z_-][A-Za-z0-9_-]*")]
    InvalidPath { path: SharedConfigPath },
    #[error("Invalid shared config type: {0}")]
    InvalidSchema(String),
    #[error("Shared config value does not match type: {0}")]
    ValueDoesNotMatchSchema(String),
    #[error("A secret or a shared config value already exists for path {path} in environment")]
    PathAlreadyExists { path: SharedConfigPath },
    #[error("Environment {0} not found")]
    ParentEnvironmentNotFound(EnvironmentId),
    #[error("Shared config {0} not found")]
    SharedConfigNotFound(SharedConfigId),
    #[error("Shared config for path {path} not found in environment {environment_id}")]
    SharedConfigByPathNotFound {
        environment_id: EnvironmentId,
        path: SharedConfigPath,
    },
    #[error(transparent)]
    Unauthorized(#[from] AuthorizationError),
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

impl SafeDisplay for SharedConfigError {
    fn to_safe_string(&self) -> String {
        match self {
            Self::InvalidPath { .. } => self.to_string(),
            Self::InvalidSchema(_) => self.to_string(),
            Self::ValueDoesNotMatchSchema(_) => self.to_string(),
            Self::PathAlreadyExists { .. } => self.to_string(),
            Self::ParentEnvironmentNotFound(_) => self.to_string(),
            Self::SharedConfigNotFound(_) => self.to_string(),
            Self::SharedConfigByPathNotFound { .. } => self.to_string(),
            Self::Unauthorized(inner) => inner.to_safe_string(),
            Self::InternalError(_) => "Internal error".to_string(),
        }
    }
}

error_forwarding!(SharedConfigError, EnvironmentError, SharedConfigRepoError);

/// The decision's operation for today's check of `verb` on a shared config value.
pub(crate) fn shared_config_operation(verb: EnvironmentSharedConfigVerb) -> CatalogOperation {
    match verb {
        EnvironmentSharedConfigVerb::View => CatalogOperation::ViewSharedConfig,
        EnvironmentSharedConfigVerb::Create => CatalogOperation::CreateSharedConfig,
        EnvironmentSharedConfigVerb::Update => CatalogOperation::UpdateSharedConfig,
        EnvironmentSharedConfigVerb::Delete => CatalogOperation::DeleteSharedConfig,
    }
}

/// Today's card check of `verb` on the shared config value at `path`.
pub(crate) fn shared_config_check(
    owner: EnvironmentOwnerPattern,
    path: &SharedConfigPath,
    verb: EnvironmentSharedConfigVerb,
) -> PermissionTarget {
    PermissionTarget::EnvironmentSharedConfig(ClassPermissionTarget {
        verb: Some(verb),
        owner,
        resource: EnvironmentSharedConfigResourcePattern::Key(
            EnvironmentSharedConfigKeyPathPattern {
                segments: path
                    .0
                    .iter()
                    .cloned()
                    .map(EnvironmentSharedConfigKeySegmentPattern::Literal)
                    .collect(),
            },
        ),
    })
}

pub struct SharedConfigService {
    shared_config_repo: Arc<dyn SharedConfigRepo>,
    environment_service: Arc<EnvironmentService>,
    decisions: Decisions,
}

impl SharedConfigService {
    pub fn new(
        shared_config_repo: Arc<dyn SharedConfigRepo>,
        environment_service: Arc<EnvironmentService>,
        decisions: Decisions,
    ) -> Self {
        Self {
            shared_config_repo,
            environment_service,
            decisions,
        }
    }

    /// Decides `verb` on the shared config value at `path`, from today's card check.
    async fn authorize(
        &self,
        auth: &AuthCtx,
        environment: &Environment,
        path: &SharedConfigPath,
        verb: EnvironmentSharedConfigVerb,
    ) -> Result<(), AuthorizationError> {
        let owner = EnvironmentOwnerPattern::Environment {
            account: environment.owner_account_email.clone(),
            application: environment.application_name.clone(),
            environment: environment.name.clone(),
        };
        self.decisions
            .decide(
                auth,
                Operation::single(
                    shared_config_operation(verb),
                    Resource::Path(path.0.join("/")),
                    environment_target(
                        environment.owner_account_id,
                        environment.application_id,
                        environment.id,
                    ),
                ),
                shared_config_check(owner, path, verb),
            )
            .await
            .map(|_| ())
    }

    pub async fn create(
        &self,
        environment_id: EnvironmentId,
        data: SharedConfigCreation,
        auth: &AuthCtx,
    ) -> Result<SharedConfig, SharedConfigError> {
        let environment = self
            .environment_service
            .get(environment_id, false, auth)
            .await
            .map_err(|err| match err {
                EnvironmentError::EnvironmentNotFound(_) => {
                    SharedConfigError::ParentEnvironmentNotFound(environment_id)
                }
                other => other.into(),
            })?;
        let SharedConfigCreation {
            path,
            schema,
            value,
        } = data;

        self.authorize(
            auth,
            &environment,
            &path,
            EnvironmentSharedConfigVerb::Create,
        )
        .await?;

        if path.0.is_empty() || !path.0.iter().all(|segment| valid_catalog_name(segment)) {
            return Err(SharedConfigError::InvalidPath { path });
        }
        let schema = validate_shared_config_schema(schema)?;
        let value = value.map(ExternalSchemaValue::into_inner);
        if let Some(value) = &value {
            validate_shared_config_value(&schema, value)?;
        }

        self.shared_config_repo
            .create(SharedConfigCreationRecord::new(
                SharedConfigId::new(),
                environment_id,
                path.clone(),
                schema,
                value,
                auth.actor_account_id(),
            ))
            .await
            .map_err(|err| match err {
                SharedConfigRepoError::SharedConfigViolatesUniqueness => {
                    SharedConfigError::PathAlreadyExists { path }
                }
                other => other.into(),
            })?
            .try_into()
            .map_err(Into::into)
    }

    pub async fn get(
        &self,
        shared_config_id: SharedConfigId,
        auth: &AuthCtx,
    ) -> Result<SharedConfig, SharedConfigError> {
        let not_found = || SharedConfigError::SharedConfigNotFound(shared_config_id);

        let shared_config: SharedConfig = self
            .shared_config_repo
            .get_by_id(shared_config_id.0)
            .await?
            .ok_or_else(not_found)?
            .try_into()?;
        let environment = self
            .environment_service
            .get_unchecked(shared_config.environment_id)
            .await
            .map_err(|err| match err {
                EnvironmentError::EnvironmentNotFound(_) => not_found(),
                other => other.into(),
            })?;

        self.authorize(
            auth,
            &environment,
            &shared_config.path,
            EnvironmentSharedConfigVerb::View,
        )
        .await
        .map_err(|error| error.hide_denial(not_found))?;

        Ok(shared_config)
    }

    pub async fn get_in_environment(
        &self,
        environment_id: EnvironmentId,
        path: SharedConfigPath,
        auth: &AuthCtx,
    ) -> Result<SharedConfig, SharedConfigError> {
        let environment = self
            .environment_service
            .get_unchecked(environment_id)
            .await
            .map_err(|err| match err {
                EnvironmentError::EnvironmentNotFound(_) => {
                    SharedConfigError::ParentEnvironmentNotFound(environment_id)
                }
                other => other.into(),
            })?;
        let not_found = || SharedConfigError::SharedConfigByPathNotFound {
            environment_id,
            path: path.clone(),
        };

        self.authorize(auth, &environment, &path, EnvironmentSharedConfigVerb::View)
            .await
            .map_err(|error| error.hide_denial(not_found))?;

        self.shared_config_repo
            .get_for_environment_and_path(environment_id.0, path.0.clone())
            .await?
            .ok_or_else(not_found)?
            .try_into()
            .map_err(Into::into)
    }
}

/// Checks that `schema` is a type that a shared config value can have, and drops the definitions
/// that it does not use.
fn validate_shared_config_schema(schema: SchemaGraph) -> Result<SchemaGraph, SharedConfigError> {
    validate_graph(&schema).map_err(|errors| {
        SharedConfigError::InvalidSchema(
            errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", "),
        )
    })?;
    let schema = SchemaGraph {
        defs: reachable_defs(&schema, &schema.root),
        root: schema.root,
    };

    ConfigSchema {
        graph: schema.clone(),
        descriptors: Default::default(),
        fields: vec![ConfigFieldSchema {
            path: vec!["value".to_string()],
            kind: ConfigFieldKind::Shared,
            value_type: schema.root.clone(),
            default: None,
        }],
    }
    .validate(&ConfigOrigin {
        file: "<shared-config>".into(),
        path: vec![],
        layer: "api".to_string(),
        package: None,
    })
    .map_err(|error| SharedConfigError::InvalidSchema(error.message))?;

    Ok(schema)
}

/// Checks `value` against the stored form of `schema`.
fn validate_shared_config_value(
    schema: &SchemaGraph,
    value: &SchemaValue,
) -> Result<(), SharedConfigError> {
    let stored = stored_value_schema(schema);

    validate_value(&stored, &stored.root, value).map_err(|errors| {
        SharedConfigError::ValueDoesNotMatchSchema(
            errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", "),
        )
    })
}

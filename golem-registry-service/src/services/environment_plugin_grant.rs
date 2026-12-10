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
use super::plugin_registration::{PluginRegistrationError, PluginRegistrationService};
use crate::repo::environment_plugin_grant::EnvironmentPluginGrantRepo;
use crate::repo::model::environment_plugin_grant::{
    EnvironmentPluginGrantAuthWithDetailsRecord, EnvironmentPluginGrantRecord,
    EnvironmentPluginGrantRepoError,
};
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::application::ApplicationName;
use golem_common::model::card::owner::EnvironmentOwnerPattern;
use golem_common::model::card::{
    ClassPermissionTarget, EnvironmentPluginGrantName, EnvironmentPluginGrantResourcePattern,
    EnvironmentPluginGrantVerb, PermissionTarget,
};
use golem_common::model::environment::{Environment, EnvironmentId, EnvironmentName};
use golem_common::model::environment_plugin_grant::{
    EnvironmentPluginGrant, EnvironmentPluginGrantCreation, EnvironmentPluginGrantId,
    EnvironmentPluginGrantWithDetails,
};
use golem_common::model::plugin_registration::PluginRegistrationId;
use golem_common::{SafeDisplay, error_forwarding};
use golem_service_base::model::auth::{AuthCtx, AuthorizationError};
use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum EnvironmentPluginGrantError {
    #[error("Referenced plugin {0} not found")]
    ReferencedPluginNotFound(PluginRegistrationId),
    #[error("Parent environment {0} not found")]
    ParentEnvironmentNotFound(EnvironmentId),
    #[error("Environment plugin grant {0} not found")]
    EnvironmentPluginGrantNotFound(EnvironmentPluginGrantId),
    #[error("Grant for this plugin already exists in this environment")]
    GrantForPluginAlreadyExists,
    #[error("Cannot delete built-in plugin grant {0}")]
    CannotDeleteBuiltinPluginGrant(EnvironmentPluginGrantId),
    #[error(transparent)]
    Unauthorized(#[from] AuthorizationError),
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

impl SafeDisplay for EnvironmentPluginGrantError {
    fn to_safe_string(&self) -> String {
        match self {
            Self::EnvironmentPluginGrantNotFound(_) => self.to_string(),
            Self::GrantForPluginAlreadyExists => self.to_string(),
            Self::CannotDeleteBuiltinPluginGrant(_) => self.to_string(),
            Self::ReferencedPluginNotFound(_) => self.to_string(),
            Self::ParentEnvironmentNotFound(_) => self.to_string(),
            Self::Unauthorized(inner) => inner.to_safe_string(),
            Self::InternalError(_) => "Internal error".to_string(),
        }
    }
}

error_forwarding!(
    EnvironmentPluginGrantError,
    EnvironmentPluginGrantRepoError,
    EnvironmentError,
    PluginRegistrationError
);

pub struct EnvironmentPluginGrantService {
    environment_plugin_grant_repo: Arc<dyn EnvironmentPluginGrantRepo>,
    environment_service: Arc<EnvironmentService>,
    plugin_registration_service: Arc<PluginRegistrationService>,
    builtin_plugin_owner_account_id: AccountId,
}

impl EnvironmentPluginGrantService {
    pub fn new(
        environment_plugin_grant_repo: Arc<dyn EnvironmentPluginGrantRepo>,
        environment_service: Arc<EnvironmentService>,
        plugin_registration_service: Arc<PluginRegistrationService>,
        builtin_plugin_owner_account_id: AccountId,
    ) -> Self {
        Self {
            environment_plugin_grant_repo,
            environment_service,
            plugin_registration_service,
            builtin_plugin_owner_account_id,
        }
    }

    pub async fn create(
        &self,
        environment_id: EnvironmentId,
        data: EnvironmentPluginGrantCreation,
        auth: &AuthCtx,
    ) -> Result<EnvironmentPluginGrant, EnvironmentPluginGrantError> {
        let environment = self
            .environment_service
            .get(environment_id, false, auth)
            .await
            .map_err(|err| match err {
                EnvironmentError::EnvironmentNotFound(environment_id) => {
                    EnvironmentPluginGrantError::ParentEnvironmentNotFound(environment_id)
                }
                other => other.into(),
            })?;

        let plugin = self
            .plugin_registration_service
            .get_plugin(data.plugin_registration_id, auth)
            .await
            .map_err(|err| match err {
                PluginRegistrationError::PluginRegistrationNotFound(plugin_registration_id) => {
                    EnvironmentPluginGrantError::ReferencedPluginNotFound(plugin_registration_id)
                }
                other => other.into(),
            })?;

        authorize_environment_plugin_grant_permission(
            auth,
            &environment,
            EnvironmentPluginGrantVerb::Create,
            EnvironmentPluginGrantResourcePattern::Name(EnvironmentPluginGrantName(plugin.name)),
        )?;

        let record = EnvironmentPluginGrantRecord::creation(
            environment_id,
            data.plugin_registration_id,
            auth.actor_account_id(),
        );

        let created: EnvironmentPluginGrant = self
            .environment_plugin_grant_repo
            .create(record)
            .await
            .map_err(|err| match err {
                EnvironmentPluginGrantRepoError::PluginGrantViolatesUniqueness => {
                    EnvironmentPluginGrantError::GrantForPluginAlreadyExists
                }
                other => other.into(),
            })?
            .into();

        Ok(created)
    }

    pub async fn delete(
        &self,
        environment_plugin_grant_id: EnvironmentPluginGrantId,
        auth: &AuthCtx,
    ) -> Result<(), EnvironmentPluginGrantError> {
        let (grant, owner) = self
            .get_by_id_with_environment(environment_plugin_grant_id, auth)
            .await?;

        authorize_environment_plugin_grant_permission_for_owner(
            auth,
            owner,
            EnvironmentPluginGrantVerb::Delete,
            EnvironmentPluginGrantResourcePattern::Name(EnvironmentPluginGrantName(
                grant.plugin.name,
            )),
        )?;

        if grant.plugin_account.id == self.builtin_plugin_owner_account_id {
            return Err(EnvironmentPluginGrantError::CannotDeleteBuiltinPluginGrant(
                environment_plugin_grant_id,
            ));
        }

        self.environment_plugin_grant_repo
            .delete(environment_plugin_grant_id.0, auth.actor_account_id().0)
            .await?;

        Ok(())
    }

    pub async fn list_in_environment(
        &self,
        environment_id: EnvironmentId,
        auth: &AuthCtx,
    ) -> Result<Vec<EnvironmentPluginGrantWithDetails>, EnvironmentPluginGrantError> {
        // Optimally this is fetched together with the grant data instead of up front
        // see EnvironmentService::list_in_application for a better pattern
        let environment = self
            .environment_service
            .get(environment_id, false, auth)
            .await
            .map_err(|err| match err {
                EnvironmentError::EnvironmentNotFound(environment_id) => {
                    EnvironmentPluginGrantError::ParentEnvironmentNotFound(environment_id)
                }
                other => other.into(),
            })?;

        let grants: Vec<EnvironmentPluginGrantWithDetails> = self
            .environment_plugin_grant_repo
            .list_by_environment(environment_id.0)
            .await?
            .into_iter()
            .map(|r| r.try_into())
            .collect::<Result<Vec<_>, _>>()?;

        Ok(grants
            .into_iter()
            .filter(|grant| {
                authorize_environment_plugin_grant_permission(
                    auth,
                    &environment,
                    EnvironmentPluginGrantVerb::View,
                    EnvironmentPluginGrantResourcePattern::Name(EnvironmentPluginGrantName(
                        grant.plugin.name.clone(),
                    )),
                )
                .is_ok()
            })
            .collect())
    }

    pub async fn get_by_id(
        &self,
        environment_plugin_grant_id: EnvironmentPluginGrantId,
        auth: &AuthCtx,
    ) -> Result<EnvironmentPluginGrantWithDetails, EnvironmentPluginGrantError> {
        Ok(self
            .get_by_id_with_environment(environment_plugin_grant_id, auth)
            .await?
            .0)
    }

    // will return not found for the plugin even if it exists if it's not in the right environment
    pub async fn get_active_by_id_for_environment(
        &self,
        environment_plugin_grant_id: EnvironmentPluginGrantId,
        environment: &Environment,
        auth: &AuthCtx,
    ) -> Result<EnvironmentPluginGrantWithDetails, EnvironmentPluginGrantError> {
        let grant: EnvironmentPluginGrantWithDetails = self
            .environment_plugin_grant_repo
            .get_by_id(environment_plugin_grant_id.0)
            .await?
            .ok_or(EnvironmentPluginGrantError::EnvironmentPluginGrantNotFound(
                environment_plugin_grant_id,
            ))?
            .grant
            .try_into()?;

        if grant.environment_id != environment.id {
            return Err(EnvironmentPluginGrantError::EnvironmentPluginGrantNotFound(
                environment_plugin_grant_id,
            ));
        };

        authorize_environment_plugin_grant_permission(
            auth,
            environment,
            EnvironmentPluginGrantVerb::View,
            EnvironmentPluginGrantResourcePattern::Name(EnvironmentPluginGrantName(
                grant.plugin.name.clone(),
            )),
        )
        .map_err(|_| {
            EnvironmentPluginGrantError::EnvironmentPluginGrantNotFound(environment_plugin_grant_id)
        })?;

        Ok(grant)
    }

    /// Resolves multiple plugin grants in a single DB query.
    /// Returns a map keyed by grant ID for O(1) lookup at the call site.
    pub async fn get_active_by_ids_for_environment(
        &self,
        grant_ids: impl IntoIterator<Item = EnvironmentPluginGrantId>,
        environment: &Environment,
        auth: &AuthCtx,
    ) -> Result<
        HashMap<EnvironmentPluginGrantId, EnvironmentPluginGrantWithDetails>,
        EnvironmentPluginGrantError,
    > {
        let ids: Vec<Uuid> = grant_ids.into_iter().map(|id| id.0).collect();

        if ids.is_empty() {
            return Ok(HashMap::new());
        }

        let records = self
            .environment_plugin_grant_repo
            .get_by_ids(environment.id.0, &ids)
            .await?;

        // Build result map, verifying each grant belongs to this environment
        let mut result = HashMap::with_capacity(records.len());
        for record in records {
            let grant: EnvironmentPluginGrantWithDetails = record.try_into()?;
            if grant.environment_id != environment.id {
                return Err(EnvironmentPluginGrantError::EnvironmentPluginGrantNotFound(
                    grant.id,
                ));
            }
            authorize_environment_plugin_grant_permission(
                auth,
                environment,
                EnvironmentPluginGrantVerb::View,
                EnvironmentPluginGrantResourcePattern::Name(EnvironmentPluginGrantName(
                    grant.plugin.name.clone(),
                )),
            )?;
            result.insert(grant.id, grant);
        }

        // Verify every requested ID was found
        for id in ids {
            let grant_id = EnvironmentPluginGrantId(id);
            if !result.contains_key(&grant_id) {
                return Err(EnvironmentPluginGrantError::EnvironmentPluginGrantNotFound(
                    grant_id,
                ));
            }
        }

        Ok(result)
    }

    async fn get_by_id_with_environment(
        &self,
        environment_plugin_grant_id: EnvironmentPluginGrantId,
        auth: &AuthCtx,
    ) -> Result<
        (EnvironmentPluginGrantWithDetails, EnvironmentOwnerPattern),
        EnvironmentPluginGrantError,
    > {
        let record = self
            .environment_plugin_grant_repo
            .get_by_id(environment_plugin_grant_id.0)
            .await?
            .ok_or(EnvironmentPluginGrantError::EnvironmentPluginGrantNotFound(
                environment_plugin_grant_id,
            ))?;

        let owner = environment_owner_from_plugin_grant(&record);
        let grant: EnvironmentPluginGrantWithDetails = record.grant.try_into()?;

        authorize_environment_plugin_grant_permission_for_owner(
            auth,
            owner.clone(),
            EnvironmentPluginGrantVerb::View,
            EnvironmentPluginGrantResourcePattern::Name(EnvironmentPluginGrantName(
                grant.plugin.name.clone(),
            )),
        )
        .map_err(|_| {
            EnvironmentPluginGrantError::EnvironmentPluginGrantNotFound(environment_plugin_grant_id)
        })?;

        Ok((grant, owner))
    }
}

fn authorize_environment_plugin_grant_permission(
    auth: &AuthCtx,
    environment: &Environment,
    verb: EnvironmentPluginGrantVerb,
    resource: EnvironmentPluginGrantResourcePattern,
) -> Result<(), AuthorizationError> {
    authorize_environment_plugin_grant_permission_for_owner(
        auth,
        EnvironmentOwnerPattern::Environment {
            account: environment.owner_account_email.clone(),
            application: environment.application_name.clone(),
            environment: environment.name.clone(),
        },
        verb,
        resource,
    )
}

fn authorize_environment_plugin_grant_permission_for_owner(
    auth: &AuthCtx,
    owner: EnvironmentOwnerPattern,
    verb: EnvironmentPluginGrantVerb,
    resource: EnvironmentPluginGrantResourcePattern,
) -> Result<(), AuthorizationError> {
    auth.authorize_permission(&PermissionTarget::EnvironmentPluginGrant(
        ClassPermissionTarget {
            verb: Some(verb),
            owner,
            resource,
        },
    ))
}

fn environment_owner_from_plugin_grant(
    grant: &EnvironmentPluginGrantAuthWithDetailsRecord,
) -> EnvironmentOwnerPattern {
    EnvironmentOwnerPattern::Environment {
        account: AccountEmail::new(grant.owner_account_email.clone()),
        application: ApplicationName(grant.application_name.clone()),
        environment: EnvironmentName(grant.environment_name.clone()),
    }
}

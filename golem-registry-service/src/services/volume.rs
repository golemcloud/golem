// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use super::environment::{EnvironmentError, EnvironmentService};
use crate::repo::volume::{VolumeRepo, VolumeRepoError};
use golem_common::base_model::volume::{
    INVALID_VOLUME_AUTH, Volume, VolumeConfig, VolumeConfigInput, VolumeCreation, VolumeId,
    VolumeRevision, VolumeUpdate,
};
use golem_common::model::card::owner::EnvironmentOwnerPattern;
use golem_common::model::card::{
    ClassPermissionTarget, EnvironmentVolumeName, EnvironmentVolumeResourcePattern,
    EnvironmentVolumeVerb, PermissionTarget,
};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::volume::VolumePath;
use golem_service_base::model::auth::{AuthCtx, AuthorizationError};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum VolumeError {
    #[error(
        "A volume name must be at most 255 ASCII bytes, start with a letter or underscore, and contain only letters, digits, hyphens or underscores"
    )]
    InvalidName,
    #[error("Bucket and region must not be empty")]
    InvalidConfig,
    #[error(
        "Supply an empty prefix or a valid directory path ending in '/' with at most 1024 bytes"
    )]
    InvalidPrefix,
    #[error("{INVALID_VOLUME_AUTH}")]
    InvalidAuth,
    #[error("Supply a valid HTTP or HTTPS endpoint without credentials, a query, or a fragment")]
    InvalidEndpoint,
    #[error("Volume not found")]
    NotFound,
    #[error(transparent)]
    Environment(#[from] EnvironmentError),
    #[error(transparent)]
    Unauthorized(#[from] AuthorizationError),
    #[error(transparent)]
    Repository(#[from] VolumeRepoError),
}

pub struct VolumeService {
    repo: Arc<dyn VolumeRepo>,
    environments: Arc<EnvironmentService>,
}

impl VolumeService {
    pub fn new(repo: Arc<dyn VolumeRepo>, environments: Arc<EnvironmentService>) -> Self {
        Self { repo, environments }
    }

    pub async fn create(
        &self,
        env: EnvironmentId,
        data: VolumeCreation,
        auth: &AuthCtx,
    ) -> Result<Volume, VolumeError> {
        let name = EnvironmentVolumeName::parse(&data.name).ok_or(VolumeError::InvalidName)?;
        let owner = self.environments.get_owner_unchecked(env).await?;
        authorize(auth, owner, name, EnvironmentVolumeVerb::Create)?;
        let config = validate_config(data.config)?;
        Ok(self
            .repo
            .create(env, &data.name, &config, auth.actor_account_id())
            .await?)
    }

    pub async fn get(
        &self,
        env: EnvironmentId,
        name: &str,
        auth: &AuthCtx,
    ) -> Result<Volume, VolumeError> {
        let owner = self.environments.get_owner_unchecked(env).await?;
        authorize(
            auth,
            owner,
            EnvironmentVolumeName(name.to_owned()),
            EnvironmentVolumeVerb::View,
        )
        .map_err(|_| VolumeError::NotFound)?;
        self.repo.get(env, name).await?.ok_or(VolumeError::NotFound)
    }

    pub async fn list(
        &self,
        env: EnvironmentId,
        auth: &AuthCtx,
    ) -> Result<Vec<Volume>, VolumeError> {
        let environment = self.environments.get(env, false, auth).await?;
        let owner = EnvironmentOwnerPattern::Environment {
            account: environment.owner_account_email,
            application: environment.application_name,
            environment: environment.name,
        };
        Ok(self
            .repo
            .list(env)
            .await?
            .into_iter()
            .filter(|volume| {
                authorize(
                    auth,
                    owner.clone(),
                    EnvironmentVolumeName(volume.name.clone()),
                    EnvironmentVolumeVerb::View,
                )
                .is_ok()
            })
            .collect())
    }

    pub async fn update(
        &self,
        id: VolumeId,
        data: VolumeUpdate,
        auth: &AuthCtx,
    ) -> Result<Volume, VolumeError> {
        let volume = self
            .authorize_write(id, EnvironmentVolumeVerb::Update, auth)
            .await?;
        if volume.revision != data.current_revision {
            return Err(VolumeRepoError::RevisionConflict.into());
        }
        let config = validate_config(data.config)?;
        Ok(self
            .repo
            .update(
                volume.environment_id,
                volume.id,
                data.current_revision,
                &config,
                auth.actor_account_id(),
            )
            .await?)
    }

    pub async fn delete(
        &self,
        id: VolumeId,
        revision: VolumeRevision,
        auth: &AuthCtx,
    ) -> Result<(), VolumeError> {
        let volume = self
            .authorize_write(id, EnvironmentVolumeVerb::Delete, auth)
            .await?;
        if volume.revision != revision {
            return Err(VolumeRepoError::RevisionConflict.into());
        }
        Ok(self
            .repo
            .delete(
                volume.environment_id,
                volume.id,
                revision,
                auth.actor_account_id(),
            )
            .await?)
    }

    async fn authorize_write(
        &self,
        id: VolumeId,
        verb: EnvironmentVolumeVerb,
        auth: &AuthCtx,
    ) -> Result<Volume, VolumeError> {
        let volume = self
            .repo
            .get_by_id(id)
            .await?
            .ok_or(VolumeError::NotFound)?;
        let owner = self
            .environments
            .get_owner_unchecked(volume.environment_id)
            .await
            .map_err(|error| match error {
                EnvironmentError::EnvironmentNotFound(_) => VolumeError::NotFound,
                other => other.into(),
            })?;
        let name = EnvironmentVolumeName(volume.name.clone());
        authorize(
            auth,
            owner.clone(),
            name.clone(),
            EnvironmentVolumeVerb::View,
        )
        .map_err(|_| VolumeError::NotFound)?;
        authorize(auth, owner, name, verb)?;
        Ok(volume)
    }
}

fn authorize(
    auth: &AuthCtx,
    owner: EnvironmentOwnerPattern,
    name: EnvironmentVolumeName,
    verb: EnvironmentVolumeVerb,
) -> Result<(), AuthorizationError> {
    auth.authorize_permission(&PermissionTarget::EnvironmentVolume(
        ClassPermissionTarget {
            verb: Some(verb),
            owner,
            resource: EnvironmentVolumeResourcePattern::Name(name),
        },
    ))
}

fn validate_config(config: VolumeConfigInput) -> Result<VolumeConfig, VolumeError> {
    if config.bucket.trim().is_empty() || config.region.trim().is_empty() {
        return Err(VolumeError::InvalidConfig);
    }
    if config.prefix.len() > 1024
        || (!config.prefix.is_empty()
            && config
                .prefix
                .strip_suffix('/')
                .is_none_or(|prefix| prefix.is_empty() || VolumePath::new(prefix).is_err()))
    {
        return Err(VolumeError::InvalidPrefix);
    }
    let segments = config.auth.segments();
    if segments.is_empty()
        || !segments.iter().all(|segment| {
            let mut bytes = segment.bytes();
            bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
                && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
    {
        return Err(VolumeError::InvalidAuth);
    }
    if let Some(endpoint) = &config.endpoint {
        if endpoint.contains('#') {
            return Err(VolumeError::InvalidEndpoint);
        }
        let uri: http::Uri = endpoint.parse().map_err(|_| VolumeError::InvalidEndpoint)?;
        let authority = uri.authority().ok_or(VolumeError::InvalidEndpoint)?;
        let host = authority.host();
        let suffix = &authority.as_str()[host.len()..];
        if !matches!(uri.scheme_str(), Some("http" | "https"))
            || matches!(host, "" | "[]")
            || authority.as_str().contains('@')
            || uri.query().is_some()
            || (!suffix.is_empty()
                && !suffix.strip_prefix(':').is_some_and(|port| {
                    port.bytes().all(|byte| byte.is_ascii_digit()) && port.parse::<u16>().is_ok()
                }))
        {
            return Err(VolumeError::InvalidEndpoint);
        }
    }
    Ok(VolumeConfig {
        kind: config.kind,
        endpoint: config.endpoint,
        bucket: config.bucket,
        prefix: config.prefix,
        region: config.region,
        auth: config.auth,
    })
}

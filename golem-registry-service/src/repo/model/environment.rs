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

use crate::repo::model::audit::{AuditFields, DeletableRevisionAuditFields};
use crate::repo::model::card::CardRepoError;
use crate::repo::model::hash::SqlBlake3Hash;
use anyhow::anyhow;
use golem_common::error_forwarding;
use golem_common::model::account::AccountSummary;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::application::ApplicationSummary;
use golem_common::model::application::{ApplicationId, ApplicationName};
use golem_common::model::card::CardId;
use golem_common::model::diff::DIFF_MODEL_VERSION;
use golem_common::model::diff::Hashable;
use golem_common::model::diff::{self};
use golem_common::model::environment::{
    Environment, EnvironmentCreation, EnvironmentCurrentDeploymentView, EnvironmentId,
    EnvironmentName, EnvironmentRevision, EnvironmentSummary, EnvironmentWithDetails,
};
use golem_service_base::repo::{RepoError, SqlDateTime};
use jiff::Timestamp;
use sqlx::FromRow;
use uuid::Uuid;

fn compatibility_mode_string(
    mode: golem_common::schema::tool::compatibility::ToolCompatibilityMode,
) -> String {
    match mode {
        golem_common::schema::tool::compatibility::ToolCompatibilityMode::StrictEquality => {
            "strict-equality"
        }
        golem_common::schema::tool::compatibility::ToolCompatibilityMode::StructuralSubtype => {
            "structural-subtype"
        }
        golem_common::schema::tool::compatibility::ToolCompatibilityMode::Nominal => "nominal",
    }
    .to_string()
}

#[derive(Debug, thiserror::Error)]
pub enum EnvironmentRepoError {
    #[error("Environment violates unique index")]
    EnvironmentViolatesUniqueness,
    #[error("versionCheck cannot be enabled while the environment has mutable tool grants")]
    MutableToolGrantsInVersionCheckedEnvironment,
    #[error("Concurrent modification")]
    ConcurrentModification,
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

error_forwarding!(EnvironmentRepoError, RepoError);

impl From<CardRepoError> for EnvironmentRepoError {
    fn from(value: CardRepoError) -> Self {
        match value {
            CardRepoError::CardTreeChangedDuringDelete | CardRepoError::ConcurrentModification => {
                Self::ConcurrentModification
            }
            other => Self::InternalError(other.into()),
        }
    }
}

#[derive(Debug, Clone, FromRow, PartialEq)]
pub struct EnvironmentExtRecord {
    pub environment_id: Uuid,
    pub name: String,
    pub application_id: Uuid,
    pub application_name: String,
    #[sqlx(flatten)]
    pub audit: AuditFields,
    pub current_revision_id: i64,

    pub owner_account_id: Uuid,
    pub owner_account_email: String,

    pub current_deployment_revision: Option<i64>,
    pub current_deployment_deployment_revision: Option<i64>,
    pub current_deployment_deployment_version: Option<String>,
    pub current_deployment_deployment_hash: Option<SqlBlake3Hash>,
}

#[derive(Debug, Clone, FromRow, PartialEq)]
pub struct EnvironmentScopedRecord {
    pub environment_id: Uuid,
    pub name: String,
    pub application_id: Uuid,
    #[sqlx(flatten)]
    pub audit: AuditFields,
    pub current_revision_id: i64,
    pub restore_deadline: Option<SqlDateTime>,

    pub current_deployment_revision: Option<i64>,
    pub current_deployment_deployment_revision: Option<i64>,
    pub current_deployment_deployment_version: Option<String>,
    pub current_deployment_deployment_hash: Option<SqlBlake3Hash>,
}

#[derive(Debug, Clone, FromRow, PartialEq)]
pub struct EnvironmentRevisionRecord {
    pub environment_id: Uuid,
    pub revision_id: i64,
    pub name: String,
    pub hash: SqlBlake3Hash, // NOTE: set by repo during insert
    #[sqlx(flatten)]
    pub audit: DeletableRevisionAuditFields,
    pub compatibility_check: bool,
    pub tool_compatibility_mode: String,
    pub version_check: bool,
    pub security_overrides: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EnvironmentDefaultCardRef {
    pub card_id: CardId,
    pub environment_id: EnvironmentId,
    pub account_email: AccountEmail,
    pub account_id: AccountId,
    pub application_name: ApplicationName,
    pub environment_name: EnvironmentName,
    pub created_at: Timestamp,
    pub expires_at: Option<Timestamp>,
    pub system_card: bool,
}

#[derive(Debug, Clone, FromRow, PartialEq)]
pub struct EnvironmentDefaultCardRefRow {
    pub card_id: Option<Uuid>,
    pub environment_id: Uuid,
    pub account_email: String,
    pub account_id: Uuid,
    pub application_name: String,
    pub environment_name: String,
    pub card_created_at: Option<SqlDateTime>,
    pub card_expires_at: Option<SqlDateTime>,
    pub card_system_card: Option<bool>,
}

impl TryFrom<EnvironmentDefaultCardRefRow> for EnvironmentDefaultCardRef {
    type Error = EnvironmentRepoError;

    fn try_from(value: EnvironmentDefaultCardRefRow) -> Result<Self, Self::Error> {
        let card_id = value.card_id.ok_or_else(|| {
            EnvironmentRepoError::InternalError(anyhow!(
                "Live environment {} has no environment default card id",
                value.environment_id
            ))
        })?;
        let created_at = value.card_created_at.ok_or_else(|| {
            EnvironmentRepoError::InternalError(anyhow!(
                "Environment default card {} is missing its card row",
                card_id
            ))
        })?;
        let system_card = value.card_system_card.ok_or_else(|| {
            EnvironmentRepoError::InternalError(anyhow!(
                "Environment default card {} is missing its card row",
                card_id
            ))
        })?;

        Ok(Self {
            card_id: CardId(card_id),
            environment_id: EnvironmentId(value.environment_id),
            account_email: AccountEmail::new(value.account_email),
            account_id: AccountId(value.account_id),
            application_name: ApplicationName(value.application_name),
            environment_name: EnvironmentName(value.environment_name),
            created_at: created_at.into(),
            expires_at: value.card_expires_at.map(Into::into),
            system_card,
        })
    }
}

impl EnvironmentRevisionRecord {
    pub fn creation(environment: EnvironmentCreation, actor: AccountId) -> Self {
        Self {
            environment_id: EnvironmentId::new().0,
            revision_id: EnvironmentRevision::INITIAL.into(),
            name: environment.name.0,
            hash: SqlBlake3Hash::empty(),
            compatibility_check: environment.compatibility_check,
            tool_compatibility_mode: compatibility_mode_string(environment.tool_compatibility_mode),
            version_check: environment.version_check,
            security_overrides: environment.security_overrides,
            audit: DeletableRevisionAuditFields::new(actor.0),
        }
    }

    pub fn from_model(environment: Environment, audit: DeletableRevisionAuditFields) -> Self {
        Self {
            environment_id: environment.id.0,
            revision_id: environment.revision.into(),
            name: environment.name.0,
            hash: SqlBlake3Hash::empty(),
            compatibility_check: environment.compatibility_check,
            tool_compatibility_mode: compatibility_mode_string(environment.tool_compatibility_mode),
            version_check: environment.version_check,
            security_overrides: environment.security_overrides,
            audit,
        }
    }

    pub fn to_diffable(&self) -> Result<diff::Environment, EnvironmentRepoError> {
        Ok(diff::Environment {
            compatibility_check: self.compatibility_check,
            tool_compatibility_mode: crate::repo::model::deployment::compatibility_mode(
                &self.tool_compatibility_mode,
            )
            .map_err(anyhow::Error::new)?,
            version_check: self.version_check,
            security_overrides: self.security_overrides,
        })
    }

    pub fn update_hash(&mut self) -> Result<(), EnvironmentRepoError> {
        self.hash = self
            .to_diffable()?
            .hash()
            .map_err(|err| EnvironmentRepoError::InternalError(anyhow!(err)))?
            .into_blake3()
            .into();
        Ok(())
    }

    pub fn with_updated_hash(mut self) -> Result<Self, EnvironmentRepoError> {
        self.update_hash()?;
        Ok(self)
    }
}

#[derive(Debug, Clone, FromRow, PartialEq)]
pub struct EnvironmentExtRevisionRecord {
    pub application_id: Uuid,
    pub application_name: String,
    pub restore_deadline: Option<SqlDateTime>,

    #[sqlx(flatten)]
    pub revision: EnvironmentRevisionRecord,

    pub owner_account_id: Uuid,
    pub owner_account_email: String,

    pub current_deployment_revision: Option<i64>,
    pub current_deployment_deployment_revision: Option<i64>,
    pub current_deployment_deployment_version: Option<String>,
    pub current_deployment_deployment_hash: Option<SqlBlake3Hash>,
}

/// An environment with the deleted state of its application and its account. A restore reads
/// it, because a restore must not hide a deleted parent.
#[derive(Debug, Clone, FromRow, PartialEq)]
pub struct EnvironmentRestoreTargetRecord {
    #[sqlx(flatten)]
    pub environment: EnvironmentExtRevisionRecord,
    pub environment_deleted_at: Option<SqlDateTime>,
    pub application_deleted: bool,
    pub account_deleted: bool,
}

#[derive(Debug, Clone, FromRow, PartialEq)]
pub struct EnvironmentScopedExtRevisionRecord {
    pub application_id: Uuid,
    pub restore_deadline: Option<SqlDateTime>,

    #[sqlx(flatten)]
    pub revision: EnvironmentRevisionRecord,

    pub current_deployment_revision: Option<i64>,
    pub current_deployment_deployment_revision: Option<i64>,
    pub current_deployment_deployment_version: Option<String>,
    pub current_deployment_deployment_hash: Option<SqlBlake3Hash>,
}

impl EnvironmentScopedExtRevisionRecord {
    pub fn try_into_model(
        self,
        application_name: ApplicationName,
        owner_account_id: AccountId,
        owner_account_email: AccountEmail,
    ) -> Result<Environment, EnvironmentRepoError> {
        EnvironmentExtRevisionRecord {
            application_id: self.application_id,
            application_name: application_name.0,
            restore_deadline: self.restore_deadline,
            revision: self.revision,
            owner_account_id: owner_account_id.0,
            owner_account_email: owner_account_email.into_inner(),
            current_deployment_revision: self.current_deployment_revision,
            current_deployment_deployment_revision: self.current_deployment_deployment_revision,
            current_deployment_deployment_version: self.current_deployment_deployment_version,
            current_deployment_deployment_hash: self.current_deployment_deployment_hash,
        }
        .try_into()
    }
}

impl TryFrom<EnvironmentExtRevisionRecord> for Environment {
    type Error = EnvironmentRepoError;
    fn try_from(value: EnvironmentExtRevisionRecord) -> Result<Self, Self::Error> {
        Ok(Self {
            id: EnvironmentId(value.revision.environment_id),
            revision: value.revision.revision_id.try_into()?,
            application_id: ApplicationId(value.application_id),
            application_name: ApplicationName(value.application_name),
            name: EnvironmentName(value.revision.name),
            diff_model_version: DIFF_MODEL_VERSION,
            compatibility_check: value.revision.compatibility_check,
            tool_compatibility_mode: crate::repo::model::deployment::compatibility_mode(
                &value.revision.tool_compatibility_mode,
            )
            .map_err(anyhow::Error::new)?,
            version_check: value.revision.version_check,
            security_overrides: value.revision.security_overrides,
            deleted: value.revision.audit.deleted,
            restore_deadline: value.restore_deadline.map(Into::into),

            owner_account_id: AccountId(value.owner_account_id),
            owner_account_email: AccountEmail::new(value.owner_account_email),

            current_deployment: match (
                value.current_deployment_revision,
                value.current_deployment_deployment_revision,
                value.current_deployment_deployment_version,
                value.current_deployment_deployment_hash,
            ) {
                (
                    Some(revision),
                    Some(deployment_revision),
                    Some(deployment_version),
                    Some(deployment_hash),
                ) => Some(EnvironmentCurrentDeploymentView {
                    revision: revision.try_into()?,
                    deployment_revision: deployment_revision.try_into()?,
                    deployment_version: deployment_version.into(),
                    deployment_hash: deployment_hash.into_blake3_hash().into(),
                }),
                _ => None,
            },
        })
    }
}

// Special record for listing all environments visible to a particular account.
// Includes necessary detials from higher up the hierarchy.
#[derive(Debug, Clone, FromRow, PartialEq)]
pub struct EnvironmentWithDetailsRecord {
    pub environment_id: Uuid,
    pub environment_revision_id: i64,
    pub environment_name: String,
    pub environment_compatibility_check: bool,
    pub environment_tool_compatibility_mode: String,
    pub environment_version_check: bool,
    pub environment_security_overrides: bool,
    pub environment_deleted: bool,
    pub environment_restore_deadline: Option<SqlDateTime>,

    pub current_deployment_revision: Option<i64>,
    pub current_deployment_deployment_revision: Option<i64>,
    pub current_deployment_deployment_version: Option<String>,
    pub current_deployment_deployment_hash: Option<SqlBlake3Hash>,

    pub application_id: Uuid,
    pub application_name: String,

    pub account_id: Uuid,
    pub account_name: String,
    pub account_email: String,
}

impl TryFrom<EnvironmentWithDetailsRecord> for EnvironmentWithDetails {
    type Error = EnvironmentRepoError;
    fn try_from(value: EnvironmentWithDetailsRecord) -> Result<Self, Self::Error> {
        Ok(EnvironmentWithDetails {
            environment: EnvironmentSummary {
                id: EnvironmentId(value.environment_id),
                revision: value.environment_revision_id.try_into()?,
                name: EnvironmentName(value.environment_name),
                diff_model_version: DIFF_MODEL_VERSION,
                compatibility_check: value.environment_compatibility_check,
                tool_compatibility_mode: crate::repo::model::deployment::compatibility_mode(
                    &value.environment_tool_compatibility_mode,
                )
                .map_err(anyhow::Error::new)?,
                version_check: value.environment_version_check,
                security_overrides: value.environment_security_overrides,
                deleted: value.environment_deleted,
                restore_deadline: value.environment_restore_deadline.map(Into::into),
                current_deployment: match (
                    value.current_deployment_revision,
                    value.current_deployment_deployment_revision,
                    value.current_deployment_deployment_version,
                    value.current_deployment_deployment_hash,
                ) {
                    (
                        Some(revision),
                        Some(deployment_revision),
                        Some(deployment_version),
                        Some(deployment_hash),
                    ) => Some(EnvironmentCurrentDeploymentView {
                        revision: revision.try_into()?,
                        deployment_revision: deployment_revision.try_into()?,
                        deployment_version: deployment_version.into(),
                        deployment_hash: deployment_hash.into_blake3_hash().into(),
                    }),
                    _ => None,
                },
            },
            application: ApplicationSummary {
                id: ApplicationId(value.application_id),
                name: ApplicationName(value.application_name),
            },
            account: AccountSummary {
                id: AccountId(value.account_id),
                name: value.account_name,
                email: AccountEmail::new(value.account_email),
            },
        })
    }
}

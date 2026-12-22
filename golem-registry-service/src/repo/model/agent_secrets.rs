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

use super::managed_values::{ManagedValueOwnerColumns, ManagedValueRecord, ManagedValueRepoError};
use crate::repo::model::audit::DeletableRevisionAuditFields;
use golem_common::error_forwarding;
use golem_common::model::account::AccountId;
use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretOwner, AgentSecretRevision, CanonicalAgentSecretPath,
    SecretDestination,
};
use golem_common::model::environment::EnvironmentId;
use golem_common::schema::graph::SchemaGraph;
use golem_common::schema::schema_value::SchemaValue;
use golem_service_base::model::agent_secret::AgentSecret;
use golem_service_base::repo::Blob;
use golem_service_base::repo::RepoError;
use golem_service_base::repo::SqlDateTime;
use sqlx::FromRow;
use sqlx::types::Json;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum AgentSecretRepoError {
    #[error("There is already a secret or a shared config value for this path in this environment")]
    SecretViolatesUniqueness,
    #[error("Concurrent modification")]
    ConcurrentModification,
    #[error("Only environment-owned secrets can store destinations")]
    DestinationsRequireEnvironmentOwner,
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

error_forwarding!(AgentSecretRepoError, RepoError);

impl From<ManagedValueRepoError> for AgentSecretRepoError {
    fn from(value: ManagedValueRepoError) -> Self {
        match value {
            ManagedValueRepoError::PathViolatesUniqueness => Self::SecretViolatesUniqueness,
            ManagedValueRepoError::ConcurrentModification => Self::ConcurrentModification,
            ManagedValueRepoError::InternalError(error) => Self::InternalError(error),
        }
    }
}

/// Revision destinations apply only to environment-owned secrets; other owners store an empty list.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentSecretDestinations {
    Copy,
    Set(Vec<SecretDestination>),
}

impl AgentSecretDestinations {
    pub fn check_owner(
        &self,
        owner: &ManagedValueOwnerColumns,
    ) -> Result<(), AgentSecretRepoError> {
        match self {
            Self::Set(destinations)
                if !destinations.is_empty()
                    && AgentSecretOwner::try_from(owner)? != AgentSecretOwner::Environment =>
            {
                Err(AgentSecretRepoError::DestinationsRequireEnvironmentOwner)
            }
            _ => Ok(()),
        }
    }
}

impl<'r, R: sqlx::Row> FromRow<'r, R> for AgentSecretDestinations
where
    &'r str: sqlx::ColumnIndex<R>,
    Json<Vec<SecretDestination>>: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
{
    fn from_row(row: &'r R) -> Result<Self, sqlx::Error> {
        Ok(Self::Set(
            row.try_get::<Json<Vec<SecretDestination>>, _>("destinations")?
                .0,
        ))
    }
}

#[derive(Debug, Clone)]
pub struct AgentSecretCreationRecord {
    pub environment_id: Uuid,
    pub path: Json<Vec<String>>,
    pub owner: ManagedValueOwnerColumns,
    pub secret_type: Blob<SchemaGraph>,

    pub revision: AgentSecretRevisionRecord,
}

impl AgentSecretCreationRecord {
    /// Construct a creation record from the in-memory schema-layer carrier.
    ///
    /// The persisted blob shape stores schema types directly.
    pub fn new(
        id: AgentSecretId,
        environment_id: EnvironmentId,
        owner: AgentSecretOwner,
        path: CanonicalAgentSecretPath,
        secret_type: SchemaGraph,
        secret_value: Option<SchemaValue>,
        destinations: Vec<SecretDestination>,
        actor: AccountId,
    ) -> Self {
        Self {
            environment_id: environment_id.0,
            path: Json(path.0),
            owner: (&owner).into(),
            secret_type: Blob::new(secret_type),
            revision: AgentSecretRevisionRecord {
                agent_secret_id: id.0,
                revision_id: AgentSecretRevision::INITIAL.into(),
                secret_value: secret_value.map(Blob::new),
                destinations: AgentSecretDestinations::Set(destinations),
                audit: DeletableRevisionAuditFields::new(actor.0),
            },
        }
    }
}

#[derive(FromRow, Debug, Clone, PartialEq)]
pub struct AgentSecretRevisionRecord {
    pub agent_secret_id: Uuid,
    pub revision_id: i64,

    pub secret_value: Option<Blob<SchemaValue>>,
    #[sqlx(flatten)]
    pub destinations: AgentSecretDestinations,

    #[sqlx(flatten)]
    pub audit: DeletableRevisionAuditFields,
}

impl AgentSecretRevisionRecord {
    pub fn from_model(value: AgentSecret, audit: DeletableRevisionAuditFields) -> Self {
        Self {
            agent_secret_id: value.id.0,
            revision_id: value.revision.into(),
            secret_value: value.secret_value.map(Blob::new),
            destinations: if audit.deleted {
                AgentSecretDestinations::Set(vec![])
            } else {
                AgentSecretDestinations::Copy
            },
            audit,
        }
    }

    pub fn delete(
        id: AgentSecretId,
        current_revision: AgentSecretRevision,
        actor: AccountId,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            agent_secret_id: id.0,
            revision_id: current_revision.next()?.into(),
            secret_value: None,
            destinations: AgentSecretDestinations::Set(vec![]),
            audit: DeletableRevisionAuditFields::deletion(actor.0),
        })
    }
}

#[derive(FromRow, Debug, Clone, PartialEq)]
pub struct AgentSecretExtRevisionRecord {
    pub environment_id: Uuid,
    pub path: Json<Vec<String>>,
    #[sqlx(flatten)]
    pub owner: ManagedValueOwnerColumns,

    pub secret_type: Blob<SchemaGraph>,

    pub entity_created_at: SqlDateTime,

    #[sqlx(flatten)]
    pub revision: AgentSecretRevisionRecord,
}

impl AgentSecretExtRevisionRecord {
    pub fn new(value: ManagedValueRecord, revision: AgentSecretRevisionRecord) -> Self {
        Self {
            environment_id: value.environment_id,
            path: value.path,
            owner: value.owner,
            secret_type: value.schema_data,
            entity_created_at: value.audit.created_at,
            revision,
        }
    }
}

#[derive(FromRow, Debug, Clone, PartialEq)]
pub struct AgentSecretAuthExtRevisionRecord {
    #[sqlx(flatten)]
    pub agent_secret: AgentSecretExtRevisionRecord,

    pub environment_name: String,
    pub application_name: String,
    pub application_id: Uuid,
    pub owner_account_email: String,
    pub owner_account_id: Uuid,
}

impl TryFrom<AgentSecretExtRevisionRecord> for AgentSecret {
    type Error = AgentSecretRepoError;
    fn try_from(value: AgentSecretExtRevisionRecord) -> Result<Self, Self::Error> {
        Ok(Self {
            id: AgentSecretId(value.revision.agent_secret_id),
            owner: AgentSecretOwner::try_from(&value.owner)?,
            destinations: match value.revision.destinations {
                AgentSecretDestinations::Set(destinations) => destinations,
                AgentSecretDestinations::Copy => {
                    return Err(anyhow::anyhow!("Unresolved secret destinations").into());
                }
            },
            environment_id: EnvironmentId(value.environment_id),
            path: CanonicalAgentSecretPath(value.path.0),
            revision: value.revision.revision_id.try_into()?,
            secret_type: value.secret_type.into_value(),
            secret_value: value.revision.secret_value.map(Blob::into_value),
        })
    }
}

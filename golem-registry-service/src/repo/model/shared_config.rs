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

use super::managed_values::ManagedValueRepoError;
use crate::repo::model::audit::DeletableRevisionAuditFields;
use golem_common::error_forwarding;
use golem_common::model::account::AccountId;
use golem_common::model::agent_config::{SharedConfigId, SharedConfigRevision};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::shared_config::{SharedConfig, SharedConfigPath};
use golem_common::schema::graph::SchemaGraph;
use golem_common::schema::schema_value::SchemaValue;
use golem_service_base::repo::{Blob, RepoError};
use sqlx::FromRow;
use sqlx::types::Json;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum SharedConfigRepoError {
    #[error("There is already a secret or a shared config value for this path in this environment")]
    SharedConfigViolatesUniqueness,
    #[error("Concurrent modification")]
    ConcurrentModification,
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

error_forwarding!(SharedConfigRepoError, RepoError);

impl From<ManagedValueRepoError> for SharedConfigRepoError {
    fn from(value: ManagedValueRepoError) -> Self {
        match value {
            ManagedValueRepoError::PathViolatesUniqueness => Self::SharedConfigViolatesUniqueness,
            ManagedValueRepoError::ConcurrentModification => Self::ConcurrentModification,
            ManagedValueRepoError::InternalError(error) => Self::InternalError(error),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SharedConfigCreationRecord {
    pub shared_config_id: Uuid,
    pub environment_id: Uuid,
    pub path: Json<Vec<String>>,
    pub schema_data: Blob<SchemaGraph>,
    pub revision_id: i64,
    pub value: Option<Blob<SchemaValue>>,
    pub audit: DeletableRevisionAuditFields,
}

impl SharedConfigCreationRecord {
    pub fn new(
        id: SharedConfigId,
        environment_id: EnvironmentId,
        path: SharedConfigPath,
        schema: SchemaGraph,
        value: Option<SchemaValue>,
        actor: AccountId,
    ) -> Self {
        Self {
            shared_config_id: id.0,
            environment_id: environment_id.0,
            path: Json(path.0),
            schema_data: Blob::new(schema),
            revision_id: SharedConfigRevision::INITIAL.into(),
            value: value.map(Blob::new),
            audit: DeletableRevisionAuditFields::new(actor.0),
        }
    }
}

/// A shared config value at one revision. A NULL value means that the revision is uninitialized.
#[derive(FromRow, Debug, Clone, PartialEq)]
pub struct SharedConfigRecord {
    pub shared_config_id: Uuid,
    pub environment_id: Uuid,
    pub path: Json<Vec<String>>,
    pub schema_data: Blob<SchemaGraph>,
    pub revision_id: i64,
    pub value: Option<Blob<SchemaValue>>,
}

impl TryFrom<SharedConfigRecord> for SharedConfig {
    type Error = SharedConfigRepoError;

    fn try_from(record: SharedConfigRecord) -> Result<Self, Self::Error> {
        Ok(Self {
            id: SharedConfigId(record.shared_config_id),
            environment_id: EnvironmentId(record.environment_id),
            path: SharedConfigPath(record.path.0),
            revision: record.revision_id.try_into()?,
            schema: record.schema_data.into_value(),
            value: record
                .value
                .map(|value| value.into_value().try_into())
                .transpose()
                .map_err(anyhow::Error::msg)?,
        })
    }
}

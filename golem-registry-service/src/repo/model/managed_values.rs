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
use golem_common::error_forwarding;
use golem_common::model::agent_secret::AgentSecretOwner;
use golem_common::model::tool::ToolName;
use golem_common::model::{AgentFingerprint, AgentId};
use golem_common::schema::graph::SchemaGraph;
use golem_service_base::repo::{Blob, RepoError};
use sqlx::FromRow;
use sqlx::types::Json;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum ManagedValueRepoError {
    #[error("There is already a managed value for this path and owner")]
    PathViolatesUniqueness,
    #[error("Concurrent modification")]
    ConcurrentModification,
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

error_forwarding!(ManagedValueRepoError, RepoError);

/// Selects the payload table of a managed value. It is fixed for an identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedValueKind {
    Public,
    Secret,
}

impl ManagedValueKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Secret => "secret",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ManagedValueOwnerColumns {
    pub owner_kind: String,
    pub agent_id: Option<Uuid>,
    pub agent_fingerprint: Option<Uuid>,
    pub agent_type: Option<i64>,
    pub tool_name: Option<String>,
}

impl<'r, R: sqlx::Row> FromRow<'r, R> for ManagedValueOwnerColumns
where
    &'r str: sqlx::ColumnIndex<R>,
    String: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    Uuid: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    i64: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
{
    fn from_row(row: &'r R) -> Result<Self, sqlx::Error> {
        let columns = Self {
            owner_kind: row.try_get("owner_kind")?,
            agent_id: row.try_get("agent_id")?,
            agent_fingerprint: row.try_get("agent_fingerprint")?,
            agent_type: row.try_get("agent_type")?,
            tool_name: row.try_get("tool_name")?,
        };
        AgentSecretOwner::try_from(&columns).map_err(|error| sqlx::Error::Decode(error.into()))?;
        Ok(columns)
    }
}

impl From<&AgentSecretOwner> for ManagedValueOwnerColumns {
    fn from(owner: &AgentSecretOwner) -> Self {
        let mut columns = Self {
            owner_kind: "environment".to_string(),
            agent_id: None,
            agent_fingerprint: None,
            agent_type: None,
            tool_name: None,
        };
        match owner {
            AgentSecretOwner::Environment => {}
            AgentSecretOwner::Agent {
                agent_id,
                fingerprint,
            } => {
                columns.owner_kind = "agent".to_string();
                columns.agent_id = Some(agent_id.0);
                columns.agent_fingerprint = Some(fingerprint.0);
                columns.agent_type = Some(i64::from(agent_id.type_tag()));
            }
            AgentSecretOwner::Tool { tool_name } => {
                columns.owner_kind = "tool".to_string();
                columns.tool_name = Some(tool_name.to_string());
            }
        }
        columns
    }
}

impl TryFrom<&ManagedValueOwnerColumns> for AgentSecretOwner {
    type Error = anyhow::Error;

    fn try_from(columns: &ManagedValueOwnerColumns) -> Result<Self, Self::Error> {
        match (
            columns.owner_kind.as_str(),
            columns.agent_id,
            columns.agent_fingerprint,
            columns.agent_type,
            &columns.tool_name,
        ) {
            ("environment", None, None, None, None) => Ok(Self::Environment),
            ("agent", Some(id), Some(fingerprint), Some(type_tag), None) => {
                let agent_id = AgentId(id);
                anyhow::ensure!(
                    agent_id.is_issued()
                        && agent_id.type_id().is_some()
                        && i64::from(agent_id.type_tag()) == type_tag,
                    "Invalid secret agent owner identity"
                );
                Ok(Self::Agent {
                    agent_id,
                    fingerprint: AgentFingerprint(fingerprint),
                })
            }
            ("tool", None, None, None, Some(name)) => Ok(Self::Tool {
                tool_name: ToolName::try_from(name.as_str()).map_err(anyhow::Error::msg)?,
            }),
            _ => Err(anyhow::anyhow!("Invalid secret owner columns")),
        }
    }
}

/// The identity and the initial revision of a managed value, without its payload.
#[derive(Debug, Clone)]
pub struct ManagedValueCreationRecord {
    pub managed_value_id: Uuid,
    pub kind: ManagedValueKind,
    pub environment_id: Uuid,
    pub path: Json<Vec<String>>,
    pub owner: ManagedValueOwnerColumns,
    pub schema_data: Blob<SchemaGraph>,
    pub revision_id: i64,
    pub audit: DeletableRevisionAuditFields,
}

#[derive(FromRow, Debug, Clone, PartialEq)]
pub struct ManagedValueRecord {
    pub managed_value_id: Uuid,
    pub environment_id: Uuid,
    pub path: Json<Vec<String>>,
    #[sqlx(flatten)]
    pub owner: ManagedValueOwnerColumns,

    pub schema_data: Blob<SchemaGraph>,

    #[sqlx(flatten)]
    pub audit: AuditFields,

    pub current_revision_id: i64,
}

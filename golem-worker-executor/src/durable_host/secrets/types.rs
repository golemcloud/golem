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

use golem_common::base_model::oplog::secret::SecretStandInIdentity;
use golem_common::model::agent_secret::{AgentSecretId, AgentSecretOwner};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::{AgentFingerprint, AgentId};
use golem_common::schema::schema_value::{SecretOwner, SecretValuePayload};
use golem_schema::schema::wit::SecretHandleRep;

/// Resource-table entry for a `golem:core/types@2.0.0` `secret` handle.
///
/// The entry contains only stable identity and resolution metadata. Plaintext
/// secret material stays in the registry. Each authorized operation selects and
/// records its own revision; the handle itself does not pin secret material.
#[derive(Clone, Debug)]
pub struct SecretEntry {
    pub secret_id: AgentSecretId,
    pub environment_id: EnvironmentId,
    pub owner: AgentSecretOwner,
    pub config_key: Option<Vec<String>>,
    pub resolved_at: jiff::Timestamp,
    pub category: Option<String>,
}

impl SecretEntry {
    pub(crate) fn identity(&self) -> SecretStandInIdentity {
        SecretStandInIdentity {
            environment_id: self.environment_id,
            owner: snapshot_owner(&self.owner),
            secret_id: self.secret_id.0,
        }
    }

    pub fn to_snapshot(&self) -> SecretValuePayload {
        SecretValuePayload {
            secret_id: self.secret_id.0,
            environment_id: self.environment_id.0.into(),
            owner: snapshot_owner(&self.owner),
            config_key: self.config_key.clone(),
            resolved_at: self.resolved_at,
            category: self.category.clone(),
        }
    }

    pub fn from_snapshot(snapshot: &SecretValuePayload) -> anyhow::Result<Self> {
        Ok(Self {
            secret_id: AgentSecretId(snapshot.secret_id),
            environment_id: EnvironmentId(snapshot.environment_id.uuid),
            owner: owner_from_snapshot(&snapshot.owner)?,
            config_key: snapshot.config_key.clone(),
            resolved_at: snapshot.resolved_at,
            category: snapshot.category.clone(),
        })
    }
}

pub(super) fn owner_from_snapshot(owner: &SecretOwner) -> anyhow::Result<AgentSecretOwner> {
    Ok(match owner {
        SecretOwner::Environment => AgentSecretOwner::Environment,
        SecretOwner::Agent {
            agent_id,
            fingerprint,
        } => {
            let agent_id = AgentId(*agent_id);
            anyhow::ensure!(
                agent_id.is_issued() && agent_id.type_id().is_some(),
                "invalid secret agent owner"
            );
            AgentSecretOwner::Agent {
                agent_id,
                fingerprint: AgentFingerprint(*fingerprint),
            }
        }
        SecretOwner::Tool { tool_name } => AgentSecretOwner::Tool {
            tool_name: tool_name.as_str().try_into().map_err(anyhow::Error::msg)?,
        },
    })
}

pub(crate) fn snapshot_owner(owner: &AgentSecretOwner) -> SecretOwner {
    match owner {
        AgentSecretOwner::Environment => SecretOwner::Environment,
        AgentSecretOwner::Agent {
            agent_id,
            fingerprint,
        } => SecretOwner::Agent {
            agent_id: agent_id.as_uuid(),
            fingerprint: fingerprint.0,
        },
        AgentSecretOwner::Tool { tool_name } => SecretOwner::Tool {
            tool_name: tool_name.to_string(),
        },
    }
}

impl From<SecretEntry> for SecretHandleRep {
    fn from(entry: SecretEntry) -> Self {
        SecretHandleRep::new(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    fn snapshot_preserves_secret_identity_independently_of_the_holder() {
        for owner in [
            AgentSecretOwner::Environment,
            AgentSecretOwner::Agent {
                agent_id: AgentId::from_parts(7, 19),
                fingerprint: AgentFingerprint(uuid::Uuid::from_u128(41)),
            },
            AgentSecretOwner::Tool {
                tool_name: "audit".try_into().unwrap(),
            },
        ] {
            let entry = SecretEntry {
                secret_id: AgentSecretId(uuid::Uuid::from_u128(13)),
                environment_id: EnvironmentId(uuid::Uuid::from_u128(29)),
                owner: owner.clone(),
                config_key: Some(vec!["credential".into()]),
                resolved_at: jiff::Timestamp::UNIX_EPOCH,
                category: Some("bearer".into()),
            };

            let snapshot = entry.to_snapshot();
            let restored = SecretEntry::from_snapshot(&snapshot).unwrap();

            assert_eq!(restored.secret_id, entry.secret_id);
            assert_eq!(restored.environment_id, entry.environment_id);
            assert_eq!(restored.owner, owner);
            assert_eq!(restored.to_snapshot(), snapshot);
        }
    }
}

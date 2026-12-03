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

use crate::base_model::AgentId;
use crate::base_model::environment::EnvironmentId;
use crate::schema::schema_value::SecretOwner;
use golem_schema_derive::{FromSchema, IntoSchema};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Secret identity without a selected revision or holder.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub struct SecretStandInIdentity {
    pub environment_id: EnvironmentId,
    pub owner: SecretOwner,
    pub secret_id: Uuid,
}

/// Internal recovery data. Public oplog projections must not expose the stand-in.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub struct SecretStandInMapping {
    pub holder_environment_id: EnvironmentId,
    pub holder: AgentId,
    pub identity: SecretStandInIdentity,
    pub path: Vec<String>,
    pub stand_in: String,
}

/// A completed disguise refers to a mapping committed before its result.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub struct SecretStandInRef {
    pub holder_environment_id: EnvironmentId,
    pub holder: AgentId,
    pub identity: SecretStandInIdentity,
    pub path: Vec<String>,
}

impl From<&SecretStandInMapping> for SecretStandInRef {
    fn from(mapping: &SecretStandInMapping) -> Self {
        Self {
            holder_environment_id: mapping.holder_environment_id,
            holder: mapping.holder,
            identity: mapping.identity.clone(),
            path: mapping.path.clone(),
        }
    }
}

impl SecretStandInMapping {
    pub fn redact_stand_in(&mut self) {
        self.stand_in = format!("‹secret {}›", self.path.join("."));
    }
}

impl std::fmt::Debug for SecretStandInMapping {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretStandInMapping")
            .field("holder_environment_id", &self.holder_environment_id)
            .field("holder", &self.holder)
            .field("identity", &self.identity)
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

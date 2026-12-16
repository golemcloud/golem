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

use crate::base_model::environment::EnvironmentId;
use crate::base_model::tool::ToolName;
use crate::base_model::{AgentFingerprint, AgentId, OplogIndex};
use serde::{Deserialize, Serialize};
use std::fmt::{Display, Formatter};

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[serde(tag = "kind", content = "name", rename_all = "camelCase")]
pub enum AgentEntity {
    Tool(ToolName),
    ToolMiddleware(ToolMiddlewareName),
}

impl AgentEntity {
    pub fn kind_label(&self) -> &'static str {
        match self {
            Self::Tool(_) => "tool",
            Self::ToolMiddleware(_) => "tool_middleware",
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Tool(name) => name.as_str(),
            Self::ToolMiddleware(name) => name.as_str(),
        }
    }
}

impl Display for AgentEntity {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tool(name) => write!(f, "tool:{name}"),
            Self::ToolMiddleware(name) => write!(f, "tool-middleware:{name}"),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(transparent))]
#[serde(try_from = "String", into = "String")]
pub struct ToolMiddlewareName(String);

impl ToolMiddlewareName {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

impl TryFrom<&str> for ToolMiddlewareName {
    type Error = String;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        crate::base_model::validate_lower_kebab_case_identifier("Tool middleware name", value)?;
        Ok(Self(value.to_string()))
    }
}

impl TryFrom<String> for ToolMiddlewareName {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::try_from(value.as_str())
    }
}

impl From<ToolMiddlewareName> for String {
    fn from(value: ToolMiddlewareName) -> Self {
        value.0
    }
}

impl Display for ToolMiddlewareName {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// One invocation of a tool or a tool middleware that an agent hosts: the owning agent's
/// lifetime, the entity, and the index of the invocation's `Start` in the owner's oplog. Every
/// constructor and decoder refuses a zero start index.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(
    try_from = "EntityInvocationRefRecord",
    into = "EntityInvocationRefRecord"
)]
pub struct EntityInvocationRef {
    environment_id: EnvironmentId,
    agent_id: AgentId,
    fingerprint: AgentFingerprint,
    entity: AgentEntity,
    start_index: OplogIndex,
}

impl EntityInvocationRef {
    pub fn new(
        environment_id: EnvironmentId,
        agent_id: AgentId,
        fingerprint: AgentFingerprint,
        entity: AgentEntity,
        start_index: OplogIndex,
    ) -> Result<Self, String> {
        if start_index == OplogIndex::NONE {
            return Err("Entity invocation Start index cannot be zero".to_string());
        }
        Ok(Self {
            environment_id,
            agent_id,
            fingerprint,
            entity,
            start_index,
        })
    }

    pub fn environment_id(&self) -> EnvironmentId {
        self.environment_id
    }

    pub fn agent_id(&self) -> AgentId {
        self.agent_id
    }

    pub fn fingerprint(&self) -> AgentFingerprint {
        self.fingerprint
    }

    pub fn entity(&self) -> &AgentEntity {
        &self.entity
    }

    pub fn start_index(&self) -> OplogIndex {
        self.start_index
    }
}

#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
struct EntityInvocationRefRecord {
    environment_id: EnvironmentId,
    agent_id: AgentId,
    fingerprint: AgentFingerprint,
    entity: AgentEntity,
    start_index: OplogIndex,
}

impl TryFrom<EntityInvocationRefRecord> for EntityInvocationRef {
    type Error = String;

    fn try_from(record: EntityInvocationRefRecord) -> Result<Self, Self::Error> {
        Self::new(
            record.environment_id,
            record.agent_id,
            record.fingerprint,
            record.entity,
            record.start_index,
        )
    }
}

impl From<EntityInvocationRef> for EntityInvocationRefRecord {
    fn from(value: EntityInvocationRef) -> Self {
        Self {
            environment_id: value.environment_id,
            agent_id: value.agent_id,
            fingerprint: value.fingerprint,
            entity: value.entity,
            start_index: value.start_index,
        }
    }
}

#[cfg(feature = "full")]
impl desert_rust::BinarySerializer for EntityInvocationRef {
    fn serialize<O: desert_rust::BinaryOutput>(
        &self,
        context: &mut desert_rust::SerializationContext<O>,
    ) -> desert_rust::Result<()> {
        desert_rust::BinarySerializer::serialize(
            &EntityInvocationRefRecord::from(self.clone()),
            context,
        )
    }
}

#[cfg(feature = "full")]
impl desert_rust::BinaryDeserializer for EntityInvocationRef {
    fn deserialize(
        context: &mut desert_rust::DeserializationContext<'_>,
    ) -> desert_rust::Result<Self> {
        let record: EntityInvocationRefRecord =
            desert_rust::BinaryDeserializer::deserialize(context)?;
        Self::try_from(record).map_err(desert_rust::Error::DeserializationFailure)
    }
}

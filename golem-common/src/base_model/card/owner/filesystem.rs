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

use super::*;

/// Filesystems of agents and tool declarations are separate owner domains.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum FilesystemOwnerPattern {
    Agent(AgentOwnerPattern),
    Tool(ToolOwnerPattern),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum PolymorphicFilesystemOwnerPattern {
    Agent(PolymorphicAgentOwnerPattern),
    Tool(PolymorphicToolOwnerPattern),
}

impl FilesystemOwnerPattern {
    pub fn parse(value: &str) -> Result<Self, String> {
        match parse_segments(value)?.len() {
            4 => ToolOwnerPattern::parse(value).map(Self::Tool),
            _ => AgentOwnerPattern::parse(value).map(Self::Agent),
        }
    }

    pub fn as_agent(&self) -> Option<&AgentOwnerPattern> {
        match self {
            Self::Agent(owner) => Some(owner),
            Self::Tool(_) => None,
        }
    }

    pub fn as_agent_mut(&mut self) -> Option<&mut AgentOwnerPattern> {
        match self {
            Self::Agent(owner) => Some(owner),
            Self::Tool(_) => None,
        }
    }
}

impl OwnerPattern for FilesystemOwnerPattern {
    type Polymorphic = PolymorphicFilesystemOwnerPattern;

    fn parse(value: &str) -> Result<Self, String> {
        Self::parse(value)
    }

    fn parse_polymorphic(value: &str) -> Result<Self::Polymorphic, String> {
        let segments = parse_segments(value)?;
        let declaration = match segments[0] {
            "?account" => segments.len() == 4,
            "?app" => segments.len() == 3,
            "?env" => segments.len() == 2,
            _ => segments.len() == 4,
        };
        if declaration {
            ToolOwnerPattern::parse_polymorphic(value).map(PolymorphicFilesystemOwnerPattern::Tool)
        } else {
            AgentOwnerPattern::parse_polymorphic(value)
                .map(PolymorphicFilesystemOwnerPattern::Agent)
        }
    }

    fn subsumes(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Agent(left), Self::Agent(right)) => left.subsumes(right),
            (Self::Tool(left), Self::Tool(right)) => left.subsumes(right),
            _ => false,
        }
    }
}

impl From<AgentOwnerPattern> for FilesystemOwnerPattern {
    fn from(owner: AgentOwnerPattern) -> Self {
        Self::Agent(owner)
    }
}

impl From<ToolOwnerPattern> for FilesystemOwnerPattern {
    fn from(owner: ToolOwnerPattern) -> Self {
        Self::Tool(owner)
    }
}

impl From<FilesystemOwnerPattern> for PolymorphicFilesystemOwnerPattern {
    fn from(owner: FilesystemOwnerPattern) -> Self {
        match owner {
            FilesystemOwnerPattern::Agent(owner) => Self::Agent(owner.into()),
            FilesystemOwnerPattern::Tool(owner) => Self::Tool(owner.into()),
        }
    }
}

impl From<PolymorphicAgentOwnerPattern> for PolymorphicFilesystemOwnerPattern {
    fn from(owner: PolymorphicAgentOwnerPattern) -> Self {
        Self::Agent(owner)
    }
}

impl PolymorphicFilesystemOwnerPattern {
    pub fn as_concrete(&self) -> Option<FilesystemOwnerPattern> {
        match self {
            Self::Agent(owner) => owner.as_concrete().map(FilesystemOwnerPattern::Agent),
            Self::Tool(owner) => owner.as_concrete().map(FilesystemOwnerPattern::Tool),
        }
    }
}

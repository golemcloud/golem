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

use super::{
    ClassPermissionPattern, PermissionClass, PermissionPattern, PolymorphicClassPermissionPattern,
    PolymorphicPermissionPattern, ResourcePattern, VerbPattern,
};
use crate::base_model::card::parsing::CardParseError;
use crate::model::card::owner::AgentOwnerPattern;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum AgentResourcePattern {
    Any,
    Method(AgentMethodName),
    OplogIndex(u64),
    InvocationId(AgentInvocationIdPattern),
    PluginName(AgentPluginName),
    Empty,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(transparent))]
pub struct AgentMethodName(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(transparent))]
pub struct AgentPluginName(pub String);

impl AgentMethodName {
    fn parse(value: &str) -> Result<Self, String> {
        parse_agent_identifier(value).map(Self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum AgentInvocationIdPattern {
    Uuid(Uuid),
    Identifier(AgentInvocationIdentifier),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(transparent))]
pub struct AgentInvocationIdentifier(pub String);

impl AgentResourcePattern {
    pub fn any() -> Self {
        Self::Any
    }
}

impl ResourcePattern for AgentResourcePattern {
    fn parse_resource(resource: &str) -> Result<Self, CardParseError> {
        if resource.is_empty() {
            Ok(AgentResourcePattern::Empty)
        } else if resource == "*" {
            Ok(AgentResourcePattern::Any)
        } else if let Ok(index) = resource.parse::<u64>() {
            Ok(AgentResourcePattern::OplogIndex(index))
        } else if let Ok(uuid) = Uuid::parse_str(resource) {
            Ok(AgentResourcePattern::InvocationId(
                AgentInvocationIdPattern::Uuid(uuid),
            ))
        } else if let Ok(identifier) = AgentMethodName::parse(resource) {
            Ok(AgentResourcePattern::Method(identifier))
        } else {
            Err(CardParseError::InvalidResource {
                class: AgentClass::NAME.to_string(),
                resource: resource.to_string(),
            })
        }
    }

    fn subsumes(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Any, _) => true,
            (Self::Method(a), Self::Method(b)) => a == b,
            (Self::OplogIndex(a), Self::OplogIndex(b)) => a == b,
            (Self::InvocationId(a), Self::InvocationId(b)) => a == b,
            (Self::PluginName(a), Self::PluginName(b)) => a == b,
            (Self::Empty, Self::Empty) => true,
            _ => false,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum AgentVerb {
    Invoke,
    View,
    Delete,
    SimulateCrash,
    Resume,
    UpdateRevision,
    Fork,
    Revert,
    CancelInvocation,
    ActivatePlugin,
    DeactivatePlugin,
}
impl VerbPattern for AgentVerb {
    fn parse_verb(verb: &str) -> Option<Self> {
        match verb {
            "invoke" => Some(Self::Invoke),
            "view" => Some(Self::View),
            "delete" => Some(Self::Delete),
            "simulate-crash" => Some(Self::SimulateCrash),
            "resume" => Some(Self::Resume),
            "update-revision" => Some(Self::UpdateRevision),
            "fork" => Some(Self::Fork),
            "revert" => Some(Self::Revert),
            "cancel-invocation" => Some(Self::CancelInvocation),
            "activate-plugin" => Some(Self::ActivatePlugin),
            "deactivate-plugin" => Some(Self::DeactivatePlugin),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub struct AgentClass;

impl PermissionClass for AgentClass {
    type Verb = AgentVerb;
    type Owner = AgentOwnerPattern;
    type Resource = AgentResourcePattern;
    const NAME: &'static str = "agent";

    fn parse_resource(
        verb: Option<Self::Verb>,
        resource: &str,
    ) -> Result<Self::Resource, CardParseError> {
        let invalid = || CardParseError::InvalidResource {
            class: Self::NAME.to_string(),
            resource: resource.to_string(),
        };
        match verb {
            Some(AgentVerb::Invoke) => {
                if resource == "*" {
                    Ok(AgentResourcePattern::Any)
                } else {
                    AgentMethodName::parse(resource)
                        .map(AgentResourcePattern::Method)
                        .map_err(|_| invalid())
                }
            }
            Some(AgentVerb::View) => {
                if resource.is_empty() {
                    Ok(AgentResourcePattern::Empty)
                } else if resource == "*" {
                    Ok(AgentResourcePattern::Any)
                } else {
                    AgentMethodName::parse(resource)
                        .map(AgentResourcePattern::Method)
                        .map_err(|_| invalid())
                }
            }
            Some(
                AgentVerb::Delete
                | AgentVerb::SimulateCrash
                | AgentVerb::Resume
                | AgentVerb::UpdateRevision
                | AgentVerb::Fork,
            ) => resource
                .is_empty()
                .then_some(AgentResourcePattern::Empty)
                .ok_or_else(invalid),
            Some(AgentVerb::Revert) => {
                if resource == "*" {
                    Ok(AgentResourcePattern::Any)
                } else {
                    resource
                        .parse::<u64>()
                        .map(AgentResourcePattern::OplogIndex)
                        .map_err(|_| invalid())
                }
            }
            Some(AgentVerb::CancelInvocation) => {
                if resource == "*" {
                    Ok(AgentResourcePattern::Any)
                } else if let Ok(id) = Uuid::parse_str(resource) {
                    Ok(AgentResourcePattern::InvocationId(
                        AgentInvocationIdPattern::Uuid(id),
                    ))
                } else {
                    parse_agent_identifier(resource)
                        .map(AgentInvocationIdentifier)
                        .map(AgentInvocationIdPattern::Identifier)
                        .map(AgentResourcePattern::InvocationId)
                        .map_err(|_| invalid())
                }
            }
            Some(AgentVerb::ActivatePlugin | AgentVerb::DeactivatePlugin) => {
                if resource == "*" {
                    Ok(AgentResourcePattern::Any)
                } else {
                    parse_agent_identifier(resource)
                        .map(AgentPluginName)
                        .map(AgentResourcePattern::PluginName)
                        .map_err(|_| invalid())
                }
            }
            None => AgentResourcePattern::parse_resource(resource),
        }
    }

    fn into_permission(pattern: ClassPermissionPattern<Self>) -> PermissionPattern {
        PermissionPattern::Agent(pattern)
    }

    fn into_polymorphic_permission(
        pattern: PolymorphicClassPermissionPattern<Self>,
    ) -> PolymorphicPermissionPattern {
        PolymorphicPermissionPattern::Agent(pattern)
    }
}

fn parse_agent_identifier(value: &str) -> Result<String, String> {
    let mut chars = value.chars();
    if chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        Ok(value.to_string())
    } else {
        Err(value.to_string())
    }
}

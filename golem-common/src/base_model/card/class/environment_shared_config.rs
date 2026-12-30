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
use crate::model::card::owner::EnvironmentOwnerPattern;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum EnvironmentSharedConfigResourcePattern {
    Any,
    Key(EnvironmentSharedConfigKeyPathPattern),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub struct EnvironmentSharedConfigKeyPathPattern {
    pub segments: Vec<EnvironmentSharedConfigKeySegmentPattern>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum EnvironmentSharedConfigKeySegmentPattern {
    Literal(String),
    Star,
    GlobStar,
}

impl EnvironmentSharedConfigKeyPathPattern {
    pub fn parse(value: &str) -> Result<Self, String> {
        if value.is_empty() {
            return Err(value.to_string());
        }
        Ok(Self {
            segments: value
                .split('.')
                .map(parse_environment_shared_config_key_segment)
                .collect::<Result<Vec<_>, _>>()?,
        })
    }

    pub fn subsumes(&self, other: &Self) -> bool {
        environment_shared_config_key_segments_subsume(&self.segments, &other.segments)
    }
}

impl EnvironmentSharedConfigResourcePattern {
    pub fn any() -> Self {
        Self::Any
    }
}

impl ResourcePattern for EnvironmentSharedConfigResourcePattern {
    fn parse_resource(resource: &str) -> Result<Self, CardParseError> {
        if resource == "*" {
            Ok(EnvironmentSharedConfigResourcePattern::Any)
        } else {
            EnvironmentSharedConfigKeyPathPattern::parse(resource)
                .map(EnvironmentSharedConfigResourcePattern::Key)
                .map_err(|_| CardParseError::InvalidResource {
                    class: EnvironmentSharedConfigClass::NAME.to_string(),
                    resource: resource.to_string(),
                })
        }
    }

    fn subsumes(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Any, _) => true,
            (Self::Key(a), Self::Key(b)) => a.subsumes(b),
            (Self::Key(_), Self::Any) => false,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum EnvironmentSharedConfigVerb {
    View,
    Create,
    Update,
    Delete,
}
impl VerbPattern for EnvironmentSharedConfigVerb {
    fn parse_verb(verb: &str) -> Option<Self> {
        match verb {
            "view" => Some(Self::View),
            "create" => Some(Self::Create),
            "update" => Some(Self::Update),
            "delete" => Some(Self::Delete),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub struct EnvironmentSharedConfigClass;

impl PermissionClass for EnvironmentSharedConfigClass {
    type Verb = EnvironmentSharedConfigVerb;
    type Owner = EnvironmentOwnerPattern;
    type Resource = EnvironmentSharedConfigResourcePattern;
    const NAME: &'static str = "environment.shared-config";

    fn into_permission(pattern: ClassPermissionPattern<Self>) -> PermissionPattern {
        PermissionPattern::EnvironmentSharedConfig(pattern)
    }

    fn into_polymorphic_permission(
        pattern: PolymorphicClassPermissionPattern<Self>,
    ) -> PolymorphicPermissionPattern {
        PolymorphicPermissionPattern::EnvironmentSharedConfig(pattern)
    }
}

fn parse_environment_shared_config_key_segment(
    value: &str,
) -> Result<EnvironmentSharedConfigKeySegmentPattern, String> {
    if value.is_empty() {
        Err(value.to_string())
    } else if value == "*" {
        Ok(EnvironmentSharedConfigKeySegmentPattern::Star)
    } else if value == "**" {
        Ok(EnvironmentSharedConfigKeySegmentPattern::GlobStar)
    } else if value.contains('*') || value.contains('.') {
        Err(value.to_string())
    } else {
        Ok(EnvironmentSharedConfigKeySegmentPattern::Literal(
            value.to_string(),
        ))
    }
}

/// `**` matches any number of segments, also none, and the segments after it still have to match.
fn environment_shared_config_key_segments_subsume(
    left: &[EnvironmentSharedConfigKeySegmentPattern],
    right: &[EnvironmentSharedConfigKeySegmentPattern],
) -> bool {
    let Some((left_segment, left_rest)) = left.split_first() else {
        return right.is_empty();
    };

    match left_segment {
        EnvironmentSharedConfigKeySegmentPattern::GlobStar => {
            left_rest.is_empty()
                || environment_shared_config_key_segments_subsume(left_rest, right)
                || right.split_first().is_some_and(|(_, right_rest)| {
                    environment_shared_config_key_segments_subsume(left, right_rest)
                })
        }
        _ => right
            .split_first()
            .is_some_and(|(right_segment, right_rest)| {
                environment_shared_config_key_segment_subsumes(left_segment, right_segment)
                    && environment_shared_config_key_segments_subsume(left_rest, right_rest)
            }),
    }
}

fn environment_shared_config_key_segment_subsumes(
    left: &EnvironmentSharedConfigKeySegmentPattern,
    right: &EnvironmentSharedConfigKeySegmentPattern,
) -> bool {
    match (left, right) {
        (
            EnvironmentSharedConfigKeySegmentPattern::Star,
            EnvironmentSharedConfigKeySegmentPattern::Literal(_)
            | EnvironmentSharedConfigKeySegmentPattern::Star,
        ) => true,
        (
            EnvironmentSharedConfigKeySegmentPattern::Literal(left),
            EnvironmentSharedConfigKeySegmentPattern::Literal(right),
        ) => left == right,
        _ => false,
    }
}

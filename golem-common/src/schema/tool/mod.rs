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

//! Compatibility layer around [`golem_schema::schema::tool`].
//!
//! The native tool model, its validation, and the canonical input model live
//! in `golem-schema` so the Rust SDK and the Golem services share one
//! implementation. This module re-exports them and keeps the platform-specific
//! durable discovery model.

use crate::model::component::ComponentId;
use crate::model::tool::{RegisteredTool, ToolSource};
use serde::{Deserialize, Serialize};

pub use golem_schema::schema::tool::*;

#[derive(
    Clone,
    Debug,
    PartialEq,
    Serialize,
    Deserialize,
    golem_schema_derive::IntoSchema,
    golem_schema_derive::FromSchema,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct DiscoveredTool {
    pub lookup_name: String,
    pub definition: Tool,
    pub implemented_by: ComponentId,
}

impl From<RegisteredTool> for DiscoveredTool {
    fn from(value: RegisteredTool) -> Self {
        Self::new(value.registration.definition, value.registration.source)
    }
}

impl DiscoveredTool {
    pub fn new(definition: Tool, source: ToolSource) -> Self {
        let implemented_by = match source {
            ToolSource::Component { component_id, .. } => component_id,
            ToolSource::Host {
                host_tool_id,
                implementation_version,
            } => {
                const HOST_TOOL_COMPONENT_NAMESPACE: uuid::Uuid =
                    uuid::uuid!("2e53c904-6751-5bc7-8264-0ecfbb58dbd5");
                let identity = format!("{}@{implementation_version}", host_tool_id.as_str());
                ComponentId(uuid::Uuid::new_v5(
                    &HOST_TOOL_COMPONENT_NAMESPACE,
                    identity.as_bytes(),
                ))
            }
        };

        let lookup_name = definition.name().unwrap_or("<unnamed tool>").to_string();
        Self {
            lookup_name,
            definition,
            implemented_by,
        }
    }
}

#[cfg(any(test, feature = "proptest"))]
pub mod test_support;
#[cfg(test)]
mod tests;

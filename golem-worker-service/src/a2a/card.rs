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

//! The Agent Card of an agent type with an A2A handler (4.3 Rule 7).
//!
//! The card depends only on the agent type and the endpoint, never on the caller, so every
//! caller, an anonymous one too, gets the same bytes.

use golem_a2a::a2a::{AgentCapabilities, AgentCard, AgentInterface, AgentSkill};
use golem_common::base_model::agent::A2aDetails;
use golem_common::schema::agent::AgentTypeSchema;

/// The protocol binding of the JSON-RPC interface.
pub const JSONRPC_BINDING: &str = "JSONRPC";

/// The protocol binding of the HTTP+JSON interface.
pub const HTTP_JSON_BINDING: &str = "HTTP+JSON";

/// The media types of a handler that declares none. A standard multimodal value can also carry
/// binary parts of any media type, but only text and JSON are advertised without a
/// declaration.
const DEFAULT_MODES: [&str; 2] = ["text/plain", "application/json"];

/// The Agent Card of `agent_type`, whose A2A handler is `a2a`, served at `url` with `version`.
/// Both bindings serve the same URL.
pub fn agent_card(
    agent_type: &AgentTypeSchema,
    a2a: &A2aDetails,
    url: &str,
    version: &str,
) -> AgentCard {
    let name = agent_type.type_name.to_string();
    let description = if agent_type.description.is_empty() {
        name.clone()
    } else {
        agent_type.description.clone()
    };
    let skills = if a2a.skills.is_empty() {
        vec![AgentSkill {
            id: a2a.handler.clone(),
            name: name.clone(),
            description: description.clone(),
            tags: vec![name.clone()],
            examples: None,
            input_modes: None,
            output_modes: None,
            security_requirements: None,
        }]
    } else {
        a2a.skills
            .iter()
            .map(|skill| AgentSkill {
                id: skill.id.clone(),
                name: skill.name.clone(),
                description: skill
                    .description
                    .clone()
                    .filter(|description| !description.is_empty())
                    .unwrap_or_else(|| description.clone()),
                tags: if skill.tags.is_empty() {
                    vec![skill.id.clone()]
                } else {
                    skill.tags.clone()
                },
                examples: (!skill.examples.is_empty()).then(|| skill.examples.clone()),
                input_modes: None,
                output_modes: None,
                security_requirements: None,
            })
            .collect()
    };
    AgentCard {
        name,
        description,
        version: version.to_string(),
        supported_interfaces: vec![
            AgentInterface::new(url, JSONRPC_BINDING),
            AgentInterface::new(url, HTTP_JSON_BINDING),
        ],
        capabilities: AgentCapabilities {
            streaming: Some(false),
            push_notifications: Some(false),
            extensions: None,
            extended_agent_card: None,
        },
        default_input_modes: modes(&a2a.accepts),
        default_output_modes: modes(&a2a.produces),
        skills,
        provider: None,
        documentation_url: None,
        icon_url: None,
        security_schemes: None,
        security_requirements: None,
        signatures: None,
    }
}

fn modes(declared: &[String]) -> Vec<String> {
    if declared.is_empty() {
        DEFAULT_MODES.iter().map(|mode| mode.to_string()).collect()
    } else {
        declared.to_vec()
    }
}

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

use super::{Card, CardId, TypeOrTool};
use crate::base_model::agent::AgentTypeName;
use crate::base_model::caller::Pair;
use crate::base_model::environment::EnvironmentId;
use crate::base_model::tool::ToolName;

/// The grants of the agent default card. The card manages no cards and carries no token
/// permission, because its `agent` grant reaches every agent of the environment. Placeholders
/// appear only in owners: a recipient placeholder admits no principal, and narrowing the card for
/// its holder makes the holder's exact form the recipient. A tool has no agent to fill `?agent`,
/// so the tool default card names the tool in its place.
const DEFAULT_GRANTS: [&str; 12] = [
    "filesystem(?agent) @ * : * : *",
    "network(?account) @ * : connect : *",
    "oplog(?agent) @ * : read : *",
    "secret(?env) @ * : * : *",
    "agent(?env) @ * : * : *",
    "invocation(?env) @ * : cancel : *",
    "tool(?env) @ * : invoke : *",
    "kv(?env) @ * : * : *",
    "blob(?env) @ * : * : *",
    "rdbms(?env) @ * : * : *",
    "environment(?env) @ * : * : *",
    "quota(?env) @ * : reserve : *",
];

/// The initial card of `holder` when its agent type declares no initial card.
pub fn default_agent_card(
    holder: Pair,
    environment_id: EnvironmentId,
    agent_type: AgentTypeName,
) -> Card {
    default_card(
        holder,
        TypeOrTool::AgentType {
            environment_id,
            agent_type,
        },
        "?agent",
    )
}

/// The initial card of `holder` when its tool declares no initial card.
pub fn default_tool_card(holder: Pair, environment_id: EnvironmentId, tool_name: ToolName) -> Card {
    let tool_selector = format!("?env/{tool_name}");
    default_card(
        holder,
        TypeOrTool::Tool {
            environment_id,
            tool_name,
        },
        &tool_selector,
    )
}

fn default_card(holder: Pair, declared_by: TypeOrTool, holder_selector: &str) -> Card {
    Card {
        id: CardId::Initial {
            holder,
            declared_by,
        },
        ancestors: Vec::new(),
        grants: DEFAULT_GRANTS
            .iter()
            .map(|line| {
                line.replace("?agent", holder_selector)
                    .parse()
                    .expect("default card grants are valid grant text")
            })
            .collect(),
        except: Vec::new(),
        conditions: Vec::new(),
        bounds: Vec::new(),
        token_permission: false,
        confinement: None,
        revoked_at: None,
    }
}

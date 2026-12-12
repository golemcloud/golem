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

use super::{Card, CardId, Grant, ParseError, TypeOrTool};
use crate::base_model::agent::AgentTypeName;
use crate::base_model::agent_secret::CanonicalAgentSecretPath;
use crate::base_model::caller::Pair;
use crate::base_model::environment::EnvironmentId;
use crate::base_model::tool::{SecretKeyScope, ToolName};

/// The grants of a default card before its secret grants, which depend on the holder's
/// declaration. A tool has no agent to fill `?agent`, so the tool default card names the tool in
/// its place.
const LEADING_GRANTS: [&str; 3] = [
    "filesystem(?agent) @ ?agent : * : *",
    "network(?account) @ ?agent : connect : *",
    "oplog(?agent) @ ?agent : read : *",
];

/// The grants of a default card after its secret grants. The card manages no cards and carries
/// no token permission, because its `agent` grants reach every agent of the environment. It
/// names its `agent` and `rdbms` verbs, so that it gives no `delete` or `unanalyzed`.
const TRAILING_GRANTS: [&str; 21] = [
    "agent(?env) @ ?agent : create : *",
    "agent(?env) @ ?agent : invoke : *",
    "agent(?env) @ ?agent : exec : *",
    "agent(?env) @ ?agent : view : *",
    "agent(?env) @ ?agent : interrupt : *",
    "agent(?env) @ ?agent : resume : *",
    "agent(?env) @ ?agent : update-revision : *",
    "agent(?env) @ ?agent : fork : *",
    "agent(?env) @ ?agent : revert : *",
    "agent(?env) @ ?agent : activate-processor : *",
    "agent(?env) @ ?agent : deactivate-processor : *",
    "agent(?env) @ ?agent : simulate-crash : *",
    "agent(?env) @ ?agent : replay : *",
    "agent(?env) @ ?agent : close-webhook : *",
    "invocation(?env) @ ?agent : cancel : *",
    "tool(?env) @ ?agent : invoke : *",
    "kv(?env) @ ?agent : * : *",
    "blob(?env) @ ?agent : * : *",
    "rdbms(?env) @ ?agent : query : *",
    "rdbms(?env) @ ?agent : mutate : *",
    "quota(?env) @ ?agent : reserve : *",
];

/// The initial card of `holder` when its agent type declares no initial card. The card holds
/// and reveals only the environment secrets at `secret_paths`, the secret config paths that the
/// agent type declares. A path that is not one exact secret key fails.
pub fn default_agent_card(
    holder: Pair,
    environment_id: EnvironmentId,
    agent_type: AgentTypeName,
    secret_paths: &[CanonicalAgentSecretPath],
) -> Result<Card, ParseError> {
    let secret_grants = secret_paths
        .iter()
        .map(|path| secret_grant("?agent", "*", path))
        .collect::<Result<_, _>>()?;
    default_card(
        holder,
        TypeOrTool::AgentType {
            environment_id,
            agent_type,
        },
        "?agent",
        secret_grants,
    )
}

/// The initial card of `holder` when its tool declares no initial card. The card holds the
/// environment secrets that its binding lets the tool read (`secret_keys_readable`), and reveals
/// those that the binding lets it reveal (`secret_keys_revealable`). A key that is not one exact
/// secret key fails.
pub fn default_tool_card(
    holder: Pair,
    environment_id: EnvironmentId,
    tool_name: ToolName,
    secret_keys_readable: &SecretKeyScope,
    secret_keys_revealable: &SecretKeyScope,
) -> Result<Card, ParseError> {
    let tool_selector = format!("?env/{tool_name}");
    let mut secret_grants = secret_scope_grants(&tool_selector, "hold", secret_keys_readable)?;
    secret_grants.extend(secret_scope_grants(
        &tool_selector,
        "reveal",
        secret_keys_revealable,
    )?);
    default_card(
        holder,
        TypeOrTool::Tool {
            environment_id,
            tool_name,
        },
        &tool_selector,
        secret_grants,
    )
}

fn secret_scope_grants(
    holder_selector: &str,
    verb: &str,
    scope: &SecretKeyScope,
) -> Result<Vec<Grant>, ParseError> {
    match scope {
        SecretKeyScope::All => Ok(vec![
            format!("secret(?env) @ {holder_selector} : {verb} : *").parse()?,
        ]),
        SecretKeyScope::Keys(keys) => keys
            .iter()
            .map(|key| secret_grant(holder_selector, verb, key))
            .collect(),
    }
}

/// A secret grant over one exact key. The holder's selector goes only into the recipient, so it
/// never rewrites the key. A segment that is empty or holds `.` or `*` would make the resource
/// another key or a pattern, as it would in the executor's secret checks. The grant parser trims
/// white space from the resource, so a key that the parsed grant does not print back also fails.
fn secret_grant(
    holder_selector: &str,
    verb: &str,
    path: &CanonicalAgentSecretPath,
) -> Result<Grant, ParseError> {
    let key = path.to_string();
    let invalid = || ParseError::InvalidResource {
        class: "secret".into(),
        resource: key.clone(),
    };
    let exact = !path.0.is_empty()
        && path
            .0
            .iter()
            .all(|segment| !segment.is_empty() && !segment.contains('.') && !segment.contains('*'));
    if !exact {
        return Err(invalid());
    }
    let grant: Grant = format!("secret(?env) @ {holder_selector} : {verb} : {key}").parse()?;
    if grant.resource().to_string() != key {
        return Err(invalid());
    }
    Ok(grant)
}

fn default_card(
    holder: Pair,
    declared_by: TypeOrTool,
    holder_selector: &str,
    secret_grants: Vec<Grant>,
) -> Result<Card, ParseError> {
    let fixed = |lines: &[&str]| -> Result<Vec<Grant>, ParseError> {
        lines
            .iter()
            .map(|line| line.replace("?agent", holder_selector).parse())
            .collect()
    };
    let mut grants = fixed(&LEADING_GRANTS)?;
    grants.extend(secret_grants);
    grants.extend(fixed(&TRAILING_GRANTS)?);
    Ok(Card {
        id: CardId::Initial {
            holder,
            declared_by,
        },
        ancestors: Vec::new(),
        grants,
        except: Vec::new(),
        conditions: Vec::new(),
        bounds: Vec::new(),
        token_permission: false,
        confinement: None,
        revoked_at: None,
    })
}

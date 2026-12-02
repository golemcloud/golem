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

//! The `environment-probe` tool that a publisher releases and a consumer deploys in its own
//! environments, shared by the owner-environment resolution tests.

use golem_common::model::agent::AgentTypeName;
use golem_common::model::agent_secret::CanonicalAgentSecretPath;
use golem_common::model::diff::{
    EffectiveToolBinding, RemoteToolDeployment as DiffRemoteToolDeployment,
    ToolMiddlewareBindingInput,
};
use golem_common::model::environment_tool_grant::EnvironmentToolGrantWithDetails;
use golem_common::model::json::NormalizedJsonValue;
use golem_common::model::tool::{
    ConfigKeyScope, RemoteToolDeployment, SecretKeyScope, ToolBindingInput, ToolName,
    ToolProvisionConfig,
};
use golem_common::model::tool_release::{ToolReleaseByCoordinates, ToolReleaseReference};
use serde_json::json;
use std::collections::BTreeMap;

pub const TOOL: &str = "environment-probe";
pub const CALLER: &str = "EnvironmentProbeCaller";
pub const RESOURCE: &str = "owner-capacity";

pub fn caller_binding() -> ToolBindingInput {
    ToolBindingInput {
        config_keys_readable: ConfigKeyScope::All,
        secret_keys_readable: SecretKeyScope::Keys(std::collections::BTreeSet::from([
            CanonicalAgentSecretPath(vec!["secret".to_string()]),
        ])),
        secret_keys_revealable: SecretKeyScope::Keys(std::collections::BTreeSet::from([
            CanonicalAgentSecretPath(vec!["secret".to_string()]),
        ])),
        ..ToolBindingInput::default()
    }
}

pub fn remote_tool(release: &EnvironmentToolGrantWithDetails) -> RemoteToolDeployment {
    RemoteToolDeployment {
        name: ToolName::try_from(TOOL).unwrap(),
        release: ToolReleaseReference::ByCoordinates(ToolReleaseByCoordinates {
            account: release.release_owner.email.clone(),
            name: release.release.name.clone(),
            version: release.release.version.clone(),
        }),
        provision: ToolProvisionConfig {
            config: NormalizedJsonValue::new(json!({"marker": "publisher"})),
            env: BTreeMap::from([("OWNER_MARKER".to_string(), "publisher".to_string())]),
            plugins: Vec::new(),
            files: Vec::new(),
        },
        environment_binding: None,
        component_bindings: BTreeMap::new(),
        agent_bindings: BTreeMap::from([(AgentTypeName(CALLER.to_string()), caller_binding())]),
    }
}

pub fn remote_hash_input(release: &EnvironmentToolGrantWithDetails) -> DiffRemoteToolDeployment {
    DiffRemoteToolDeployment {
        release_id: release.release.id,
        version: release.release.version.clone(),
        source_digest: release.release.source_digest,
        owner_account_id: release.release_owner.id,
        owner_account_email: release.release_owner.email.clone(),
        metadata_version: release.release.metadata_version.clone(),
        metadata_digest: release.release.metadata_digest,
        provision: (&ToolProvisionConfig {
            config: NormalizedJsonValue::new(json!({"marker": "publisher"})),
            env: BTreeMap::from([("OWNER_MARKER".to_string(), "publisher".to_string())]),
            plugins: Vec::new(),
            files: Vec::new(),
        })
            .into(),
        component_bindings: BTreeMap::new(),
        bindings: BTreeMap::from([(
            AgentTypeName(CALLER.to_string()),
            EffectiveToolBinding {
                parameters: NormalizedJsonValue::new(json!({})),
                config_keys_readable: ConfigKeyScope::All,
                secret_keys_readable: caller_binding().secret_keys_readable,
                secret_keys_revealable: caller_binding().secret_keys_revealable,
                filesystem_access: Default::default(),
            },
        )]),
        environment_middleware_binding: None,
        component_middleware_bindings: BTreeMap::new(),
        agent_middleware_bindings: BTreeMap::from([(
            AgentTypeName(CALLER.to_string()),
            ToolMiddlewareBindingInput {
                config_keys_readable: ConfigKeyScope::All,
                secret_keys_readable: caller_binding().secret_keys_readable,
                secret_keys_revealable: caller_binding().secret_keys_revealable,
                middleware: None,
                middleware_merge_mode: None,
            },
        )]),
    }
}

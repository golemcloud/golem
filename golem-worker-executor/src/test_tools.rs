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

use golem_common::model::account::AccountId;
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::entity::FilesystemCapability;
use golem_common::model::json::NormalizedJsonValue;
use golem_common::model::tool::{
    CompiledToolBinding, ToolActivationSnapshot, ToolBindingOwner, ToolFilesystemAccess, ToolName,
    ToolRegistration, ToolSource,
};
use golem_common::schema::SchemaGraph;
use golem_common::schema::tool::{CommandTree, Tool};

pub(crate) fn consumer_identity(
    environment_id: golem_common::model::environment::EnvironmentId,
) -> golem_common::model::environment::EnvironmentIdentity {
    golem_common::model::environment::EnvironmentIdentity {
        environment_id,
        account_id: AccountId::new(),
        account_email: "consumer@example.com".into(),
        application_id: golem_common::model::application::ApplicationId::new(),
        application_name: "consumer".try_into().unwrap(),
        environment_name: "test".try_into().unwrap(),
    }
}

pub(crate) fn standalone_owner() -> golem_common::model::agent::ResolvedOwnerContext {
    let consumer = consumer_identity(golem_common::model::environment::EnvironmentId::new());
    golem_common::model::agent::ResolvedOwnerContext::StandaloneTool(Box::new(
        golem_common::model::oplog::StandaloneToolInvocation {
            activation: tool_activation(
                "standalone".try_into().unwrap(),
                ToolSource::Host {
                    host_tool_id: "test-host".to_string().try_into().unwrap(),
                    implementation_version: "1".into(),
                },
                ToolBindingOwner::Declaration,
                AccountId::new(),
            ),
            consumer,
            tool_name: "standalone".try_into().unwrap(),
            command_path: Vec::new(),
            invocation_id: golem_common::model::InvocationId::new(),
            caller: golem_common::model::caller::Caller::anonymous(),
        },
    ))
}

pub(crate) fn tool_activation(
    tool_name: ToolName,
    source: ToolSource,
    owner: ToolBindingOwner,
    account_id: AccountId,
) -> ToolActivationSnapshot {
    ToolActivationSnapshot {
        declaration_revision: golem_common::model::tool::ToolDeclarationRevision::INITIAL,
        registered_tool: ToolRegistration {
            shell: false,
            name: tool_name.clone(),
            deployment_revision: DeploymentRevision::INITIAL,
            release_id: None,
            definition: Tool {
                version: "1.0.0".into(),
                requires_filesystem: false,
                http_mount: None,
                commands: CommandTree { nodes: Vec::new() },
                schema: SchemaGraph::empty(),
            },
            configuration: golem_common::model::tool::ToolDeclarationConfig {
                tools: Default::default(),
                provision: Default::default(),
                binding: Default::default(),
                initial_permissions: Default::default(),
            },
            source: source.clone(),
            owner_account_id: account_id,
            owner_account_email: "owner@example.com".into(),
            metadata_version: String::new(),
            metadata_digest: Default::default(),
            initial_card: None,
        },
        binding: CompiledToolBinding {
            deployment_revision: DeploymentRevision::INITIAL,
            release_id: None,
            owner,
            tool_name,
            version: "1.0.0".into(),
            metadata_version: String::new(),
            metadata_digest: Default::default(),
            account_id,
            account_email: "owner@example.com".into(),
            parameters: NormalizedJsonValue::new(serde_json::json!({})),
            config_keys_readable: Default::default(),
            secret_keys_readable: Default::default(),
            secret_keys_revealable: Default::default(),
            filesystem_access: ToolFilesystemAccess::Denied,
            source,
            shell: false,
        },
        filesystem: FilesystemCapability::Incapable,
        middleware_chain: None,
        mcp_import: None,
    }
}

// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use golem_common::model::mcp_import::McpImportSource;
use golem_mcp_import::tool::{Diagnostic, ProjectedTool};
use serde::{Deserialize, Serialize};

/// Builds the deployment-pinned activation for public admission and guest calls.
pub fn tool_activation_from_mcp(
    mut source: McpImportSource,
    protocol_version: String,
    tool: ProjectedTool,
    deployment: &golem_common::model::tool::ToolDeploymentState,
    owner: &super::component::Component,
    binding_owner: &golem_common::model::tool::ToolBindingOwner,
) -> Result<golem_common::model::tool::ToolActivationSnapshot, String> {
    use golem_common::model::entity::{FilesystemCapability, McpImportActivation};
    use golem_common::model::mcp_import::mcp_import_bridge_source;
    use golem_common::model::tool::{
        CompiledToolBinding, TOOL_METADATA_WIT_VERSION, ToolActivationSnapshot, ToolBindingOwner,
        ToolFilesystemAccess, ToolName, ToolProvisionConfig, ToolRegistration,
    };
    use std::collections::BTreeMap;

    let tool_name = ToolName::try_from(tool.definition.name().ok_or("unnamed MCP projection")?)?;
    let metadata_digest = tool
        .digest
        .parse()
        .map_err(|error| format!("invalid MCP projection digest: {error}"))?;
    let projected_tool = tool.to_json().map_err(|error| error.to_string())?;
    source.upstream_tool_name = tool.upstream_name;
    let registered_tool = ToolRegistration {
        deployment_revision: source.deployment_revision,
        release_id: None,
        definition: tool.definition,
        provision: ToolProvisionConfig::default(),
        component_bindings: BTreeMap::new(),
        source: mcp_import_bridge_source(),
        owner_account_id: owner.account_id,
        owner_account_email: owner.account_email.clone(),
        metadata_version: TOOL_METADATA_WIT_VERSION.into(),
        metadata_digest,
    };
    let configuration = &deployment.tool_middleware_configuration;
    let environment_binding = configuration.environment_bindings.get(&tool_name);
    let owner_binding = match binding_owner {
        ToolBindingOwner::AgentType { agent_type_name } => configuration
            .agent_bindings
            .get(agent_type_name)
            .and_then(|bindings| bindings.get(&tool_name)),
        ToolBindingOwner::ComponentBaseline { .. } => None,
    };
    let (config, readable, revealable) = mcp_binding_scopes(environment_binding, owner_binding);
    let binding = CompiledToolBinding {
        deployment_revision: source.deployment_revision,
        release_id: None,
        owner: binding_owner.clone(),
        tool_name: tool_name.clone(),
        version: registered_tool.definition.version.clone(),
        metadata_version: registered_tool.metadata_version.clone(),
        metadata_digest,
        account_id: owner.account_id,
        account_email: owner.account_email.clone(),
        parameters: golem_common::model::json::NormalizedJsonValue::new(serde_json::json!({})),
        config_keys_readable: config,
        secret_keys_readable: readable,
        secret_keys_revealable: revealable,
        filesystem_access: ToolFilesystemAccess::Denied,
        source: mcp_import_bridge_source(),
        shell: false,
    };
    let compiled = golem_common::model::tool_middleware::compile::compile_tool_middleware_chain(
        deployment.deployment_revision,
        &registered_tool.definition,
        &binding,
        &deployment
            .registered_tool_middlewares
            .values()
            .cloned()
            .collect::<Vec<_>>(),
        &configuration.universal,
        environment_binding,
        owner_binding,
        configuration.compatibility_mode,
    );
    if !compiled.errors.is_empty() {
        return Err(format!(
            "middleware for dynamic tool '{tool_name}' is incompatible: {}",
            compiled
                .errors
                .iter()
                .map(|diagnostic| diagnostic.message.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    Ok(ToolActivationSnapshot {
        registered_tool,
        binding,
        middleware_chain: compiled.chains.into_iter().next(),
        filesystem: FilesystemCapability::Incapable,
        mcp_import: Some(Box::new(McpImportActivation {
            source,
            protocol_version,
            projected_tool,
        })),
    })
}

pub fn mcp_binding_scopes(
    environment: Option<&golem_common::model::tool::ToolBindingInput>,
    agent: Option<&golem_common::model::tool::ToolBindingInput>,
) -> (
    golem_common::model::tool::ConfigKeyScope,
    golem_common::model::tool::SecretKeyScope,
    golem_common::model::tool::SecretKeyScope,
) {
    use golem_common::model::tool::{ConfigKeyScope, SecretKeyScope};
    use std::collections::BTreeSet;

    let (config, readable, revealable) = match (environment, agent) {
        (None, None) => (
            ConfigKeyScope::Keys(BTreeSet::new()),
            SecretKeyScope::Keys(BTreeSet::new()),
            SecretKeyScope::Keys(BTreeSet::new()),
        ),
        (Some(binding), None) | (None, Some(binding)) => (
            binding.config_keys_readable.clone(),
            binding.secret_keys_readable.clone(),
            binding.secret_keys_revealable.clone(),
        ),
        (Some(environment), Some(agent)) => (
            environment
                .config_keys_readable
                .intersection(&agent.config_keys_readable),
            environment
                .secret_keys_readable
                .intersection(&agent.secret_keys_readable),
            environment
                .secret_keys_revealable
                .intersection(&agent.secret_keys_revealable),
        ),
    };
    let revealable = revealable.intersection(&readable);
    (config, readable, revealable)
}

/// A complete dynamic observation. It contains projection and replay inputs,
/// never credentials. An empty tools list is a successful observation.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct McpImportObservation {
    pub source: McpImportSource,
    pub protocol_version: String,
    pub tools: Vec<ProjectedTool>,
    pub diagnostics: Vec<Diagnostic>,
}

impl McpImportObservation {
    /// Internal snapshots contain validated, bounded projections whose encoded
    /// mapping trees can exceed serde's default depth. This is not an upstream
    /// MCP response decoder: upstream limits apply before projection.
    pub fn from_json(bytes: &[u8]) -> Result<Self, serde_json::Error> {
        stacker::maybe_grow(2 << 20, 64 << 20, || {
            let mut decoder = serde_json::Deserializer::from_slice(bytes);
            decoder.disable_recursion_limit();
            let observation = Self::deserialize(&mut decoder)?;
            decoder.end()?;
            Ok(observation)
        })
    }

    pub fn to_json(&self) -> Result<Vec<u8>, serde_json::Error> {
        stacker::maybe_grow(2 << 20, 64 << 20, || serde_json::to_vec(self))
    }
}

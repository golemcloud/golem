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
    owner: &golem_common::model::environment::EnvironmentIdentity,
    binding_owner: &golem_common::model::tool::ToolBindingOwner,
) -> Result<golem_common::model::tool::ToolActivationSnapshot, String> {
    use golem_common::model::card::network_target::http_target;
    use golem_common::model::card::owner::{EmptyOwnerPattern, PolymorphicEmptyOwnerPattern};
    use golem_common::model::card::{
        NetworkVerb, PermissionTarget, PolymorphicClassPermissionPattern,
        PolymorphicPermissionPattern, ToolPermissionMonomorphizationContext,
    };
    use golem_common::model::component::AgentTypeInitialPermissions;
    use golem_common::model::entity::{FilesystemCapability, McpImportActivation};
    use golem_common::model::mcp_import::mcp_import_bridge_source;
    use golem_common::model::tool::{
        CompiledToolBinding, TOOL_METADATA_WIT_VERSION, ToolActivationSnapshot,
        ToolFilesystemAccess, ToolName, ToolProvisionConfig, ToolRegistration,
    };
    let tool_name = ToolName::try_from(tool.definition.name().ok_or("unnamed MCP projection")?)?;
    if source.environment_id != owner.environment_id
        || source.deployment_revision != deployment.deployment_revision
    {
        return Err("MCP import source does not match its deployment".into());
    }
    let import = deployment
        .mcp_imports
        .get(source.import_index as usize)
        .ok_or("MCP import source index is not in its deployment")?;
    import.validate_initial_card()?;
    let target = http_target(&import.url).map_err(|_| "invalid deployed MCP import URL")?;
    let PermissionTarget::Network(target) = target.permission else {
        unreachable!("HTTP targets use network permissions")
    };
    let recipient = ToolPermissionMonomorphizationContext {
        account: owner.account_email.clone(),
        application: owner.application_name.clone(),
        environment: owner.environment_name.clone(),
        tool_name: tool_name.clone(),
    }
    .recipient();
    let transport_grant =
        PolymorphicPermissionPattern::Network(PolymorphicClassPermissionPattern {
            owner: PolymorphicEmptyOwnerPattern::Concrete(EmptyOwnerPattern),
            recipient,
            verb: Some(NetworkVerb::Connect),
            resource: target.resource,
        });
    let metadata_digest = tool
        .digest
        .parse()
        .map_err(|error| format!("invalid MCP projection digest: {error}"))?;
    let projected_tool = tool.to_json().map_err(|error| error.to_string())?;
    source.upstream_tool_name = tool.upstream_name;
    let configuration = &deployment.tool_middleware_configuration;
    let environment_binding = configuration.environment_bindings.get(&tool_name);
    let (config, readable, revealable) = mcp_binding_scopes(environment_binding);
    let policy = golem_common::model::tool::ToolBindingInput {
        config_keys_readable: config,
        secret_keys_readable: readable,
        secret_keys_revealable: revealable,
        filesystem_access: ToolFilesystemAccess::Denied,
        ..environment_binding.cloned().unwrap_or_default()
    };
    let registered_tool = ToolRegistration {
        name: tool_name.clone(),
        shell: false,
        deployment_revision: source.deployment_revision,
        release_id: None,
        definition: tool.definition,
        configuration: golem_common::model::tool::ToolDeclarationConfig {
            tools: Default::default(),
            provision: ToolProvisionConfig::default(),
            binding: policy.clone(),
            initial_permissions: import.initial_card.clone().unwrap_or_else(|| {
                AgentTypeInitialPermissions::from_patterns(
                    vec![transport_grant],
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                )
            }),
        },
        source: mcp_import_bridge_source(),
        owner_account_id: owner.account_id,
        owner_account_email: owner.account_email.clone(),
        metadata_version: TOOL_METADATA_WIT_VERSION.into(),
        metadata_digest,
        initial_card: None,
    };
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
        parameters: policy.parameters,
        config_keys_readable: policy.config_keys_readable,
        secret_keys_readable: policy.secret_keys_readable,
        secret_keys_revealable: policy.secret_keys_revealable,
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
        None,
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
        declaration_revision: golem_common::model::tool::ToolDeclarationRevision::INITIAL,
        registered_tool,
        binding,
        middleware_chain: compiled.chain,
        filesystem: FilesystemCapability::Incapable,
        mcp_import: Some(Box::new(McpImportActivation {
            source,
            protocol_version,
            projected_tool,
            issued_initial_card: import.issued_initial_card.clone(),
        })),
    })
}

pub fn mcp_binding_scopes(
    environment: Option<&golem_common::model::tool::ToolBindingInput>,
) -> (
    golem_common::model::tool::ConfigKeyScope,
    golem_common::model::tool::SecretKeyScope,
    golem_common::model::tool::SecretKeyScope,
) {
    use golem_common::model::tool::{ConfigKeyScope, SecretKeyScope};
    use std::collections::BTreeSet;

    let (config, readable, revealable) = match environment {
        None => (
            ConfigKeyScope::Keys(BTreeSet::new()),
            SecretKeyScope::Keys(BTreeSet::new()),
            SecretKeyScope::Keys(BTreeSet::new()),
        ),
        Some(binding) => (
            binding.config_keys_readable.clone(),
            binding.secret_keys_readable.clone(),
            binding.secret_keys_revealable.clone(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::account::{AccountEmail, AccountId};
    use golem_common::model::agent::AgentTypeName;
    use golem_common::model::agent_secret::CanonicalAgentSecretPath;
    use golem_common::model::application::{ApplicationId, ApplicationName};
    use golem_common::model::deployment::DeploymentRevision;
    use golem_common::model::environment::{EnvironmentId, EnvironmentIdentity, EnvironmentName};
    use golem_common::model::mcp_import::McpImport;
    use golem_common::model::tool::{
        SecretKeyScope, ToolBindingInput, ToolBindingOwner, ToolDeploymentState, ToolName,
    };
    use golem_mcp_import::tool::Limits;
    use std::collections::{BTreeMap, BTreeSet};
    use test_r::test;

    #[test]
    fn mcp_activation_uses_environment_policy_independently_of_caller_attribution() {
        let identity = EnvironmentIdentity {
            environment_id: EnvironmentId::new(),
            account_id: AccountId::new(),
            account_email: AccountEmail::new("owner@example.com"),
            application_id: ApplicationId::new(),
            application_name: ApplicationName("application".into()),
            environment_name: EnvironmentName("production".into()),
        };
        let name = ToolName::try_from("read-file").unwrap();
        let readable = SecretKeyScope::Keys(BTreeSet::from([CanonicalAgentSecretPath(vec![
            "token".into(),
        ])]));
        let policy = ToolBindingInput {
            secret_keys_readable: readable.clone(),
            secret_keys_revealable: SecretKeyScope::All,
            ..Default::default()
        };
        let mut deployment = ToolDeploymentState {
            deployment_revision: DeploymentRevision::INITIAL,
            registered_tools: BTreeMap::new(),
            tool_bindings: BTreeMap::new(),
            mcp_imports: vec![McpImport {
                url: "HTTPS://Upstream.EXAMPLE.:8443/mcp".into(),
                auth: None,
                security_scheme: None,
                prefix: None,
                include: None,
                exclude: None,
                version: None,
                initial_card: None,
                issued_initial_card: None,
            }],
            tool_middleware_configuration: Default::default(),
            registered_tool_middlewares: BTreeMap::new(),
            tool_declaration_middleware_chains: BTreeMap::new(),
        };
        deployment
            .tool_middleware_configuration
            .environment_bindings
            .insert(name, policy);
        let source = McpImportSource {
            environment_id: identity.environment_id,
            deployment_revision: deployment.deployment_revision,
            import_index: 0,
            upstream_tool_name: String::new(),
        };
        let projected = || {
            ProjectedTool::new(&serde_json::json!({
            "name": "read-file",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        }), "read-file", Limits::default()).unwrap()
        };
        let standalone = tool_activation_from_mcp(
            source.clone(),
            "2025-03-26".into(),
            projected(),
            &deployment,
            &identity,
            &ToolBindingOwner::Declaration,
        )
        .unwrap();
        let hosted = tool_activation_from_mcp(
            source.clone(),
            "2025-03-26".into(),
            projected(),
            &deployment,
            &identity,
            &ToolBindingOwner::AgentType {
                agent_type_name: AgentTypeName("Caller".into()),
            },
        )
        .unwrap();
        assert_eq!(standalone.registered_tool, hosted.registered_tool);
        assert_eq!(standalone.binding.secret_keys_readable, readable);
        assert_eq!(standalone.binding.secret_keys_revealable, readable);
        assert_eq!(
            standalone.binding.secret_keys_readable,
            hosted.binding.secret_keys_readable
        );
        assert_eq!(
            standalone.binding.secret_keys_revealable,
            hosted.binding.secret_keys_revealable
        );
        assert_eq!(
            standalone
                .registered_tool
                .configuration
                .binding
                .secret_keys_readable,
            readable
        );
        assert_eq!(
            standalone
                .registered_tool
                .configuration
                .binding
                .secret_keys_revealable,
            readable
        );
        assert_eq!(standalone.mcp_import, hosted.mcp_import);
        assert_eq!(standalone.binding.owner, ToolBindingOwner::Declaration);
        let none = mcp_binding_scopes(None);
        assert_eq!(none.1, SecretKeyScope::Keys(BTreeSet::new()));
        assert_eq!(none.2, SecretKeyScope::Keys(BTreeSet::new()));

        let card = &standalone.registered_tool.configuration.initial_permissions;
        assert_eq!(card.lower_bound.positive.len(), 1);
        assert!(card.lower_bound.negative.is_empty());
        assert!(card.upper_bound.positive.is_empty());
        assert!(card.upper_bound.negative.is_empty());
        let grant = card.lower_bound.positive[0].as_concrete().unwrap();
        use golem_common::model::card::network_target::http_target;
        use golem_common::model::card::recipient::RecipientPattern;
        assert_eq!(
            grant.recipient(),
            &RecipientPattern::Tool {
                account: identity.account_email.clone(),
                application: identity.application_name.clone(),
                environment: identity.environment_name.clone(),
                tool_name: ToolName::try_from("read-file").unwrap(),
            }
        );
        let surface = golem_common::model::card::tool_effective_surface_from_wallet(
            &golem_common::model::card::ToolPermissionMonomorphizationContext {
                account: identity.account_email.clone(),
                application: identity.application_name.clone(),
                environment: identity.environment_name.clone(),
                tool_name: ToolName::try_from("read-file").unwrap(),
            },
            [&golem_common::model::card::StoredCard::Polymorphic(
                card.to_polymorphic_card(),
            )],
        )
        .unwrap();
        for (url, allowed) in [
            ("https://upstream.example:8443/mcp", true),
            ("https://upstream.example:8443/another-path", true),
            ("https://upstream.example/mcp", false),
            ("https://other.example:8443/mcp", false),
        ] {
            assert_eq!(
                grant.subsumes_target(&http_target(url).unwrap().permission),
                allowed,
                "{url}"
            );
            assert_eq!(
                surface
                    .authorize(&http_target(url).unwrap().permission)
                    .unwrap(),
                allowed,
                "{url}"
            );
        }
        let mut wrong_environment = source.clone();
        wrong_environment.environment_id = EnvironmentId::new();
        let mut wrong_revision = source.clone();
        wrong_revision.deployment_revision = DeploymentRevision::try_from(42u64).unwrap();
        let mut wrong_index = source.clone();
        wrong_index.import_index = 1;
        for invalid in [wrong_environment, wrong_revision, wrong_index] {
            assert!(
                tool_activation_from_mcp(
                    invalid,
                    "2025-03-26".into(),
                    projected(),
                    &deployment,
                    &identity,
                    &ToolBindingOwner::Declaration,
                )
                .is_err()
            );
        }
        let empty = golem_common::model::component::AgentTypeInitialPermissions::default();
        let mut issued = empty.to_polymorphic_card();
        issued.system_card = false;
        issued.parent_ids = vec![golem_common::model::card::CardId::new()];
        deployment.mcp_imports[0].initial_card = Some(empty.clone());
        deployment.mcp_imports[0].issued_initial_card = Some(issued.clone());
        let explicit = tool_activation_from_mcp(
            source.clone(),
            "2025-03-26".into(),
            projected(),
            &deployment,
            &identity,
            &ToolBindingOwner::Declaration,
        )
        .unwrap();
        assert_eq!(
            explicit.registered_tool.configuration.initial_permissions,
            empty
        );
        assert_eq!(
            explicit.mcp_import.unwrap().issued_initial_card,
            Some(issued)
        );
        deployment.mcp_imports[0].issued_initial_card = None;
        assert!(
            tool_activation_from_mcp(
                source.clone(),
                "2025-03-26".into(),
                projected(),
                &deployment,
                &identity,
                &ToolBindingOwner::Declaration,
            )
            .is_err()
        );
        deployment.mcp_imports[0].initial_card = None;
        deployment.mcp_imports[0].url = "file:///mcp".into();
        assert!(
            tool_activation_from_mcp(
                source,
                "2025-03-26".into(),
                projected(),
                &deployment,
                &identity,
                &ToolBindingOwner::Declaration,
            )
            .is_err()
        );
    }
}

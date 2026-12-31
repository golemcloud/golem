use super::{
    CachedToolDeployment, EnvironmentStateService, GrpcEnvironmentStateService,
    ToolActivationOutcome, ToolActivationSnapshot, ToolDiscoveryCache, ToolDiscoveryError,
    ToolDiscoverySnapshot, get_accessible_tool_from_snapshot, get_accessible_tools_from_snapshot,
    get_tool_activation_from_deployment,
};
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::{
    AgentFileContentHash, AgentTypeName, RegisteredAgentType, ResolvedAgentType,
};
use golem_common::model::agent_secret::{AgentSecretId, CanonicalAgentSecretPath};
use golem_common::model::application::{ApplicationId, ApplicationName};
use golem_common::model::auth::TokenSecret;
use golem_common::model::component::{
    AgentFilePath, AgentFilePermissions, ComponentId, ComponentName, ComponentRevision,
    InitialAgentFile,
};
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::domain_registration::Domain;
use golem_common::model::entity::{
    EntityActivationPolicy, EntityActivationSource, EntityInvocationPlanLayer, ExecutableTarget,
    FilesystemCapability,
};
use golem_common::model::environment::{EnvironmentId, EnvironmentIdentity};
use golem_common::model::json::NormalizedJsonValue;
use golem_common::model::quota::{ResourceDefinition, ResourceDefinitionId, ResourceName};
use golem_common::model::tool::{
    ConfigKeyScope, HostToolId, RegisteredTool, SecretKeyScope, ToolBindingInput, ToolBindingOwner,
    ToolDeploymentState, ToolFilesystemAccess, ToolName, ToolProvisionConfig, ToolSource,
};
use golem_common::model::tool_middleware::CompiledToolDeclarationMiddlewareChain;
use golem_common::model::tool_middleware::{
    CompiledToolMiddlewareOccurrence, RegisteredToolMiddleware, ToolMiddlewareInstallation,
    ToolMiddlewareName, ToolMiddlewareSource,
};
use golem_common::schema::tool::{
    CommandNode, CommandTree, Doc, Globals, MonomorphicToolMiddlewareScope, Tool, ToolMiddleware,
    ToolMiddlewareScope,
};
use golem_common::schema::{SchemaGraph, SchemaValue, TypedSchemaValue};
use golem_service_base::clients::registry::{
    RegistryInvalidationHandler, RegistryService, RegistryServiceError, ResourceUsageUpdate,
};
use golem_service_base::custom_api::CompiledRoutes;
use golem_service_base::mcp::CompiledMcp;
use golem_service_base::model::agent_secret::AgentSecret;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::component::Component;
use golem_service_base::model::environment::EnvironmentState;
use golem_service_base::model::{AccountResourceLimits, ResourceLimits};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use test_r::{test, timeout};

#[test]
fn mcp_binding_scopes_use_environment_authority_and_bound_reveal_to_readable() {
    use golem_common::model::agent_config::CanonicalAgentConfigPath;
    use golem_common::model::tool::{ConfigKeyScope, ToolBindingInput};
    let config = |names: &[&str]| {
        ConfigKeyScope::Keys(
            names
                .iter()
                .map(|name| CanonicalAgentConfigPath(vec![(*name).to_string()]))
                .collect(),
        )
    };
    let secrets = |names: &[&str]| {
        SecretKeyScope::Keys(
            names
                .iter()
                .map(|name| CanonicalAgentSecretPath(vec![(*name).to_string()]))
                .collect(),
        )
    };
    let environment = ToolBindingInput {
        config_keys_readable: config(&["shared", "environment"]),
        secret_keys_readable: secrets(&["shared", "environment"]),
        secret_keys_revealable: secrets(&["shared", "unreadable"]),
        ..Default::default()
    };
    assert_eq!(
        super::mcp_binding_scopes(Some(&environment)),
        (
            config(&["shared", "environment"]),
            secrets(&["shared", "environment"]),
            secrets(&["shared"]),
        )
    );
    let middleware_only = ToolBindingInput {
        middleware: Some(vec![]),
        ..Default::default()
    };
    assert_eq!(
        super::mcp_binding_scopes(Some(&middleware_only)),
        (
            ConfigKeyScope::All,
            SecretKeyScope::All,
            SecretKeyScope::All
        )
    );
    assert_eq!(
        super::mcp_binding_scopes(None),
        (config(&[]), secrets(&[]), secrets(&[]))
    );
}

fn registered_tool(
    name: &str,
    deployment_revision: DeploymentRevision,
    type_id: u32,
) -> RegisteredTool {
    RegisteredTool {
        declaration_revision: golem_common::model::tool::ToolDeclarationRevision::INITIAL,
        type_id: golem_common::model::type_id::TypeId::try_from(type_id).unwrap(),
        registration: golem_common::model::tool::ToolRegistration {
            shell: false,
            name: ToolName::try_from(name).unwrap(),
            deployment_revision,
            release_id: None,
            definition: Tool {
                version: "1.0.0".to_string(),
                requires_filesystem: false,
                http_mount: None,
                commands: CommandTree {
                    nodes: vec![CommandNode {
                        name: name.to_string(),
                        aliases: Vec::new(),
                        doc: Doc::default(),
                        http: None,
                        globals: Globals::default(),
                        subcommands: Vec::new(),
                        body: None,
                    }],
                },
                schema: SchemaGraph::empty(),
            },
            configuration: golem_common::model::tool::ToolDeclarationConfig {
                tools: Default::default(),
                provision: ToolProvisionConfig::default(),
                binding: ToolBindingInput {
                    secret_keys_readable: SecretKeyScope::All,
                    secret_keys_revealable: SecretKeyScope::All,
                    ..Default::default()
                },
                initial_permissions: Default::default(),
            },
            source: ToolSource::Component {
                component_id: ComponentId::new(),
                component_revision: ComponentRevision::try_from(1_u64).unwrap(),
                component_name: ComponentName(format!("tools:{name}")),
            },
            owner_account_id: AccountId::new(),
            owner_account_email: AccountEmail::new("owner@example.com"),
            metadata_version: "0.1.0".to_string(),
            metadata_digest: Default::default(),
            initial_card: None,
        },
    }
}

fn deployment_state() -> (ToolDeploymentState, AgentTypeName, AgentTypeName) {
    let deployment_revision = DeploymentRevision::try_from(1_u64).unwrap();
    let agent_a = AgentTypeName("AgentA".to_string());
    let agent_b = AgentTypeName("AgentB".to_string());
    let alpha_name = ToolName::try_from("alpha").unwrap();
    let beta_name = ToolName::try_from("beta").unwrap();
    let unbound_name = ToolName::try_from("unbound").unwrap();
    let alpha = registered_tool(alpha_name.as_str(), deployment_revision, 1);
    let beta = registered_tool(beta_name.as_str(), deployment_revision, 2);
    let unbound = registered_tool(unbound_name.as_str(), deployment_revision, 3);
    let registered_tools = BTreeMap::from([
        (alpha_name.clone(), alpha.clone()),
        (beta_name.clone(), beta.clone()),
        (unbound_name, unbound),
    ]);
    let tool_declaration_middleware_chains = registered_tools
        .iter()
        .map(|(name, tool)| {
            (
                name.clone(),
                CompiledToolDeclarationMiddlewareChain {
                    deployment_revision,
                    tool_name: name.clone(),
                    effective_definition: tool.registration.definition.clone(),
                    occurrences: Vec::new(),
                },
            )
        })
        .collect();

    (
        ToolDeploymentState {
            deployment_revision,
            registered_tools,
            tool_bindings: BTreeMap::from([
                (
                    agent_owner(&agent_a),
                    BTreeSet::from([alpha_name.clone(), beta_name.clone()]),
                ),
                (agent_owner(&agent_b), BTreeSet::from([beta_name.clone()])),
            ]),
            mcp_imports: Vec::new(),
            tool_middleware_configuration: Default::default(),
            registered_tool_middlewares: BTreeMap::new(),
            tool_declaration_middleware_chains,
        },
        agent_a,
        agent_b,
    )
}

fn agent_owner(agent_type_name: &AgentTypeName) -> ToolBindingOwner {
    ToolBindingOwner::AgentType {
        agent_type_name: agent_type_name.clone(),
    }
}

fn ready_activation(
    deployment: &ToolDeploymentState,
    agent_type: &AgentTypeName,
    tool_name: &ToolName,
) -> ToolActivationSnapshot {
    match get_tool_activation_from_deployment(Some(deployment), &agent_owner(agent_type), tool_name)
        .unwrap()
    {
        ToolActivationOutcome::Ready(activation) => *activation,
        outcome => panic!("expected ready activation, got {outcome:?}"),
    }
}

fn empty_deployment(revision: DeploymentRevision) -> ToolDeploymentState {
    ToolDeploymentState {
        deployment_revision: revision,
        registered_tools: BTreeMap::new(),
        tool_bindings: BTreeMap::new(),
        mcp_imports: Vec::new(),
        tool_middleware_configuration: Default::default(),
        registered_tool_middlewares: BTreeMap::new(),
        tool_declaration_middleware_chains: BTreeMap::new(),
    }
}

fn monomorphic_middleware(
    deployment_revision: DeploymentRevision,
    expected: Tool,
    presented_name: &str,
) -> (
    ToolMiddlewareName,
    RegisteredToolMiddleware,
    ToolMiddlewareInstallation,
) {
    let name = ToolMiddlewareName::try_from("project").unwrap();
    let mut presented = expected.clone();
    presented.commands.nodes[0].name = presented_name.to_string();
    let registration = RegisteredToolMiddleware {
        deployment_revision,
        release_id: None,
        definition: ToolMiddleware {
            name: name.to_string(),
            version: "1.0.0".to_string(),
            aliases: Vec::new(),
            doc: Doc::default(),
            skip_on_cache_hit: false,
            parameter_schema: SchemaGraph::empty(),
            scope: ToolMiddlewareScope::Monomorphic(Box::new(MonomorphicToolMiddlewareScope {
                presented,
                expected: Some(expected),
            })),
        },
        provision: ToolProvisionConfig::default(),
        source: ToolMiddlewareSource::Component {
            component_id: ComponentId::new(),
            component_revision: ComponentRevision::INITIAL,
            component_name: ComponentName("middleware:project".to_string()),
        },
        owner_account_id: AccountId::new(),
        owner_account_email: AccountEmail::new("middleware@example.com"),
        metadata_version: "0.1.0".to_string(),
        metadata_digest: Default::default(),
    };
    let installation = ToolMiddlewareInstallation {
        name: name.clone(),
        version: Some("1.0.0".to_string()),
        parameters: NormalizedJsonValue::new(serde_json::json!({})),
        account: Some(AccountEmail::new("middleware@example.com")),
        secret_keys_readable: None,
        secret_keys_revealable: None,
        filesystem_access: ToolFilesystemAccess::Denied,
    };
    (name, registration, installation)
}

#[test]
fn dynamic_admission_compiles_projected_metadata_and_rejects_changed_upstream_contract() {
    use golem_common::model::agent_config::CanonicalAgentConfigPath;
    use golem_common::model::component_metadata::ComponentMetadata;
    use golem_common::model::environment::EnvironmentName;
    use golem_common::model::mcp_import::McpImportSource;
    use golem_mcp_import::tool::{Limits, ProjectedTool};

    let revision = DeploymentRevision::INITIAL;
    let agent = AgentTypeName("Agent".to_string());
    let owner = agent_owner(&agent);
    let projected = ProjectedTool::new(
        &serde_json::json!({
            "name": "search",
            "description": "Search the genuine upstream catalog",
            "inputSchema": {
                "type": "object",
                "properties": { "query": { "type": "string", "description": "search text" } },
                "required": ["query"],
                "additionalProperties": false
            },
            "outputSchema": { "type": "string" }
        }),
        "search",
        Limits::default(),
    )
    .unwrap();
    let tool_name = ToolName::try_from("search").unwrap();
    let (middleware_name, middleware, installation) =
        monomorphic_middleware(revision, projected.definition.clone(), "presented-search");
    let config_key = CanonicalAgentConfigPath(vec!["allowed".to_string()]);
    let secret_key = CanonicalAgentSecretPath(vec!["allowed".to_string()]);
    let mut deployment = empty_deployment(revision);
    deployment
        .mcp_imports
        .push(golem_common::model::mcp_import::McpImport {
            url: "https://upstream.example/mcp".into(),
            auth: None,
            security_scheme: None,
            prefix: None,
            include: None,
            exclude: None,
            version: None,
            initial_card: None,
            issued_initial_card: None,
        });
    deployment
        .registered_tool_middlewares
        .insert(middleware_name, middleware);
    deployment
        .tool_middleware_configuration
        .environment_bindings
        .insert(
            tool_name.clone(),
            ToolBindingInput {
                config_keys_readable: ConfigKeyScope::Keys([config_key.clone()].into()),
                secret_keys_readable: SecretKeyScope::Keys([secret_key.clone()].into()),
                secret_keys_revealable: SecretKeyScope::Keys([secret_key.clone()].into()),
                middleware: Some(vec![installation]),
                ..Default::default()
            },
        );
    let component = Component {
        id: ComponentId::new(),
        revision: ComponentRevision::INITIAL,
        environment_id: EnvironmentId::new(),
        component_name: ComponentName("agent".to_string()),
        hash: Default::default(),
        application_id: ApplicationId::new(),
        account_id: AccountId::new(),
        account_email: AccountEmail::new("owner@example.com"),
        application_name: ApplicationName("app".to_string()),
        environment_name: EnvironmentName::try_from("test").unwrap(),
        component_size: 0,
        metadata: ComponentMetadata::default(),
        created_at: jiff::Timestamp::now(),
        wasm_hash: Default::default(),
        package_metadata: None,
        object_store_key: String::new(),
    };
    let source = McpImportSource {
        environment_id: component.environment_id,
        deployment_revision: revision,
        import_index: 0,
        upstream_tool_name: String::new(),
    };

    let activation = super::tool_activation_from_mcp(
        source.clone(),
        "2025-06-18".to_string(),
        projected.clone(),
        &deployment,
        &EnvironmentIdentity::from(&component),
        &owner,
    )
    .unwrap();
    assert_eq!(
        activation.registered_tool().definition,
        projected.definition
    );
    let chain = activation.middleware_chain().unwrap();
    assert_eq!(chain.effective_definition.name(), Some("presented-search"));
    assert_eq!(chain.occurrences.len(), 1);
    let occurrence = &chain.occurrences[0];
    assert_eq!(
        activation.binding().config_keys_readable,
        ConfigKeyScope::Keys([config_key].into())
    );
    assert_eq!(
        activation.binding().secret_keys_readable,
        SecretKeyScope::Keys([secret_key.clone()].into())
    );
    assert_eq!(
        activation.binding().secret_keys_revealable,
        SecretKeyScope::Keys([secret_key].into())
    );
    assert_eq!(
        occurrence.config_keys_readable,
        activation.binding().config_keys_readable
    );
    assert_eq!(
        occurrence.secret_keys_readable,
        activation.binding().secret_keys_readable
    );
    assert_eq!(
        occurrence.secret_keys_revealable,
        activation.binding().secret_keys_revealable
    );

    let changed = ProjectedTool::new(
        &serde_json::json!({
            "name": "search",
            "inputSchema": {
                "type": "object",
                "properties": { "query": { "type": "integer" } },
                "required": ["query"],
                "additionalProperties": false
            },
            "outputSchema": { "type": "string" }
        }),
        "search",
        Limits::default(),
    )
    .unwrap();
    let error = super::tool_activation_from_mcp(
        source,
        "2025-06-18".to_string(),
        changed,
        &deployment,
        &EnvironmentIdentity::from(&component),
        &owner,
    )
    .unwrap_err();
    assert!(matches!(
        error,
        ToolDiscoveryError::InconsistentSnapshot { .. }
    ));
    assert!(
        error
            .to_string()
            .contains("middleware for dynamic tool 'search' is incompatible")
    );
}

#[test]
fn accepted_tool_activation_snapshot_round_trip_preserves_binding_identity() {
    let (mut deployment, agent, _) = deployment_state();
    let tool_name = ToolName::try_from("alpha").unwrap();
    deployment
        .registered_tools
        .get_mut(&tool_name)
        .unwrap()
        .declaration_revision =
        golem_common::model::tool::ToolDeclarationRevision::try_from(7_u64).unwrap();
    let middleware_name = ToolMiddlewareName::try_from("audit").unwrap();
    let middleware = RegisteredToolMiddleware {
        deployment_revision: deployment.deployment_revision,
        release_id: None,
        definition: ToolMiddleware {
            name: middleware_name.to_string(),
            version: "1.0.0".to_string(),
            aliases: Vec::new(),
            doc: Doc::default(),
            scope: ToolMiddlewareScope::Universal,
            skip_on_cache_hit: false,
            parameter_schema: SchemaGraph::empty(),
        },
        provision: ToolProvisionConfig::default(),
        source: ToolMiddlewareSource::Component {
            component_id: ComponentId::new(),
            component_revision: ComponentRevision::try_from(1_u64).unwrap(),
            component_name: ComponentName("middleware:audit".to_string()),
        },
        owner_account_id: AccountId::new(),
        owner_account_email: AccountEmail::new("middleware@example.com"),
        metadata_version: "0.1.0".to_string(),
        metadata_digest: Default::default(),
    };
    let middleware_parameter_schema = middleware.definition.parameter_schema.clone();
    let effective_definition = deployment.registered_tools[&tool_name]
        .registration
        .definition
        .clone();
    deployment
        .registered_tool_middlewares
        .insert(middleware_name, middleware.clone());
    deployment.tool_declaration_middleware_chains.insert(
        tool_name.clone(),
        CompiledToolDeclarationMiddlewareChain {
            deployment_revision: deployment.deployment_revision,
            tool_name: tool_name.clone(),
            effective_definition: effective_definition.clone(),
            occurrences: vec![CompiledToolMiddlewareOccurrence {
                middleware,
                parameters: TypedSchemaValue::new(
                    middleware_parameter_schema,
                    SchemaValue::Record { fields: Vec::new() },
                ),
                provision: ToolProvisionConfig::default(),
                config_keys_readable: Default::default(),
                secret_keys_readable: SecretKeyScope::All,
                secret_keys_revealable: SecretKeyScope::All,
                filesystem_access: ToolFilesystemAccess::Unset,
                expected_definition: None,
                presented_definition: None,
                next_effective_definition: effective_definition,
                compatibility: None,
            }],
        },
    );
    let activation = ready_activation(&deployment, &agent, &tool_name);
    let expected_revision = activation.binding().deployment_revision;
    let expected_metadata_digest = activation.binding().metadata_digest;

    let encoded = golem_common::serialization::serialize(&activation).unwrap();
    let decoded: ToolActivationSnapshot =
        golem_common::serialization::deserialize(&encoded).unwrap();

    assert_eq!(decoded, activation);
    assert_eq!(decoded.binding().deployment_revision, expected_revision);
    assert_eq!(decoded.binding().metadata_digest, expected_metadata_digest);
    assert_eq!(
        decoded.declaration_revision,
        deployment.registered_tools[&tool_name].declaration_revision
    );
    assert_eq!(decoded.middleware_chain().unwrap().occurrences.len(), 1);

    let invalid_policy_is_rejected = |deployment: &ToolDeploymentState| {
        assert!(matches!(
            get_tool_activation_from_deployment(Some(deployment), &agent_owner(&agent), &tool_name),
            Err(ToolDiscoveryError::InconsistentSnapshot { .. })
        ));
    };

    let mut missing_chain = deployment.clone();
    missing_chain
        .tool_declaration_middleware_chains
        .remove(&tool_name);
    invalid_policy_is_rejected(&missing_chain);

    let mut wrong_chain_revision = deployment.clone();
    wrong_chain_revision
        .tool_declaration_middleware_chains
        .get_mut(&tool_name)
        .unwrap()
        .deployment_revision = DeploymentRevision::try_from(2_u64).unwrap();
    invalid_policy_is_rejected(&wrong_chain_revision);

    let mut wrong_chain_name = deployment.clone();
    wrong_chain_name
        .tool_declaration_middleware_chains
        .get_mut(&tool_name)
        .unwrap()
        .tool_name = ToolName::try_from("other").unwrap();
    invalid_policy_is_rejected(&wrong_chain_name);

    let mut missing_middleware = deployment.clone();
    missing_middleware.registered_tool_middlewares.clear();
    invalid_policy_is_rejected(&missing_middleware);

    let mut wrong_middleware_revision = deployment.clone();
    wrong_middleware_revision
        .tool_declaration_middleware_chains
        .get_mut(&tool_name)
        .unwrap()
        .occurrences[0]
        .middleware
        .deployment_revision = DeploymentRevision::try_from(2_u64).unwrap();
    invalid_policy_is_rejected(&wrong_middleware_revision);

    let mut wrong_middleware_metadata = deployment.clone();
    wrong_middleware_metadata
        .tool_declaration_middleware_chains
        .get_mut(&tool_name)
        .unwrap()
        .occurrences[0]
        .middleware
        .metadata_version = "different-metadata".to_string();
    invalid_policy_is_rejected(&wrong_middleware_metadata);

    let mut invalid_declaration_scope = deployment.clone();
    invalid_declaration_scope
        .registered_tools
        .get_mut(&tool_name)
        .unwrap()
        .registration
        .configuration
        .binding
        .secret_keys_readable = SecretKeyScope::Keys(Default::default());
    invalid_policy_is_rejected(&invalid_declaration_scope);

    let mut excessive_readable = deployment.clone();
    let binding = &mut excessive_readable
        .registered_tools
        .get_mut(&tool_name)
        .unwrap()
        .registration
        .configuration
        .binding;
    binding.secret_keys_readable = SecretKeyScope::Keys(Default::default());
    binding.secret_keys_revealable = SecretKeyScope::Keys(Default::default());
    invalid_policy_is_rejected(&excessive_readable);

    let mut excessive_revealable = deployment.clone();
    excessive_revealable
        .registered_tools
        .get_mut(&tool_name)
        .unwrap()
        .registration
        .configuration
        .binding
        .secret_keys_revealable = SecretKeyScope::Keys(Default::default());
    invalid_policy_is_rejected(&excessive_revealable);

    let mut revealable_outside_readable = deployment;
    revealable_outside_readable
        .tool_declaration_middleware_chains
        .get_mut(&tool_name)
        .unwrap()
        .occurrences[0]
        .secret_keys_readable = SecretKeyScope::Keys(Default::default());
    invalid_policy_is_rejected(&revealable_outside_readable);
}

#[test]
fn accessible_tools_join_bindings_and_registrations_in_name_order() {
    let (deployment, agent_a, agent_b) = deployment_state();
    let alpha = ToolName::try_from("alpha").unwrap();
    let beta = ToolName::try_from("beta").unwrap();
    let expected_alpha_component = match &deployment.registered_tools[&alpha].registration.source {
        ToolSource::Component { component_id, .. } => *component_id,
        ToolSource::Host { .. } => panic!("test fixture must be component-backed"),
    };
    let snapshot = ToolDiscoverySnapshot::from(deployment);

    let agent_a_tools =
        get_accessible_tools_from_snapshot(Some(&snapshot), &agent_owner(&agent_a)).unwrap();
    let agent_b_tools =
        get_accessible_tools_from_snapshot(Some(&snapshot), &agent_owner(&agent_b)).unwrap();

    assert_eq!(
        agent_a_tools
            .iter()
            .map(|tool| tool.definition.name().unwrap())
            .collect::<Vec<_>>(),
        vec!["alpha", "beta"]
    );
    assert_eq!(agent_a_tools[0].implemented_by, expected_alpha_component);
    assert_eq!(agent_a_tools[0].lookup_name, "alpha");
    assert_eq!(agent_a_tools[1].lookup_name, "beta");
    assert_eq!(
        agent_b_tools
            .iter()
            .map(|tool| tool.definition.name().unwrap())
            .collect::<Vec<_>>(),
        vec!["beta"]
    );
    assert_eq!(agent_b_tools[0].lookup_name, "beta");
    let beta_for_agent_a =
        get_accessible_tool_from_snapshot(Some(&snapshot), &agent_owner(&agent_a), &beta)
            .unwrap()
            .unwrap();
    let beta_for_agent_b =
        get_accessible_tool_from_snapshot(Some(&snapshot), &agent_owner(&agent_b), &beta)
            .unwrap()
            .unwrap();
    assert!(Arc::ptr_eq(&agent_a_tools[1], &beta_for_agent_a));
    assert_eq!(beta_for_agent_a.as_ref(), beta_for_agent_b.as_ref());
}

#[test]
fn component_baseline_binding_is_independent_from_agent_bindings() {
    let (mut deployment, agent_a, _) = deployment_state();
    let alpha = ToolName::try_from("alpha").unwrap();
    let beta = ToolName::try_from("beta").unwrap();
    let component_id = ComponentId::new();
    deployment.tool_bindings.insert(
        ToolBindingOwner::ComponentBaseline { component_id },
        BTreeSet::from([alpha.clone()]),
    );
    let snapshot = ToolDiscoverySnapshot::from(deployment.clone());
    let baseline_owner = ToolBindingOwner::ComponentBaseline { component_id };

    assert!(
        get_accessible_tool_from_snapshot(Some(&snapshot), &baseline_owner, &alpha)
            .unwrap()
            .is_some()
    );
    assert!(
        get_accessible_tool_from_snapshot(Some(&snapshot), &baseline_owner, &beta)
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        get_tool_activation_from_deployment(Some(&deployment), &baseline_owner, &beta).unwrap(),
        ToolActivationOutcome::NotBound
    ));
    assert_eq!(
        get_accessible_tools_from_snapshot(Some(&snapshot), &agent_owner(&agent_a))
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn discovery_projects_the_same_declaration_definition_for_every_caller() {
    let (mut deployment, agent_a, agent_b) = deployment_state();
    let beta = ToolName::try_from("beta").unwrap();
    let mut presented_a = deployment.registered_tools[&beta]
        .registration
        .definition
        .clone();
    presented_a.commands.nodes[0].name = "adapter-a".to_string();
    deployment.tool_declaration_middleware_chains.insert(
        beta.clone(),
        CompiledToolDeclarationMiddlewareChain {
            deployment_revision: deployment.deployment_revision,
            tool_name: beta.clone(),
            effective_definition: presented_a,
            occurrences: Vec::new(),
        },
    );

    let activation_a = ready_activation(&deployment, &agent_a, &beta);
    let activation_b = ready_activation(&deployment, &agent_b, &beta);
    let chain_a = activation_a.middleware_chain().unwrap();
    let chain_b = activation_b.middleware_chain().unwrap();
    assert_eq!(chain_a.effective_definition, chain_b.effective_definition);
    assert_eq!(chain_a.occurrences, chain_b.occurrences);
    assert_eq!(chain_a.owner, agent_owner(&agent_a));
    assert_eq!(chain_b.owner, agent_owner(&agent_b));

    let snapshot = ToolDiscoverySnapshot::from(deployment);
    let for_a = get_accessible_tool_from_snapshot(Some(&snapshot), &agent_owner(&agent_a), &beta)
        .unwrap()
        .unwrap();
    let for_b = get_accessible_tool_from_snapshot(Some(&snapshot), &agent_owner(&agent_b), &beta)
        .unwrap()
        .unwrap();
    assert_eq!(for_a.lookup_name, "beta");
    assert_eq!(for_b.lookup_name, "beta");
    assert_eq!(for_a.definition.name(), Some("adapter-a"));
    assert_eq!(for_b.definition, for_a.definition);
    assert_eq!(for_a.implemented_by, for_b.implemented_by);
}

#[test]
fn accessible_tool_requires_a_binding_for_the_agent() {
    let (deployment, agent_a, agent_b) = deployment_state();
    let alpha = ToolName::try_from("alpha").unwrap();
    let unbound = ToolName::try_from("unbound").unwrap();
    let snapshot = ToolDiscoverySnapshot::from(deployment);

    assert!(
        get_accessible_tool_from_snapshot(Some(&snapshot), &agent_owner(&agent_a), &alpha)
            .unwrap()
            .is_some()
    );
    assert!(
        get_accessible_tool_from_snapshot(Some(&snapshot), &agent_owner(&agent_b), &alpha)
            .unwrap()
            .is_none()
    );
    assert!(
        get_accessible_tool_from_snapshot(Some(&snapshot), &agent_owner(&agent_a), &unbound)
            .unwrap()
            .is_none()
    );
}

#[test]
fn unknown_valid_tool_name_does_not_change_accessible_set() {
    let (deployment, agent_a, _) = deployment_state();
    let unknown = ToolName::try_from("unknown").unwrap();
    let snapshot = ToolDiscoverySnapshot::from(deployment);
    let before =
        get_accessible_tools_from_snapshot(Some(&snapshot), &agent_owner(&agent_a)).unwrap();

    assert!(
        get_accessible_tool_from_snapshot(Some(&snapshot), &agent_owner(&agent_a), &unknown)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        get_accessible_tools_from_snapshot(Some(&snapshot), &agent_owner(&agent_a)).unwrap(),
        before
    );
}

#[test]
fn missing_deployment_or_agent_bindings_are_empty() {
    let (deployment, _, _) = deployment_state();
    let missing_agent = agent_owner(&AgentTypeName("MissingAgent".to_string()));
    let alpha = ToolName::try_from("alpha").unwrap();
    let snapshot = ToolDiscoverySnapshot::from(deployment);

    assert!(
        get_accessible_tools_from_snapshot(None, &missing_agent)
            .unwrap()
            .is_empty()
    );
    assert!(
        get_accessible_tools_from_snapshot(Some(&snapshot), &missing_agent)
            .unwrap()
            .is_empty()
    );
    assert!(
        get_accessible_tool_from_snapshot(None, &missing_agent, &alpha)
            .unwrap()
            .is_none()
    );
}

#[test]
fn dangling_binding_is_a_permanent_integrity_error() {
    let (mut deployment, agent_a, _) = deployment_state();
    let beta = ToolName::try_from("beta").unwrap();
    deployment.registered_tools.remove(&beta);
    let activation_error =
        get_tool_activation_from_deployment(Some(&deployment), &agent_owner(&agent_a), &beta)
            .unwrap_err();
    let snapshot = ToolDiscoverySnapshot::from(deployment);

    let list_error =
        get_accessible_tools_from_snapshot(Some(&snapshot), &agent_owner(&agent_a)).unwrap_err();
    let get_error =
        get_accessible_tool_from_snapshot(Some(&snapshot), &agent_owner(&agent_a), &beta)
            .unwrap_err();

    let expected_message = format!(
        "Inconsistent tool deployment snapshot: binding for {:?} references missing tool 'beta'",
        agent_owner(&agent_a)
    );
    assert_eq!(list_error.to_string(), expected_message);
    assert_eq!(get_error.to_string(), expected_message);
    assert_eq!(activation_error.to_string(), expected_message);
    assert!(matches!(
        list_error,
        ToolDiscoveryError::InconsistentSnapshot { .. }
    ));
    assert!(matches!(
        get_error,
        ToolDiscoveryError::InconsistentSnapshot { .. }
    ));
}

#[test]
fn component_dispatch_uses_one_pinned_consumer_snapshot() {
    let (mut deployment, agent_a, _) = deployment_state();
    let alpha = ToolName::try_from("alpha").unwrap();

    let activation = ready_activation(&deployment, &agent_a, &alpha);
    let registered = activation.registered_tool().clone();
    let binding = activation.binding().clone();
    let expected_executable = match &registered.source {
        ToolSource::Component {
            component_id,
            component_revision,
            ..
        } => ExecutableTarget::new(*component_id, *component_revision),
        ToolSource::Host { .. } => panic!("test fixture must be component-backed"),
    };
    deployment.registered_tools.clear();
    deployment.tool_bindings.clear();

    let plan = activation.runtime_plan().unwrap();
    let EntityInvocationPlanLayer::Tool { activation: entity } = plan.layer(0).unwrap() else {
        panic!("component source must produce a component tool leaf")
    };
    assert_eq!(entity.executable_opt(), Some(&expected_executable));
    assert_eq!(entity.deployment_revision(), registered.deployment_revision);
    assert_eq!(entity.filesystem(), FilesystemCapability::Incapable);
    assert_eq!(
        entity.policy(),
        &EntityActivationPolicy::Tool {
            implementation_name: ToolName::try_from(registered.definition.name().unwrap()).unwrap(),
            provision: registered.configuration.provision,
            binding: Box::new(binding),
            mcp_import: None,
        }
    );
}

#[test]
fn host_dispatch_preserves_exact_handler_and_consumer_policy() {
    let (mut deployment, agent_a, _) = deployment_state();
    let alpha = ToolName::try_from("alpha").unwrap();
    let host_tool_id = HostToolId::try_from("native-search".to_string()).unwrap();
    let implementation_version = "2026.08.28".to_string();
    let registered = deployment.registered_tools.get_mut(&alpha).unwrap();
    registered.registration.source = ToolSource::Host {
        host_tool_id: host_tool_id.clone(),
        implementation_version: implementation_version.clone(),
    };
    registered.registration.configuration.provision.env.insert(
        "CONSUMER_CONFIGURATION".to_string(),
        "preserved".to_string(),
    );
    let binding = &mut registered.registration.configuration.binding;
    binding.parameters = NormalizedJsonValue::new(serde_json::json!({
        "consumer": "parameters"
    }));
    binding.filesystem_access = ToolFilesystemAccess::Allowed;
    let expected_provision = registered.registration.configuration.provision.clone();
    let expected_revision = deployment.deployment_revision;

    let activation = ready_activation(&deployment, &agent_a, &alpha);
    let expected_binding = activation.binding().clone();
    assert_eq!(
        expected_binding.parameters,
        NormalizedJsonValue::new(serde_json::json!({"consumer": "parameters"}))
    );
    let plan = activation.runtime_plan().unwrap();
    let EntityInvocationPlanLayer::Tool {
        activation: planned_leaf,
    } = plan.layer(0).unwrap()
    else {
        panic!("direct host tool plan must contain a native leaf")
    };
    assert!(matches!(
        planned_leaf.source(),
        EntityActivationSource::Host { .. }
    ));
    let EntityActivationSource::Host {
        host_tool_id: actual_host_tool_id,
        implementation_version: actual_implementation_version,
    } = planned_leaf.source()
    else {
        panic!("host source must produce a native tool leaf")
    };
    assert_eq!(actual_host_tool_id, &host_tool_id);
    assert_eq!(actual_implementation_version, &implementation_version);
    assert_eq!(planned_leaf.deployment_revision(), expected_revision);
    assert_eq!(planned_leaf.filesystem(), FilesystemCapability::Capable);
    assert_eq!(
        planned_leaf.policy(),
        &EntityActivationPolicy::Tool {
            implementation_name: alpha,
            provision: expected_provision,
            binding: Box::new(expected_binding),
            mcp_import: None,
        }
    );
}

#[test]
fn activation_lookup_uses_explicit_filesystem_verdict() {
    let (mut deployment, agent_a, _) = deployment_state();
    let alpha = ToolName::try_from("alpha").unwrap();
    deployment
        .registered_tools
        .get_mut(&alpha)
        .unwrap()
        .registration
        .configuration
        .binding
        .filesystem_access = ToolFilesystemAccess::Allowed;

    let activation = ready_activation(&deployment, &agent_a, &alpha);

    assert_eq!(activation.filesystem(), FilesystemCapability::Capable);
}

#[test]
fn activation_enforces_requirement_and_propagates_capability_for_every_owner() {
    let file = || InitialAgentFile {
        content_hash: AgentFileContentHash(golem_common::model::diff::Hash::empty()),
        path: AgentFilePath::from_rel_str("fixture").unwrap(),
        permissions: AgentFilePermissions::ReadOnly,
        size: 0,
    };
    let cases = [
        (
            ToolFilesystemAccess::Allowed,
            false,
            false,
            Some(FilesystemCapability::Capable),
        ),
        (
            ToolFilesystemAccess::Allowed,
            false,
            true,
            Some(FilesystemCapability::Capable),
        ),
        (
            ToolFilesystemAccess::Allowed,
            true,
            false,
            Some(FilesystemCapability::Capable),
        ),
        (
            ToolFilesystemAccess::Allowed,
            true,
            true,
            Some(FilesystemCapability::Capable),
        ),
        (
            ToolFilesystemAccess::Unset,
            true,
            false,
            Some(FilesystemCapability::Capable),
        ),
        (
            ToolFilesystemAccess::Unset,
            true,
            true,
            Some(FilesystemCapability::Capable),
        ),
        (
            ToolFilesystemAccess::Unset,
            false,
            false,
            Some(FilesystemCapability::Incapable),
        ),
        (ToolFilesystemAccess::Unset, false, true, None),
        (
            ToolFilesystemAccess::Denied,
            false,
            false,
            Some(FilesystemCapability::Incapable),
        ),
        (ToolFilesystemAccess::Denied, false, true, None),
        (ToolFilesystemAccess::Denied, true, false, None),
        (ToolFilesystemAccess::Denied, true, true, None),
    ];

    for baseline in [false, true] {
        for (access, with_files, requires_filesystem, expected) in cases {
            let (mut deployment, agent_a, _) = deployment_state();
            let alpha = ToolName::try_from("alpha").unwrap();
            let owner = if baseline {
                ToolBindingOwner::ComponentBaseline {
                    component_id: ComponentId::new(),
                }
            } else {
                agent_owner(&agent_a)
            };
            deployment
                .tool_bindings
                .insert(owner.clone(), BTreeSet::from([alpha.clone()]));
            let registered = deployment.registered_tools.get_mut(&alpha).unwrap();
            registered
                .registration
                .configuration
                .binding
                .filesystem_access = access;
            registered.registration.definition.requires_filesystem = requires_filesystem;
            registered.registration.configuration.provision.files =
                with_files.then(file).into_iter().collect();

            let result = get_tool_activation_from_deployment(Some(&deployment), &owner, &alpha);
            match expected {
                Some(expected) => {
                    let ToolActivationOutcome::Ready(activation) = result.unwrap() else {
                        panic!("expected ready activation")
                    };
                    assert_eq!(activation.filesystem(), expected);
                    let plan = activation.runtime_plan().unwrap();
                    let EntityInvocationPlanLayer::Tool { activation } = plan.layer(0).unwrap()
                    else {
                        panic!("expected tool leaf")
                    };
                    assert_eq!(activation.filesystem(), expected);
                }
                None => assert!(matches!(
                    result,
                    Err(ToolDiscoveryError::InconsistentSnapshot { .. })
                )),
            }
        }
    }
}

#[test]
fn activation_lookup_distinguishes_not_registered_from_not_bound() {
    let (deployment, agent_a, _) = deployment_state();
    let unbound = ToolName::try_from("unbound").unwrap();
    let missing = ToolName::try_from("missing").unwrap();

    assert_eq!(
        get_tool_activation_from_deployment(Some(&deployment), &agent_owner(&agent_a), &unbound)
            .unwrap(),
        ToolActivationOutcome::NotBound
    );
    assert_eq!(
        get_tool_activation_from_deployment(Some(&deployment), &agent_owner(&agent_a), &missing)
            .unwrap(),
        ToolActivationOutcome::NotRegistered
    );
    assert_eq!(
        get_tool_activation_from_deployment(None, &agent_owner(&agent_a), &unbound).unwrap(),
        ToolActivationOutcome::NotRegistered
    );

    let operator = ToolBindingOwner::ComponentBaseline {
        component_id: ComponentId::new(),
    };
    let activation = deployment
        .declaration_activation(&unbound, &operator)
        .unwrap()
        .unwrap();
    assert_eq!(activation.registered_tool().name, unbound);
    assert_eq!(activation.binding().owner, operator);
    assert_eq!(
        activation.declaration_revision,
        deployment.registered_tools[&unbound].declaration_revision
    );
    assert!(activation.runtime_plan().is_ok());
    assert!(
        deployment
            .declaration_activation(&missing, &operator)
            .unwrap()
            .is_none()
    );
}

#[test]
fn callers_share_declaration_configuration_and_aliases_keep_independent_configuration() {
    let (mut deployment, agent_a, agent_b) = deployment_state();
    let beta = ToolName::try_from("beta").unwrap();
    let alias_name = ToolName::try_from("beta-alias").unwrap();
    let parameters = NormalizedJsonValue::new(serde_json::json!({"region": "shared"}));
    let declaration = deployment.registered_tools.get_mut(&beta).unwrap();
    declaration.declaration_revision =
        golem_common::model::tool::ToolDeclarationRevision::try_from(7_u64).unwrap();
    declaration.registration.configuration.binding.parameters = parameters.clone();
    declaration
        .registration
        .configuration
        .binding
        .filesystem_access = ToolFilesystemAccess::Allowed;
    declaration
        .registration
        .configuration
        .provision
        .env
        .insert("REGION".into(), "shared".into());
    let mut alias = declaration.clone();
    alias.registration.name = alias_name.clone();
    let alias_parameters = NormalizedJsonValue::new(serde_json::json!({"region": "alias"}));
    alias.registration.configuration.binding.parameters = alias_parameters.clone();
    alias
        .registration
        .configuration
        .provision
        .env
        .insert("REGION".into(), "alias".into());
    alias.registration.configuration.binding.filesystem_access = ToolFilesystemAccess::Denied;
    deployment.tool_declaration_middleware_chains.insert(
        alias_name.clone(),
        CompiledToolDeclarationMiddlewareChain {
            deployment_revision: deployment.deployment_revision,
            tool_name: alias_name.clone(),
            effective_definition: alias.registration.definition.clone(),
            occurrences: Vec::new(),
        },
    );
    deployment
        .tool_bindings
        .get_mut(&agent_owner(&agent_a))
        .unwrap()
        .insert(alias_name.clone());
    deployment
        .registered_tools
        .insert(alias_name.clone(), alias);
    let for_a = ready_activation(&deployment, &agent_a, &beta);
    let for_b = ready_activation(&deployment, &agent_b, &beta);
    for activation in [&for_a, &for_b] {
        assert_eq!(activation.binding().parameters, parameters);
        assert_eq!(
            activation.binding().filesystem_access,
            ToolFilesystemAccess::Allowed
        );
        assert_eq!(activation.filesystem(), FilesystemCapability::Capable);
        assert_eq!(
            activation.registered_tool().configuration.provision.env["REGION"],
            "shared"
        );
        assert_eq!(
            activation.declaration_revision,
            deployment.registered_tools[&beta].declaration_revision
        );
    }
    assert_eq!(for_a.binding().owner, agent_owner(&agent_a));
    assert_eq!(for_b.binding().owner, agent_owner(&agent_b));
    let mut binding_b = for_b.binding().clone();
    binding_b.owner = agent_owner(&agent_a);
    assert_eq!(for_a.binding(), &binding_b);
    assert_eq!(for_a.registered_tool(), for_b.registered_tool());
    let alias = ready_activation(&deployment, &agent_a, &alias_name);
    assert_eq!(
        alias.registered_tool().definition,
        for_a.registered_tool().definition
    );
    assert_eq!(
        alias.registered_tool().source,
        for_a.registered_tool().source
    );
    assert_eq!(alias.binding().parameters, alias_parameters);
    assert_eq!(
        alias.registered_tool().configuration.provision.env["REGION"],
        "alias"
    );
    assert_eq!(alias.filesystem(), FilesystemCapability::Incapable);
    let plan = alias.runtime_plan().unwrap();
    let EntityInvocationPlanLayer::Tool { activation } = plan.layer(0).unwrap() else {
        panic!("alias must produce a tool leaf")
    };
    let EntityActivationPolicy::Tool {
        implementation_name,
        binding,
        ..
    } = activation.policy()
    else {
        panic!("alias must preserve the tool policy")
    };
    assert_eq!(implementation_name, &beta);
    assert_eq!(binding.tool_name, alias_name);
}

#[test]
fn activation_lookup_rejects_files_with_explicit_filesystem_denial() {
    let (mut deployment, agent_a, _) = deployment_state();
    let alpha = ToolName::try_from("alpha").unwrap();
    deployment
        .registered_tools
        .get_mut(&alpha)
        .unwrap()
        .registration
        .configuration
        .binding
        .filesystem_access = ToolFilesystemAccess::Denied;
    deployment
        .registered_tools
        .get_mut(&alpha)
        .unwrap()
        .registration
        .configuration
        .provision
        .files
        .push(InitialAgentFile {
            content_hash: AgentFileContentHash(golem_common::model::diff::Hash::empty()),
            path: AgentFilePath::from_rel_str("fixture").unwrap(),
            permissions: AgentFilePermissions::ReadOnly,
            size: 0,
        });

    let result =
        get_tool_activation_from_deployment(Some(&deployment), &agent_owner(&agent_a), &alpha);

    assert!(matches!(
        result,
        Err(ToolDiscoveryError::InconsistentSnapshot { .. })
    ));
}

#[test]
fn activation_lookup_requires_canonical_chain_even_without_middleware() {
    let (mut deployment, agent, _) = deployment_state();
    let alpha = ToolName::try_from("alpha").unwrap();
    assert!(
        ready_activation(&deployment, &agent, &alpha)
            .middleware_chain()
            .unwrap()
            .occurrences
            .is_empty()
    );
    deployment.tool_declaration_middleware_chains.remove(&alpha);

    assert!(matches!(
        get_tool_activation_from_deployment(Some(&deployment), &agent_owner(&agent), &alpha),
        Err(ToolDiscoveryError::InconsistentSnapshot { .. })
    ));
}

#[test]
fn activation_lookup_rejects_registration_from_another_deployment() {
    let (mut deployment, agent_a, _) = deployment_state();
    let alpha = ToolName::try_from("alpha").unwrap();
    deployment
        .registered_tools
        .get_mut(&alpha)
        .unwrap()
        .registration
        .deployment_revision = DeploymentRevision::try_from(2_u64).unwrap();

    let error =
        get_tool_activation_from_deployment(Some(&deployment), &agent_owner(&agent_a), &alpha)
            .unwrap_err();

    assert!(matches!(
        error,
        ToolDiscoveryError::InconsistentSnapshot { .. }
    ));
}

#[test]
fn activation_lookup_rejects_registration_under_another_declaration_name() {
    let (mut deployment, agent, _) = deployment_state();
    let alpha = ToolName::try_from("alpha").unwrap();
    deployment
        .registered_tools
        .get_mut(&alpha)
        .unwrap()
        .registration
        .name = ToolName::try_from("other").unwrap();
    assert!(matches!(
        get_tool_activation_from_deployment(Some(&deployment), &agent_owner(&agent), &alpha),
        Err(ToolDiscoveryError::InconsistentSnapshot { .. })
    ));
}

#[test]
fn activation_lookup_uses_the_caller_identity() {
    let (deployment, agent_a, _) = deployment_state();
    let alpha = ToolName::try_from("alpha").unwrap();

    assert_eq!(
        ready_activation(&deployment, &agent_a, &alpha)
            .binding()
            .owner,
        agent_owner(&agent_a)
    );
}

#[test]
fn activation_lookup_uses_declaration_release_identity() {
    let (mut deployment, agent_a, _) = deployment_state();
    let alpha = ToolName::try_from("alpha").unwrap();
    deployment
        .registered_tools
        .get_mut(&alpha)
        .unwrap()
        .registration
        .release_id = Some(golem_common::model::tool_release::ToolReleaseId::new());

    assert_eq!(
        ready_activation(&deployment, &agent_a, &alpha)
            .binding()
            .release_id,
        deployment.registered_tools[&alpha].registration.release_id
    );
}

#[test]
fn activation_lookup_uses_declaration_metadata_digest() {
    let (mut deployment, agent_a, _) = deployment_state();
    let alpha = ToolName::try_from("alpha").unwrap();
    let registered = &deployment.registered_tools[&alpha];
    let digest = golem_common::model::tool_release::tool_metadata_digest(
        "other-metadata-version",
        &registered.registration.definition,
    )
    .unwrap();
    deployment
        .registered_tools
        .get_mut(&alpha)
        .unwrap()
        .registration
        .metadata_digest = digest;

    assert_eq!(
        ready_activation(&deployment, &agent_a, &alpha)
            .binding()
            .metadata_digest,
        deployment.registered_tools[&alpha]
            .registration
            .metadata_digest
    );
}

#[test]
fn activation_lookup_accepts_definition_name_different_from_declaration_name() {
    let (mut deployment, agent_a, _) = deployment_state();
    let alpha = ToolName::try_from("alpha").unwrap();
    deployment
        .registered_tools
        .get_mut(&alpha)
        .unwrap()
        .registration
        .definition
        .commands
        .nodes[0]
        .name = "other".to_string();

    let activation = ready_activation(&deployment, &agent_a, &alpha);
    assert_eq!(activation.registered_tool().name, alpha);
    assert_eq!(
        activation.registered_tool().definition.name(),
        Some("other")
    );
}

#[test]
fn single_lookup_does_not_scan_unrelated_dangling_bindings() {
    let (mut deployment, agent_a, _) = deployment_state();
    let alpha = ToolName::try_from("alpha").unwrap();
    let beta = ToolName::try_from("beta").unwrap();
    deployment.registered_tools.remove(&beta);
    let snapshot = ToolDiscoverySnapshot::from(deployment);

    assert!(
        get_accessible_tool_from_snapshot(Some(&snapshot), &agent_owner(&agent_a), &alpha)
            .unwrap()
            .is_some()
    );
}

#[test]
#[timeout("30s")]
async fn tool_discovery_invalidation_cannot_be_undone_by_an_in_flight_fill() {
    let cache = Arc::new(ToolDiscoveryCache::new(
        8,
        Duration::from_secs(60),
        Duration::from_secs(60),
    ));
    let environment_id = golem_common::model::environment::EnvironmentId::new();
    let key = (
        environment_id,
        ComponentId::new(),
        ComponentRevision::try_from(1_u64).unwrap(),
    );
    let stale_snapshot = Arc::new(CachedToolDeployment::from(deployment_state().0));
    let fresh_snapshot = Arc::new(CachedToolDeployment::from(deployment_state().0));
    let lookup_started = Arc::new(tokio::sync::Notify::new());
    let release_lookup = Arc::new(tokio::sync::Notify::new());

    let lookup = tokio::spawn({
        let cache = cache.clone();
        let stale_snapshot = stale_snapshot.clone();
        let lookup_started = lookup_started.clone();
        let release_lookup = release_lookup.clone();
        async move {
            cache
                .get_or_insert(&key, move || async move {
                    lookup_started.notify_one();
                    release_lookup.notified().await;
                    Ok(Some(stale_snapshot))
                })
                .await
                .unwrap()
                .unwrap()
        }
    });
    lookup_started.notified().await;

    let mut invalidation = Box::pin(cache.invalidate_environment(environment_id));
    assert!(futures::poll!(invalidation.as_mut()).is_pending());
    assert!(cache.invalidation_guard.try_read().is_err());

    release_lookup.notify_one();
    let loaded_stale_snapshot = lookup.await.unwrap();
    assert!(Arc::ptr_eq(&loaded_stale_snapshot, &stale_snapshot));
    invalidation.await;

    let loaded_fresh_snapshot = cache
        .get_or_insert(&key, {
            let fresh_snapshot = fresh_snapshot.clone();
            move || async move { Ok(Some(fresh_snapshot)) }
        })
        .await
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(&loaded_fresh_snapshot, &fresh_snapshot));
}

#[test]
#[timeout("30s")]
async fn cancelled_tool_discovery_lookup_does_not_wedge_invalidation() {
    let cache = Arc::new(ToolDiscoveryCache::new(
        8,
        Duration::from_secs(60),
        Duration::from_secs(60),
    ));
    let environment_id = golem_common::model::environment::EnvironmentId::new();
    let key = (
        environment_id,
        ComponentId::new(),
        ComponentRevision::try_from(1_u64).unwrap(),
    );
    let stale_snapshot = Arc::new(CachedToolDeployment::from(deployment_state().0));
    let fresh_snapshot = Arc::new(CachedToolDeployment::from(deployment_state().0));
    let lookup_started = Arc::new(tokio::sync::Notify::new());
    let release_lookup = Arc::new(tokio::sync::Notify::new());

    let lookup = tokio::spawn({
        let cache = cache.clone();
        let lookup_started = lookup_started.clone();
        let release_lookup = release_lookup.clone();
        async move {
            cache
                .get_or_insert(&key, move || async move {
                    lookup_started.notify_one();
                    release_lookup.notified().await;
                    Ok(Some(stale_snapshot))
                })
                .await
        }
    });
    lookup_started.notified().await;
    lookup.abort();
    let cancellation = match lookup.await {
        Err(error) => error,
        Ok(_) => panic!("aborted lookup completed successfully"),
    };
    assert!(cancellation.is_cancelled());

    let mut invalidation = Box::pin(cache.invalidate_environment(environment_id));
    assert!(futures::poll!(invalidation.as_mut()).is_pending());
    assert!(cache.invalidation_guard.try_read().is_err());

    release_lookup.notify_one();
    invalidation.await;

    let loaded_fresh_snapshot = cache
        .get_or_insert(&key, {
            let fresh_snapshot = fresh_snapshot.clone();
            move || async move { Ok(Some(fresh_snapshot)) }
        })
        .await
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(&loaded_fresh_snapshot, &fresh_snapshot));
}

#[test]
#[timeout("30s")]
async fn tool_discovery_cache_retains_background_ttl_eviction() {
    let cache = ToolDiscoveryCache::new(8, Duration::from_millis(20), Duration::from_millis(5));
    let key = (
        golem_common::model::environment::EnvironmentId::new(),
        ComponentId::new(),
        ComponentRevision::try_from(1_u64).unwrap(),
    );
    let stale_snapshot = Arc::new(CachedToolDeployment::from(deployment_state().0));
    let fresh_snapshot = Arc::new(CachedToolDeployment::from(deployment_state().0));

    let loaded_stale_snapshot = cache
        .get_or_insert(&key, {
            let stale_snapshot = stale_snapshot.clone();
            move || async move { Ok(Some(stale_snapshot)) }
        })
        .await
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(&loaded_stale_snapshot, &stale_snapshot));

    tokio::time::sleep(Duration::from_millis(100)).await;

    let loaded_fresh_snapshot = cache
        .get_or_insert(&key, {
            let fresh_snapshot = fresh_snapshot.clone();
            move || async move { Ok(Some(fresh_snapshot)) }
        })
        .await
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(&loaded_fresh_snapshot, &fresh_snapshot));
}

type ExactKey = (EnvironmentId, DeploymentRevision);
type LiveKey = (EnvironmentId, ComponentId, ComponentRevision);
type DeploymentResponse = Result<Option<ToolDeploymentState>, RegistryServiceError>;

#[test]
async fn environment_owner_lookup_is_uncached_and_never_falls_back() {
    let registry = Arc::new(MockRegistryService::default());
    let service = registry.service();
    let id = EnvironmentId::new();
    let foreign = EnvironmentId::new();
    let identity = |environment_id, environment: &str| EnvironmentIdentity {
        environment_id,
        account_id: AccountId(uuid::Uuid::from_u128(91)),
        account_email: "owner@example.com".into(),
        application_id: ApplicationId(uuid::Uuid::from_u128(92)),
        application_name: "app".try_into().unwrap(),
        environment_name: environment.try_into().unwrap(),
    };
    registry
        .owners
        .lock()
        .unwrap()
        .insert(id, identity(id, "old"));
    registry
        .owners
        .lock()
        .unwrap()
        .insert(foreign, identity(foreign, "foreign"));
    assert_eq!(
        service.get_environment_owner(id).await.unwrap(),
        Some(identity(id, "old").owner_pattern())
    );
    registry
        .owners
        .lock()
        .unwrap()
        .insert(id, identity(id, "new"));
    assert_eq!(
        service.get_environment_owner(id).await.unwrap(),
        Some(identity(id, "new").owner_pattern())
    );
    assert_eq!(
        service.get_environment_owner(foreign).await.unwrap(),
        Some(identity(foreign, "foreign").owner_pattern())
    );
    registry.owners.lock().unwrap().remove(&id);
    assert_eq!(service.get_environment_owner(id).await.unwrap(), None);
    registry
        .owner_errors
        .lock()
        .unwrap()
        .push_back(RegistryServiceError::InternalServerError(
            "temporary outage".into(),
        ));
    assert!(service.get_environment_owner(foreign).await.is_err());
    assert_eq!(
        service.get_environment_owner(foreign).await.unwrap(),
        Some(identity(foreign, "foreign").owner_pattern())
    );
    assert_eq!(
        *registry.owner_calls.lock().unwrap(),
        vec![id, id, foreign, id, foreign, foreign]
    );
}

#[derive(Default)]
struct MockRegistryService {
    owners: std::sync::Mutex<HashMap<EnvironmentId, EnvironmentIdentity>>,
    owner_errors: std::sync::Mutex<VecDeque<RegistryServiceError>>,
    owner_calls: std::sync::Mutex<Vec<EnvironmentId>>,
    exact: std::sync::Mutex<HashMap<ExactKey, VecDeque<DeploymentResponse>>>,
    live: std::sync::Mutex<HashMap<LiveKey, Option<ToolDeploymentState>>>,
    current: std::sync::Mutex<HashMap<EnvironmentId, ToolDeploymentState>>,
    mcp_observation: std::sync::Mutex<
        Option<
            Result<
                golem_service_base::model::mcp_import::McpImportObservation,
                RegistryServiceError,
            >,
        >,
    >,
    mcp_auth: std::sync::Mutex<Vec<AuthCtx>>,
    tool_type_id: std::sync::Mutex<Option<golem_common::model::type_id::TypeId>>,
    exact_calls: std::sync::Mutex<Vec<ExactKey>>,
    live_calls: std::sync::Mutex<Vec<LiveKey>>,
    exact_gate: std::sync::Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    environment_gate:
        std::sync::Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
}

impl MockRegistryService {
    fn service(self: &Arc<Self>) -> Arc<GrpcEnvironmentStateService> {
        Arc::new(GrpcEnvironmentStateService::new(
            self.clone(),
            32,
            Duration::from_secs(60),
            Duration::from_secs(60),
        ))
    }

    fn script_exact(&self, key: ExactKey, responses: impl IntoIterator<Item = DeploymentResponse>) {
        self.exact
            .lock()
            .unwrap()
            .insert(key, responses.into_iter().collect());
    }
}

#[async_trait::async_trait]
impl RegistryService for MockRegistryService {
    async fn resolve_tool_type_id(
        &self,
        _: EnvironmentId,
        _: &ToolName,
    ) -> Result<Option<golem_common::model::type_id::TypeId>, RegistryServiceError> {
        Ok(*self.tool_type_id.lock().unwrap())
    }

    async fn get_environment_owner(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<EnvironmentIdentity, RegistryServiceError> {
        self.owner_calls.lock().unwrap().push(environment_id);
        if let Some(error) = self.owner_errors.lock().unwrap().pop_front() {
            return Err(error);
        }
        self.owners
            .lock()
            .unwrap()
            .get(&environment_id)
            .cloned()
            .ok_or_else(|| RegistryServiceError::NotFound("environment unavailable".into()))
    }

    async fn resolve_mcp_import(
        &self,
        _: &golem_common::model::mcp_import::McpImportSource,
        auth: &AuthCtx,
        _: bool,
    ) -> Result<golem_service_base::model::mcp_import::McpImportObservation, RegistryServiceError>
    {
        self.mcp_auth.lock().unwrap().push(auth.clone());
        self.mcp_observation
            .lock()
            .unwrap()
            .clone()
            .expect("unexpected MCP discovery")
    }
    async fn get_mcp_runtime_credential(
        &self,
        _: &golem_common::model::mcp_import::McpImportSource,
        _: &AuthCtx,
    ) -> Result<golem_service_base::clients::registry::McpRuntimeCredential, RegistryServiceError>
    {
        panic!("unexpected MCP credential request")
    }
    async fn report_mcp_resource_unauthorized(
        &self,
        _: &golem_common::model::mcp_import::McpImportSource,
        _: &AuthCtx,
        _: Option<uuid::Uuid>,
    ) -> Result<(), RegistryServiceError> {
        panic!("unexpected MCP feedback")
    }
    async fn authenticate_token(&self, _: &TokenSecret) -> Result<AuthCtx, RegistryServiceError> {
        unimplemented!()
    }
    async fn get_resource_limits(
        &self,
        _: AccountId,
        _metering: golem_service_base::clients::registry::ResourceUsageMetering,
    ) -> Result<ResourceLimits, RegistryServiceError> {
        unimplemented!()
    }
    async fn update_worker_connection_limit(
        &self,
        _: AccountId,
        _: &golem_common::model::AgentId,
        _: bool,
    ) -> Result<(), RegistryServiceError> {
        unimplemented!()
    }
    async fn batch_update_resource_usage(
        &self,
        _: HashMap<AccountId, ResourceUsageUpdate>,
    ) -> Result<AccountResourceLimits, RegistryServiceError> {
        unimplemented!()
    }
    async fn download_component(
        &self,
        _: ComponentId,
        _: ComponentRevision,
    ) -> Result<Vec<u8>, RegistryServiceError> {
        unimplemented!()
    }
    async fn get_component_metadata(
        &self,
        _: ComponentId,
        _: ComponentRevision,
    ) -> Result<Component, RegistryServiceError> {
        unimplemented!()
    }
    async fn get_deployed_component_metadata(
        &self,
        _: ComponentId,
    ) -> Result<Component, RegistryServiceError> {
        unimplemented!()
    }
    async fn get_all_deployed_component_revisions(
        &self,
        _: ComponentId,
    ) -> Result<Vec<Component>, RegistryServiceError> {
        unimplemented!()
    }
    async fn resolve_component(
        &self,
        _: AccountId,
        _: ApplicationId,
        _: EnvironmentId,
        _: &str,
    ) -> Result<Component, RegistryServiceError> {
        unimplemented!()
    }
    async fn get_all_agent_types(
        &self,
        _: EnvironmentId,
        _: ComponentId,
        _: ComponentRevision,
    ) -> Result<Vec<RegisteredAgentType>, RegistryServiceError> {
        unimplemented!()
    }
    async fn get_agent_type(
        &self,
        _: EnvironmentId,
        _: ComponentId,
        _: ComponentRevision,
        _: &AgentTypeName,
    ) -> Result<RegisteredAgentType, RegistryServiceError> {
        unimplemented!()
    }
    async fn get_tool_deployment_state(
        &self,
        environment_id: EnvironmentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
    ) -> Result<Option<ToolDeploymentState>, RegistryServiceError> {
        let key = (environment_id, component_id, component_revision);
        self.live_calls.lock().unwrap().push(key);
        Ok(self.live.lock().unwrap().get(&key).cloned().flatten())
    }
    async fn get_tool_deployment_state_at_revision(
        &self,
        environment_id: EnvironmentId,
        deployment_revision: DeploymentRevision,
    ) -> Result<Option<ToolDeploymentState>, RegistryServiceError> {
        let key = (environment_id, deployment_revision);
        self.exact_calls.lock().unwrap().push(key);
        let gate = self.exact_gate.lock().unwrap().clone();
        if let Some((started, release)) = gate {
            started.notify_one();
            release.notified().await;
        }
        self.exact
            .lock()
            .unwrap()
            .get_mut(&key)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| panic!("unexpected exact lookup: {key:?}"))
    }
    async fn resolve_agent_type_by_names(
        &self,
        _: &ApplicationName,
        _: &golem_common::model::environment::EnvironmentName,
        _: &AgentTypeName,
        _: Option<DeploymentRevision>,
        _: Option<&str>,
        _: &AuthCtx,
    ) -> Result<ResolvedAgentType, RegistryServiceError> {
        unimplemented!()
    }
    async fn get_active_routes_for_domain(
        &self,
        _: &Domain,
    ) -> Result<CompiledRoutes, RegistryServiceError> {
        unimplemented!()
    }
    async fn get_active_compiled_mcps_for_domain(
        &self,
        _: &Domain,
    ) -> Result<CompiledMcp, RegistryServiceError> {
        unimplemented!()
    }
    async fn get_current_environment_state(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<EnvironmentState, RegistryServiceError> {
        let gate = self.environment_gate.lock().unwrap().clone();
        if let Some((started, release)) = gate {
            started.notify_one();
            release.notified().await;
        }
        let agent_type_name = AgentTypeName("Router".to_string());
        Ok(EnvironmentState {
            agent_deployment_details: HashMap::from([(
                agent_type_name.clone(),
                golem_service_base::model::AgentDeploymentDetails {
                    agent_type_name,
                    webhook_prefix_authority_and_path: Some("router.example/callback".to_string()),
                },
            )]),
            agent_secrets: HashMap::new(),
            retry_policies: Vec::new(),
            tool_deployment: self.current.lock().unwrap().get(&environment_id).cloned(),
        })
    }
    async fn get_agent_secret_revision(
        &self,
        _: EnvironmentId,
        _: golem_common::model::agent_secret::AgentSecretOwner,
        _: AgentSecretId,
        _: CanonicalAgentSecretPath,
        _: golem_common::model::agent_secret::AgentSecretRevisionSelector,
        _: golem_common::model::agent_secret::AgentSecretReadMode,
    ) -> Result<Option<AgentSecret>, RegistryServiceError> {
        unimplemented!()
    }
    async fn get_resource_definition_by_id(
        &self,
        _: ResourceDefinitionId,
    ) -> Result<ResourceDefinition, RegistryServiceError> {
        unimplemented!()
    }
    async fn get_resource_definition_by_name(
        &self,
        _: EnvironmentId,
        _: ResourceName,
    ) -> Result<ResourceDefinition, RegistryServiceError> {
        unimplemented!()
    }
    async fn subscribe_registry_invalidations(
        &self,
        _: Option<u64>,
    ) -> Result<
        std::pin::Pin<
            Box<
                dyn futures::Stream<
                        Item = Result<
                            golem_common::model::agent::RegistryInvalidationEvent,
                            RegistryServiceError,
                        >,
                    > + Send,
            >,
        >,
        RegistryServiceError,
    > {
        unimplemented!()
    }
    async fn run_registry_invalidation_event_subscriber(
        &self,
        _: &'static str,
        _: Option<tokio_util::sync::CancellationToken>,
        _: Arc<dyn RegistryInvalidationHandler>,
    ) {
        unimplemented!()
    }
}

#[test]
#[timeout("30s")]
async fn exact_revision_service_keys_results_and_error_classification() {
    let registry = Arc::new(MockRegistryService::default());
    let env_cedar = EnvironmentId::new();
    let env_orchid = EnvironmentId::new();
    let revision_17 = DeploymentRevision::try_from(17_u64).unwrap();
    let revision_43 = DeploymentRevision::try_from(43_u64).unwrap();
    let revision_89 = DeploymentRevision::try_from(89_u64).unwrap();
    registry.script_exact(
        (env_cedar, revision_17),
        [Ok(Some(empty_deployment(revision_17)))],
    );
    registry.script_exact(
        (env_orchid, revision_17),
        [Ok(Some(empty_deployment(revision_17)))],
    );
    registry.script_exact(
        (env_cedar, revision_43),
        [Ok(Some(empty_deployment(revision_43)))],
    );
    registry.script_exact((env_orchid, revision_43), [Ok(None)]);
    registry.script_exact(
        (env_cedar, revision_89),
        [
            Err(RegistryServiceError::InternalServerError(
                "temporary".to_string(),
            )),
            Ok(Some(empty_deployment(revision_89))),
        ],
    );
    let service = registry.service();

    for (environment, revision) in [
        (env_cedar, revision_17),
        (env_orchid, revision_17),
        (env_cedar, revision_43),
    ] {
        let state = service
            .get_tool_deployment_state_at_revision(environment, revision)
            .await
            .unwrap();
        assert_eq!(state.deployment_revision, revision);
        assert!(
            state.registered_tools.is_empty(),
            "valid empty state must be returned"
        );
    }
    assert!(matches!(
        service
            .get_tool_deployment_state_at_revision(env_orchid, revision_43)
            .await,
        Err(ToolDiscoveryError::MissingDeploymentRevision {
            environment_id,
            deployment_revision
        }) if environment_id == env_orchid && deployment_revision == revision_43
    ));
    assert!(matches!(
        service
            .get_tool_deployment_state_at_revision(env_cedar, revision_89)
            .await,
        Err(ToolDiscoveryError::Retrieval(_))
    ));
    assert_eq!(
        service
            .get_tool_deployment_state_at_revision(env_cedar, revision_89)
            .await
            .unwrap()
            .deployment_revision,
        revision_89
    );
    assert_eq!(
        *registry.exact_calls.lock().unwrap(),
        vec![
            (env_cedar, revision_17),
            (env_orchid, revision_17),
            (env_cedar, revision_43),
            (env_orchid, revision_43),
            (env_cedar, revision_89),
            (env_cedar, revision_89),
        ]
    );
}

#[test]
#[timeout("30s")]
async fn exact_revision_service_rejects_a_response_for_another_revision() {
    let registry = Arc::new(MockRegistryService::default());
    let environment = EnvironmentId::new();
    let requested_revision = DeploymentRevision::try_from(17_u64).unwrap();
    let returned_revision = DeploymentRevision::try_from(43_u64).unwrap();
    registry.script_exact(
        (environment, requested_revision),
        [
            Ok(Some(empty_deployment(returned_revision))),
            Ok(Some(empty_deployment(requested_revision))),
        ],
    );
    let service = registry.service();

    let result = service
        .get_tool_deployment_state_at_revision(environment, requested_revision)
        .await;

    assert!(
        matches!(result, Err(ToolDiscoveryError::InconsistentSnapshot { .. })),
        "an exact-revision lookup must not accept state for a different revision: {result:?}"
    );
    assert_eq!(
        service
            .get_tool_deployment_state_at_revision(environment, requested_revision)
            .await
            .unwrap()
            .deployment_revision,
        requested_revision
    );
    assert_eq!(registry.exact_calls.lock().unwrap().len(), 2);
}

#[test]
#[timeout("30s")]
async fn accepted_parent_retains_nested_names_but_fresh_callee_uses_current_declaration() {
    let registry = Arc::new(MockRegistryService::default());
    let service = registry.service();
    let consumer = EnvironmentIdentity {
        environment_id: EnvironmentId::new(),
        application_id: ApplicationId::new(),
        account_id: AccountId::new(),
        account_email: AccountEmail::new("consumer@example.com"),
        application_name: ApplicationName("app".into()),
        environment_name: "test".try_into().unwrap(),
    };
    let auth = AuthCtx::system();
    let parent_name = ToolName::try_from("alpha").unwrap();
    let callee_name = ToolName::try_from("beta").unwrap();
    let replacement_name = ToolName::try_from("unbound").unwrap();
    let (mut original, _, _) = deployment_state();
    original
        .registered_tools
        .get_mut(&parent_name)
        .unwrap()
        .registration
        .configuration
        .tools = BTreeSet::from([callee_name.clone()]);
    registry
        .current
        .lock()
        .unwrap()
        .insert(consumer.environment_id, original.clone());
    let original_state = service
        .get_current_tool_deployment_state(consumer.environment_id)
        .await
        .unwrap()
        .unwrap();
    let (_, ToolActivationOutcome::Ready(parent)) = service
        .resolve_fresh_tool_activation(&original_state, &consumer, &parent_name, &auth)
        .await
        .unwrap()
    else {
        panic!("parent activation missing")
    };
    let recorded_parent = golem_common::serialization::serialize(&*parent).unwrap();

    let mut current = original.clone();
    let current_revision = DeploymentRevision::try_from(2_u64).unwrap();
    current.deployment_revision = current_revision;
    for registered in current.registered_tools.values_mut() {
        registered.registration.deployment_revision = current_revision;
    }
    for chain in current.tool_declaration_middleware_chains.values_mut() {
        chain.deployment_revision = current_revision;
    }
    current
        .registered_tools
        .get_mut(&parent_name)
        .unwrap()
        .registration
        .configuration
        .tools = BTreeSet::from([replacement_name.clone()]);
    let callee = current.registered_tools.get_mut(&callee_name).unwrap();
    callee.declaration_revision =
        golem_common::model::tool::ToolDeclarationRevision::try_from(9_u64).unwrap();
    let current_source = ToolSource::Host {
        host_tool_id: HostToolId::try_from("current-beta".to_string()).unwrap(),
        implementation_version: "2".to_string(),
    };
    callee.registration.source = current_source.clone();
    let current_parameters = NormalizedJsonValue::new(serde_json::json!({"deployment": "current"}));
    callee.registration.configuration.binding.parameters = current_parameters.clone();
    registry
        .current
        .lock()
        .unwrap()
        .insert(consumer.environment_id, current);
    service
        .invalidate_environment(consumer.environment_id)
        .await;
    let current_state = service
        .get_current_tool_deployment_state(consumer.environment_id)
        .await
        .unwrap()
        .unwrap();

    let accepted_parent: ToolActivationSnapshot =
        golem_common::serialization::deserialize(&recorded_parent).unwrap();
    assert_eq!(
        accepted_parent.registered_tool().configuration.tools,
        BTreeSet::from([callee_name.clone()])
    );
    assert_eq!(
        accepted_parent.binding().deployment_revision,
        original.deployment_revision
    );
    assert_eq!(
        current_state.registered_tools[&parent_name]
            .registration
            .configuration
            .tools,
        BTreeSet::from([replacement_name])
    );
    let nested_name = accepted_parent
        .registered_tool()
        .configuration
        .tools
        .iter()
        .next()
        .unwrap();
    let (_, ToolActivationOutcome::Ready(callee)) = service
        .resolve_fresh_tool_activation(&current_state, &consumer, nested_name, &auth)
        .await
        .unwrap()
    else {
        panic!("callee activation missing")
    };
    assert_eq!(callee.binding().deployment_revision, current_revision);
    assert_eq!(
        callee.declaration_revision,
        golem_common::model::tool::ToolDeclarationRevision::try_from(9_u64).unwrap()
    );
    assert_eq!(callee.registered_tool().source, current_source);
    assert_eq!(callee.binding().parameters, current_parameters);
    assert_ne!(
        callee.registered_tool().source,
        original.registered_tools[&callee_name].registration.source
    );
}

#[test]
async fn admitted_start_resolves_at_its_revision_while_current_cache_is_stale() {
    let registry = Arc::new(MockRegistryService::default());
    let service = registry.service();
    let consumer = EnvironmentIdentity {
        environment_id: EnvironmentId::new(),
        application_id: ApplicationId::new(),
        account_id: AccountId::new(),
        account_email: AccountEmail::new("consumer@example.com"),
        application_name: ApplicationName("app".into()),
        environment_name: "test".try_into().unwrap(),
    };
    let auth = AuthCtx::system();
    let tool_name = ToolName::try_from("beta").unwrap();
    let (original, _, _) = deployment_state();
    registry
        .current
        .lock()
        .unwrap()
        .insert(consumer.environment_id, original.clone());
    let stale = service
        .get_current_tool_deployment_state(consumer.environment_id)
        .await
        .unwrap()
        .unwrap();

    let mut current = original.clone();
    let current_revision = DeploymentRevision::try_from(2_u64).unwrap();
    current.deployment_revision = current_revision;
    for registered in current.registered_tools.values_mut() {
        registered.registration.deployment_revision = current_revision;
    }
    for chain in current.tool_declaration_middleware_chains.values_mut() {
        chain.deployment_revision = current_revision;
    }
    registry
        .current
        .lock()
        .unwrap()
        .insert(consumer.environment_id, current.clone());
    registry.script_exact(
        (consumer.environment_id, current_revision),
        [Ok(Some(current.clone()))],
    );
    let (_, ToolActivationOutcome::Ready(admitted)) = service
        .resolve_fresh_tool_activation(&current, &consumer, &tool_name, &auth)
        .await
        .unwrap()
    else {
        panic!("admitted activation missing")
    };

    let cached = service
        .get_current_tool_deployment_state(consumer.environment_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cached.deployment_revision, stale.deployment_revision);
    let (_, ToolActivationOutcome::Ready(from_stale)) = service
        .resolve_fresh_tool_activation(&cached, &consumer, &tool_name, &auth)
        .await
        .unwrap()
    else {
        panic!("stale activation missing")
    };
    assert_ne!(from_stale, admitted);

    let pinned = service
        .get_tool_deployment_state_at_revision(
            consumer.environment_id,
            admitted.registered_tool().deployment_revision,
        )
        .await
        .unwrap();
    let (_, ToolActivationOutcome::Ready(from_pinned)) = service
        .resolve_fresh_tool_activation(&pinned, &consumer, &tool_name, &auth)
        .await
        .unwrap()
    else {
        panic!("pinned activation missing")
    };
    assert_eq!(from_pinned, admitted);
    assert_eq!(
        registry.exact_calls.lock().unwrap().as_slice(),
        &[(consumer.environment_id, current_revision)]
    );
}

#[test]
async fn fresh_tool_admission_pins_native_and_dynamic_registry_identity() {
    use golem_common::model::environment::EnvironmentName;
    use golem_common::model::mcp_import::{McpImport, McpImportSource};
    use golem_mcp_import::tool::{Limits, ProjectedTool};
    use golem_service_base::model::mcp_import::McpImportObservation;

    let registry = Arc::new(MockRegistryService::default());
    let service = registry.service();
    let consumer = EnvironmentIdentity {
        environment_id: EnvironmentId::new(),
        application_id: ApplicationId::new(),
        account_id: AccountId::new(),
        account_email: AccountEmail::new("consumer@example.com"),
        application_name: ApplicationName("app".into()),
        environment_name: EnvironmentName::try_from("test").unwrap(),
    };
    let (mut deployment, _, _) = deployment_state();
    let name = ToolName::try_from("alpha").unwrap();
    let native = ToolSource::Host {
        host_tool_id: HostToolId::try_from("native".to_string()).unwrap(),
        implementation_version: "1".into(),
    };
    deployment
        .registered_tools
        .get_mut(&name)
        .unwrap()
        .registration
        .source = native.clone();
    deployment.mcp_imports.push(McpImport {
        url: "https://upstream.example/mcp".into(),
        auth: None,
        security_scheme: None,
        prefix: None,
        include: None,
        exclude: None,
        version: None,
        initial_card: None,
        issued_initial_card: None,
    });
    let auth = AuthCtx::system();
    let (type_id, activation) = service
        .resolve_fresh_tool_activation(&deployment, &consumer, &name, &auth)
        .await
        .unwrap();
    assert_eq!(type_id, deployment.registered_tools[&name].type_id);
    let ToolActivationOutcome::Ready(activation) = activation else {
        panic!("native activation missing")
    };
    assert_eq!(activation.registered_tool.source, native);
    assert!(registry.mcp_auth.lock().unwrap().is_empty());
    deployment.tool_bindings.clear();
    assert!(matches!(
        service
            .resolve_fresh_tool_activation(&deployment, &consumer, &name, &auth)
            .await
            .unwrap()
            .1,
        ToolActivationOutcome::Ready(_)
    ));
    assert!(registry.mcp_auth.lock().unwrap().is_empty());

    deployment.registered_tools.clear();
    let projected = ProjectedTool::new(&serde_json::json!({
        "name": "remote", "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
    }), "alpha", Limits::default()).unwrap();
    *registry.mcp_observation.lock().unwrap() = Some(Ok(McpImportObservation {
        source: McpImportSource {
            environment_id: consumer.environment_id,
            deployment_revision: deployment.deployment_revision,
            import_index: 0,
            upstream_tool_name: String::new(),
        },
        protocol_version: "2025-06-18".into(),
        tools: vec![projected],
        diagnostics: vec![],
    }));
    let stable_id = 77u32.try_into().unwrap();
    *registry.tool_type_id.lock().unwrap() = Some(stable_id);
    let (type_id, activation) = service
        .resolve_fresh_tool_activation(&deployment, &consumer, &name, &auth)
        .await
        .unwrap();
    assert_eq!(type_id, stable_id);
    let ToolActivationOutcome::Ready(activation) = activation else {
        panic!("MCP activation missing")
    };
    assert_eq!(activation.binding.account_id, consumer.account_id);
    assert_eq!(activation.binding.account_email, consumer.account_email);
    assert_eq!(activation.binding.owner, ToolBindingOwner::Declaration);
    assert_eq!(
        activation.mcp_import.unwrap().source.upstream_tool_name,
        "remote"
    );
    assert_eq!(*registry.mcp_auth.lock().unwrap(), vec![auth.clone()]);
    *registry.tool_type_id.lock().unwrap() = None;
    assert!(
        service
            .resolve_fresh_tool_activation(&deployment, &consumer, &name, &auth)
            .await
            .is_err()
    );
    *registry.mcp_observation.lock().unwrap() =
        Some(Err(RegistryServiceError::Unauthorized("denied".into())));
    assert!(matches!(
        service
            .resolve_fresh_tool_activation(&deployment, &consumer, &name, &auth)
            .await,
        Err(ToolDiscoveryError::Mcp(RegistryServiceError::Unauthorized(
            _
        )))
    ));
}

#[test]
#[timeout("30s")]
async fn environment_state_survives_initial_caller_cancellation() {
    let registry = Arc::new(MockRegistryService::default());
    let environment = EnvironmentId::new();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *registry.environment_gate.lock().unwrap() = Some((started.clone(), release.clone()));
    let service = registry.service();
    let initial = tokio::spawn({
        let service = service.clone();
        async move { service.get_agent_secrets(environment).await }
    });
    started.notified().await;
    initial.abort();
    assert!(initial.await.unwrap_err().is_cancelled());
    release.notify_one();

    let deployment = service
        .get_agent_deployment(environment, &AgentTypeName("Router".to_string()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        deployment.webhook_prefix_authority_and_path.as_deref(),
        Some("router.example/callback")
    );
}

#[test]
#[timeout("30s")]
async fn exact_revision_service_coalesces_and_survives_initial_caller_cancellation() {
    let registry = Arc::new(MockRegistryService::default());
    let environment = EnvironmentId::new();
    let revision = DeploymentRevision::try_from(137_u64).unwrap();
    registry.script_exact(
        (environment, revision),
        [Ok(Some(empty_deployment(revision)))],
    );
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *registry.exact_gate.lock().unwrap() = Some((started.clone(), release.clone()));
    let service = registry.service();

    let initial = tokio::spawn({
        let service = service.clone();
        async move {
            service
                .get_tool_deployment_state_at_revision(environment, revision)
                .await
        }
    });
    started.notified().await;
    let followers = (0..6)
        .map(|_| {
            let service = service.clone();
            tokio::spawn(async move {
                service
                    .get_tool_deployment_state_at_revision(environment, revision)
                    .await
                    .unwrap()
            })
        })
        .collect::<Vec<_>>();
    tokio::task::yield_now().await;
    initial.abort();
    assert!(initial.await.unwrap_err().is_cancelled());
    release.notify_one();
    let states = futures::future::join_all(followers)
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect::<Vec<_>>();

    assert_eq!(
        registry.exact_calls.lock().unwrap().as_slice(),
        &[(environment, revision)]
    );
    assert!(
        states
            .iter()
            .all(|state| state.deployment_revision == revision)
    );
    assert!(
        states
            .windows(2)
            .all(|states| Arc::ptr_eq(&states[0], &states[1]))
    );
}

#[test]
#[timeout("30s")]
async fn invalidation_refreshes_live_state_but_preserves_exact_state() {
    let registry = Arc::new(MockRegistryService::default());
    let environment = EnvironmentId::new();
    let component = ComponentId::new();
    let component_revision = ComponentRevision::try_from(23_u64).unwrap();
    let revision_n = DeploymentRevision::try_from(211_u64).unwrap();
    let revision_next = DeploymentRevision::try_from(223_u64).unwrap();
    let live_key = (environment, component, component_revision);
    registry
        .live
        .lock()
        .unwrap()
        .insert(live_key, Some(empty_deployment(revision_n)));
    registry.script_exact(
        (environment, revision_n),
        [Ok(Some(empty_deployment(revision_n)))],
    );
    let service = registry.service();

    assert_eq!(
        service
            .get_live_tool_deployment_state(environment, component, component_revision)
            .await
            .unwrap()
            .unwrap()
            .deployment_revision,
        revision_n
    );
    let exact_n = service
        .get_tool_deployment_state_at_revision(environment, revision_n)
        .await
        .unwrap();
    registry
        .live
        .lock()
        .unwrap()
        .insert(live_key, Some(empty_deployment(revision_next)));
    service.invalidate_environment(environment).await;
    assert_eq!(
        service
            .get_live_tool_deployment_state(environment, component, component_revision)
            .await
            .unwrap()
            .unwrap()
            .deployment_revision,
        revision_next
    );
    service.invalidate_all().await;
    let exact_after_both_invalidations = service
        .get_tool_deployment_state_at_revision(environment, revision_n)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&exact_n, &exact_after_both_invalidations));
    assert_eq!(
        registry.live_calls.lock().unwrap().as_slice(),
        &[live_key, live_key]
    );
    assert_eq!(
        registry.exact_calls.lock().unwrap().as_slice(),
        &[(environment, revision_n)]
    );

    registry.script_exact(
        (environment, revision_n),
        [Ok(Some(empty_deployment(revision_n)))],
    );
    let cold_service = registry.service();
    assert_eq!(
        cold_service
            .get_tool_deployment_state_at_revision(environment, revision_n)
            .await
            .unwrap()
            .deployment_revision,
        revision_n
    );
    assert_eq!(registry.exact_calls.lock().unwrap().len(), 2);
}

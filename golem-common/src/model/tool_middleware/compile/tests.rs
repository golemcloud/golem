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
    CompiledToolMiddlewareChains, compile_discovered_tool_middleware_chain,
    compile_tool_middleware_chain, compile_tool_middleware_chains, effective_installations,
    synthesize_effective_definition,
};
use crate::model::agent::AgentTypeName;
use crate::model::agent_secret::CanonicalAgentSecretPath;
use crate::model::component::ComponentRevision;
use crate::model::deployment::DeploymentRevision;
use crate::model::json::NormalizedJsonValue;
use crate::model::tool::{
    CompiledToolBinding, SecretKeyScope, ToolBindingInput, ToolFilesystemAccess, ToolName,
    ToolRegistration, ToolSource,
};
use crate::model::tool_middleware::{
    RegisteredToolMiddleware, ToolMiddlewareInstallation, ToolMiddlewareMergeMode,
    ToolMiddlewareName, ToolMiddlewareSource,
};
use crate::schema::tool::compatibility::ToolCompatibilityMode;
use crate::schema::tool::{
    CommandBody, CommandIndex, CommandNode, CommandTree, Doc, ErrorCase, ErrorKind, Globals,
    MonomorphicToolMiddlewareScope, Positionals, Tool, ToolMiddleware, ToolMiddlewareScope,
};
use crate::schema::{NamedFieldType, SchemaGraph, SchemaType, SchemaTypeDef, TypeId};
use std::collections::BTreeMap;
use test_r::test;

fn error(name: &str, kind: ErrorKind, exit_code: u8, payload: SchemaType) -> ErrorCase {
    ErrorCase {
        name: name.to_string(),
        doc: Doc::default(),
        kind,
        exit_code,
        payload: Some(payload),
    }
}

fn tool(name: &str, error: ErrorCase, schema: SchemaGraph) -> Tool {
    Tool {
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
                body: Some(CommandBody {
                    prompt_hint: None,
                    resource_read: None,
                    positionals: Positionals::default(),
                    options: Vec::new(),
                    flags: Vec::new(),
                    constraints: Vec::new(),
                    stdin: None,
                    stdout: None,
                    stderr: None,
                    result: None,
                    errors: vec![error],
                    annotations: None,
                }),
            }],
        },
        schema,
    }
}

fn recursive_graph(id: &str, field_type: SchemaType) -> SchemaGraph {
    SchemaGraph {
        defs: vec![SchemaTypeDef {
            id: TypeId::new(id),
            name: None,
            body: SchemaType::record(vec![NamedFieldType {
                name: "value".to_string(),
                body: field_type,
                metadata: Default::default(),
            }]),
        }],
        root: SchemaType::ref_to(TypeId::new(id)),
    }
}

fn empty_error(name: &str) -> ErrorCase {
    ErrorCase {
        name: name.to_string(),
        doc: Doc::default(),
        kind: ErrorKind::RuntimeError,
        exit_code: 1,
        payload: None,
    }
}

fn command(name: &str, errors: Vec<ErrorCase>) -> CommandNode {
    CommandNode {
        name: name.to_string(),
        aliases: Vec::new(),
        doc: Doc::default(),
        http: None,
        globals: Globals::default(),
        subcommands: Vec::new(),
        body: Some(CommandBody {
            prompt_hint: None,
            resource_read: None,
            positionals: Positionals::default(),
            options: Vec::new(),
            flags: Vec::new(),
            constraints: Vec::new(),
            stdin: None,
            stdout: None,
            stderr: None,
            result: None,
            errors,
            annotations: None,
        }),
    }
}

fn simple_tool(name: &str) -> Tool {
    Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree {
            nodes: vec![command(name, Vec::new())],
        },
        schema: SchemaGraph::empty(),
    }
}

fn parameter_schema() -> SchemaGraph {
    SchemaGraph::anonymous(SchemaType::record(vec![NamedFieldType {
        name: "value".to_string(),
        body: SchemaType::s32(),
        metadata: Default::default(),
    }]))
}

fn installation(name: &str, value: i32) -> ToolMiddlewareInstallation {
    ToolMiddlewareInstallation {
        name: ToolMiddlewareName::try_from(name).unwrap(),
        version: Some("2.0.0".to_string()),
        parameters: NormalizedJsonValue::new(serde_json::json!({ "value": value })),
        account: Some("middleware@example.com".into()),
        secret_keys_readable: None,
        secret_keys_revealable: None,
        filesystem_access: ToolFilesystemAccess::Denied,
    }
}

fn registered_middleware(name: &str, scope: ToolMiddlewareScope) -> RegisteredToolMiddleware {
    RegisteredToolMiddleware {
        deployment_revision: DeploymentRevision::INITIAL,
        release_id: None,
        definition: ToolMiddleware {
            name: name.to_string(),
            version: "2.0.0".to_string(),
            aliases: Vec::new(),
            doc: Doc::default(),
            skip_on_cache_hit: false,
            parameter_schema: parameter_schema(),
            scope,
        },
        provision: Default::default(),
        source: ToolMiddlewareSource::Component {
            component_id: Default::default(),
            component_revision: ComponentRevision::INITIAL,
            component_name: "middleware:component".try_into().unwrap(),
        },
        owner_account_id: Default::default(),
        owner_account_email: "middleware@example.com".into(),
        metadata_version: "pinned-metadata".to_string(),
        metadata_digest: Default::default(),
    }
}

struct CompilerFixture {
    tool: ToolRegistration,
    binding: CompiledToolBinding,
    tool_name: ToolName,
}

impl CompilerFixture {
    fn new() -> Self {
        let definition = simple_tool("leaf");
        let source = ToolSource::Component {
            component_id: Default::default(),
            component_revision: ComponentRevision::INITIAL,
            component_name: "tool:component".try_into().unwrap(),
        };
        let agent: AgentTypeName = "agent".parse().unwrap();
        let tool_name = ToolName::try_from("leaf").unwrap();
        Self {
            tool: ToolRegistration {
                shell: false,
                name: tool_name.clone(),
                deployment_revision: DeploymentRevision::INITIAL,
                release_id: None,
                definition,
                configuration: crate::model::tool::ToolDeclarationConfig {
                    tools: Default::default(),
                    provision: Default::default(),
                    binding: Default::default(),
                    initial_permissions: Default::default(),
                },
                source: source.clone(),
                owner_account_id: Default::default(),
                owner_account_email: "tool@example.com".into(),
                metadata_version: "tool-metadata".to_string(),
                metadata_digest: Default::default(),
                initial_card: None,
            },
            binding: CompiledToolBinding {
                deployment_revision: DeploymentRevision::INITIAL,
                release_id: None,
                owner: crate::model::tool::ToolBindingOwner::AgentType {
                    agent_type_name: agent.clone(),
                },
                tool_name: tool_name.clone(),
                version: "1.0.0".to_string(),
                metadata_version: "tool-metadata".to_string(),
                metadata_digest: Default::default(),
                account_id: Default::default(),
                account_email: "tool@example.com".into(),
                parameters: NormalizedJsonValue::new(serde_json::Value::Null),
                config_keys_readable: Default::default(),
                secret_keys_readable: Default::default(),
                secret_keys_revealable: Default::default(),
                filesystem_access: ToolFilesystemAccess::Denied,
                source,
                shell: false,
            },
            tool_name,
        }
    }

    fn compile(
        &self,
        registrations: &[RegisteredToolMiddleware],
        environment_wide: &[ToolMiddlewareInstallation],
        environment: &BTreeMap<ToolName, ToolBindingInput>,
        owner: &BTreeMap<AgentTypeName, BTreeMap<ToolName, ToolBindingInput>>,
        mode: ToolCompatibilityMode,
    ) -> super::CompiledToolMiddlewareChains {
        compile_tool_middleware_chains(
            DeploymentRevision::INITIAL,
            std::slice::from_ref(&self.tool),
            std::slice::from_ref(&self.binding),
            registrations,
            environment_wide,
            environment,
            owner,
            &BTreeMap::new(),
            &BTreeMap::new(),
            mode,
        )
    }
}

#[test]
fn package_tool_alias_applies_only_to_bound_same_package_occurrences() {
    use crate::model::component::{ComponentId, ComponentPackageMetadata};

    let mut fixture = CompilerFixture::new();
    let leaf_id = ComponentId::new();
    let middleware_id = ComponentId::new();
    let other_middleware_id = ComponentId::new();
    let external_id = ComponentId::new();
    let local: ToolName = "local-leaf".parse().unwrap();
    let package = ComponentPackageMetadata {
        source: "package.tar".into(),
        package_digest: "package".into(),
        layer_digest: "layer".into(),
        tool_guest_names: BTreeMap::from([(local.clone(), fixture.tool_name.clone())]),
    };
    let other_package = ComponentPackageMetadata {
        package_digest: "other-package".into(),
        tool_guest_names: BTreeMap::new(),
        ..package.clone()
    };
    let packages = BTreeMap::from([
        (leaf_id, &package),
        (middleware_id, &package),
        (other_middleware_id, &other_package),
    ]);
    for (id, wrapper_id, bound_name, presented, effective) in [
        (
            leaf_id,
            middleware_id,
            "local-leaf",
            "leaf",
            Some("local-leaf"),
        ),
        (
            leaf_id,
            middleware_id,
            "local-leaf",
            "custom",
            Some("custom"),
        ),
        (external_id, middleware_id, "leaf", "leaf", Some("leaf")),
        (external_id, middleware_id, "local-leaf", "leaf", None),
        (leaf_id, other_middleware_id, "local-leaf", "leaf", None),
    ] {
        let mut middleware = registered_middleware(
            "wrap",
            ToolMiddlewareScope::Monomorphic(Box::new(MonomorphicToolMiddlewareScope {
                presented: simple_tool(presented),
                expected: Some(simple_tool("leaf")),
            })),
        );
        let ToolMiddlewareSource::Component { component_id, .. } = &mut middleware.source;
        *component_id = wrapper_id;
        if let ToolSource::Component { component_id, .. } = &mut fixture.tool.source {
            *component_id = id;
        }
        fixture.tool.definition = simple_tool(bound_name);
        fixture.tool.name = bound_name.parse().unwrap();
        fixture.binding.source = fixture.tool.source.clone();
        fixture.binding.tool_name = bound_name.parse().unwrap();
        fixture.tool.configuration.binding.middleware = Some(vec![installation("wrap", 1)]);
        let result = compile_tool_middleware_chains(
            DeploymentRevision::INITIAL,
            std::slice::from_ref(&fixture.tool),
            std::slice::from_ref(&fixture.binding),
            std::slice::from_ref(&middleware),
            &[],
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &packages,
            ToolCompatibilityMode::StructuralSubtype,
        );
        if let Some(effective) = effective {
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            let chain = &result.declaration_chains.values().next().unwrap();
            assert_eq!(chain.effective_definition.name(), Some(effective));
            let occurrence = &chain.occurrences[0];
            assert!(occurrence.compatibility.is_some());
            assert_eq!(
                occurrence.expected_definition.as_ref().unwrap().name(),
                Some(bound_name)
            );
            assert_eq!(occurrence.middleware, middleware);
        } else {
            assert!(result.declaration_chains.is_empty());
            assert!(
                result
                    .errors
                    .iter()
                    .any(|error| error.message.contains("tool names differ"))
            );
        }
    }
}

#[test]
fn discoverable_middleware_metadata_does_not_self_install() {
    let fixture = CompilerFixture::new();
    let registration = registered_middleware("audit", ToolMiddlewareScope::Universal);

    let uninstalled = fixture.compile(
        std::slice::from_ref(&registration),
        &[],
        &BTreeMap::new(),
        &BTreeMap::new(),
        ToolCompatibilityMode::StructuralSubtype,
    );
    assert!(uninstalled.errors.is_empty());
    assert_eq!(uninstalled.declaration_chains.len(), 1);
    assert!(
        uninstalled
            .declaration_chains
            .values()
            .next()
            .unwrap()
            .occurrences
            .is_empty()
    );

    let installed = fixture.compile(
        &[registration],
        &[installation("audit", 17)],
        &BTreeMap::new(),
        &BTreeMap::new(),
        ToolCompatibilityMode::StructuralSubtype,
    );
    assert!(installed.errors.is_empty());
    assert_eq!(installed.declaration_chains.len(), 1);
    assert_eq!(
        installed
            .declaration_chains
            .values()
            .next()
            .unwrap()
            .occurrences
            .len(),
        1
    );
    assert_eq!(
        installed
            .declaration_chains
            .values()
            .next()
            .unwrap()
            .occurrences[0]
            .middleware
            .definition
            .name,
        "audit"
    );
}

#[test]
fn discovered_tool_selectively_applies_per_tool_universal_middleware() {
    let fixture = CompilerFixture::new();
    let registration = registered_middleware("audit", ToolMiddlewareScope::Universal);
    let selected_binding = ToolBindingInput {
        middleware: Some(vec![installation("audit", 17)]),
        ..Default::default()
    };
    let compile = |tool_name: &ToolName, environment_binding: Option<&ToolBindingInput>| {
        compile_discovered_tool_middleware_chain(
            DeploymentRevision::INITIAL,
            &fixture.tool.definition,
            &fixture.binding.owner,
            tool_name,
            &fixture.binding.config_keys_readable,
            &fixture.binding.secret_keys_readable,
            &fixture.binding.secret_keys_revealable,
            std::slice::from_ref(&registration),
            &[],
            environment_binding,
            None,
            ToolCompatibilityMode::StructuralSubtype,
        )
    };

    let selected = compile(&fixture.tool_name, Some(&selected_binding));
    assert!(selected.errors.is_empty(), "{:?}", selected.errors);
    assert!(selected.chain.is_some());
    assert_eq!(selected.chain.as_ref().unwrap().occurrences.len(), 1);
    assert_eq!(
        selected.chain.as_ref().unwrap().effective_definition,
        fixture.tool.definition
    );

    let other_tool = ToolName::try_from("other").unwrap();
    let unselected = compile(&other_tool, None);
    assert!(unselected.errors.is_empty(), "{:?}", unselected.errors);
    assert!(unselected.chain.is_some());
    assert!(unselected.chain.as_ref().unwrap().occurrences.is_empty());
    assert_eq!(
        unselected.chain.as_ref().unwrap().effective_definition,
        fixture.tool.definition
    );
}

#[test]
fn same_ref_id_in_distinct_graphs_does_not_hide_different_payloads() {
    let presented = tool(
        "presented",
        error(
            "failure",
            ErrorKind::RuntimeError,
            1,
            SchemaType::ref_to(TypeId::new("node")),
        ),
        recursive_graph("node", SchemaType::string()),
    );
    let next = tool(
        "next",
        error(
            "failure",
            ErrorKind::RuntimeError,
            1,
            SchemaType::ref_to(TypeId::new("node")),
        ),
        recursive_graph("node", SchemaType::u64()),
    );

    assert!(synthesize_effective_definition(&presented, None, &next).is_err());
}

#[test]
fn different_ref_ids_with_equivalent_recursive_schemas_are_accepted() {
    let presented_id = TypeId::new("presented-node");
    let next_id = TypeId::new("next-node");
    let presented = tool(
        "presented",
        error(
            "failure",
            ErrorKind::RuntimeError,
            7,
            SchemaType::ref_to(presented_id.clone()),
        ),
        recursive_graph(
            presented_id.as_str(),
            SchemaType::option(SchemaType::ref_to(presented_id.clone())),
        ),
    );
    let next = tool(
        "next",
        error(
            "failure",
            ErrorKind::RuntimeError,
            7,
            SchemaType::ref_to(next_id.clone()),
        ),
        recursive_graph(
            next_id.as_str(),
            SchemaType::option(SchemaType::ref_to(next_id.clone())),
        ),
    );

    synthesize_effective_definition(&presented, None, &next).unwrap();
}

/// Compiles a registry that holds only `definition`, registered by a component, with no
/// bindings and no middleware.
fn compile_registry_of(definition: Tool) -> CompiledToolMiddlewareChains {
    let registered = ToolRegistration {
        shell: false,
        name: ToolName::try_from(definition.name().unwrap_or("invalid-tool")).unwrap(),
        deployment_revision: DeploymentRevision::INITIAL,
        release_id: None,
        definition,
        configuration: crate::model::tool::ToolDeclarationConfig {
            tools: Default::default(),
            provision: Default::default(),
            binding: Default::default(),
            initial_permissions: Default::default(),
        },
        source: ToolSource::Component {
            component_id: Default::default(),
            component_revision: ComponentRevision::INITIAL,
            component_name: "test:component".try_into().unwrap(),
        },
        owner_account_id: Default::default(),
        owner_account_email: "owner@example.com".into(),
        metadata_version: String::new(),
        metadata_digest: Default::default(),
        initial_card: None,
    };

    compile_tool_middleware_chains(
        DeploymentRevision::INITIAL,
        &[registered],
        &[],
        &[],
        &[],
        &Default::default(),
        &Default::default(),
        &Default::default(),
        &Default::default(),
        ToolCompatibilityMode::StructuralSubtype,
    )
}

#[test]
fn registry_is_validated_without_bindings() {
    let invalid = Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree { nodes: Vec::new() },
        schema: SchemaGraph::empty(),
    };

    let compiled = compile_registry_of(invalid);

    assert!(!compiled.errors.is_empty());
    assert!(
        compiled
            .errors
            .iter()
            .all(|error| { error.agent_type_name.is_none() && error.tool_name.is_none() })
    );
}

#[test]
fn registered_error_case_with_exit_code_zero_is_reported_with_the_tool_name() {
    let mut definition = simple_tool("exit-probe");
    let mut failure = empty_error("failed-with-zero");
    failure.exit_code = 0;
    definition
        .commands
        .nodes
        .push(command("fail-zero", vec![failure]));
    definition.commands.nodes[0].subcommands = vec![CommandIndex(1)];

    let compiled = compile_registry_of(definition);

    let messages = compiled
        .errors
        .iter()
        .map(|error| error.message.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        messages,
        vec![
            "invalid registered tool descriptor `exit-probe`: error case \"failed-with-zero\" in \
             command \"fail-zero\" has exit code 0, which means success; a declared error needs \
             an exit code from 1 to 255"
        ]
    );
}

#[test]
fn installed_parameters_are_validated_without_compiled_bindings() {
    let registration = registered_middleware("universal", ToolMiddlewareScope::Universal);
    let mut installed = installation("universal", 0);
    installed.parameters = NormalizedJsonValue::new(serde_json::json!({}));

    let compiled = compile_tool_middleware_chains(
        DeploymentRevision::INITIAL,
        &[],
        &[],
        &[registration],
        &[installed],
        &BTreeMap::new(),
        &BTreeMap::new(),
        &BTreeMap::new(),
        &BTreeMap::new(),
        ToolCompatibilityMode::StructuralSubtype,
    );

    assert!(compiled.declaration_chains.is_empty());
    assert_eq!(compiled.errors.len(), 1);
    assert!(compiled.errors[0].message.contains("occurrence 1"));
    assert!(compiled.errors[0].message.contains("value"));
}

#[test]
fn unresolved_unselected_installation_is_not_reported_as_a_parameter_error() {
    let compiled = compile_tool_middleware_chains(
        DeploymentRevision::INITIAL,
        &[],
        &[],
        &[],
        &[installation("missing", 0)],
        &BTreeMap::new(),
        &BTreeMap::new(),
        &BTreeMap::new(),
        &BTreeMap::new(),
        ToolCompatibilityMode::StructuralSubtype,
    );

    assert_eq!(compiled.errors.len(), 1);
    assert!(
        compiled.errors[0]
            .message
            .contains("unresolved middleware name")
    );
    assert!(!compiled.errors[0].message.contains("parameters"));
}

#[test]
fn declaration_middleware_ignores_static_environment_policy() {
    let mut fixture = CompilerFixture::new();
    let registration = registered_middleware(
        "scoped",
        ToolMiddlewareScope::Monomorphic(Box::new(MonomorphicToolMiddlewareScope {
            presented: simple_tool("leaf"),
            expected: Some(fixture.tool.definition.clone()),
        })),
    );
    let mut invalid = installation("scoped", 0);
    invalid.parameters = NormalizedJsonValue::new(serde_json::json!({}));
    let environment = BTreeMap::from([(
        fixture.tool_name.clone(),
        ToolBindingInput {
            middleware: Some(vec![invalid]),
            ..Default::default()
        },
    )]);
    fixture.tool.configuration.binding.middleware = Some(vec![installation("scoped", 1)]);

    let compiled = fixture.compile(
        &[registration],
        &[],
        &environment,
        &BTreeMap::new(),
        ToolCompatibilityMode::StructuralSubtype,
    );

    assert_eq!(compiled.declaration_chains.len(), 1);
    assert!(compiled.errors.is_empty(), "{:?}", compiled.errors);
    assert_eq!(
        compiled
            .declaration_chains
            .values()
            .next()
            .unwrap()
            .occurrences
            .len(),
        1
    );
}

#[test]
fn declaration_middleware_compiles_once_for_all_reachable_owners() {
    let mut fixture = CompilerFixture::new();
    fixture.tool.name = "declared-leaf".parse().unwrap();
    fixture.binding.tool_name = fixture.tool.name.clone();
    fixture.tool.configuration.binding.middleware = Some(vec![installation("audit", 1)]);
    let mut other = fixture.binding.clone();
    other.owner = crate::model::tool::ToolBindingOwner::ComponentBaseline {
        component_id: Default::default(),
    };
    other.secret_keys_readable = SecretKeyScope::Keys(Default::default());
    let result = compile_tool_middleware_chains(
        DeploymentRevision::INITIAL,
        std::slice::from_ref(&fixture.tool),
        &[fixture.binding.clone(), other.clone()],
        &[registered_middleware(
            "audit",
            ToolMiddlewareScope::Universal,
        )],
        &[],
        &BTreeMap::new(),
        &BTreeMap::new(),
        &BTreeMap::new(),
        &BTreeMap::new(),
        ToolCompatibilityMode::StructuralSubtype,
    );
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(result.declaration_chains.len(), 1);
    let canonical = &result.declaration_chains[&fixture.tool.name];
    assert_eq!(canonical.tool_name, fixture.tool.name);
    assert_eq!(canonical.effective_definition, fixture.tool.definition);
    assert_eq!(canonical.occurrences.len(), 1);
}

#[test]
fn declaration_middleware_is_retained_without_reachable_owners() {
    let mut fixture = CompilerFixture::new();
    fixture.tool.configuration.binding.middleware = Some(vec![installation("scoped", 1)]);
    let presented = simple_tool("presentation");
    let registration = registered_middleware(
        "scoped",
        ToolMiddlewareScope::Monomorphic(Box::new(MonomorphicToolMiddlewareScope {
            presented: presented.clone(),
            expected: Some(fixture.tool.definition.clone()),
        })),
    );
    let result = compile_tool_middleware_chains(
        DeploymentRevision::INITIAL,
        std::slice::from_ref(&fixture.tool),
        &[],
        &[registration],
        &[],
        &BTreeMap::new(),
        &BTreeMap::new(),
        &BTreeMap::new(),
        &BTreeMap::new(),
        ToolCompatibilityMode::StructuralSubtype,
    );
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(result.declaration_chains.len(), 1);
    let chain = &result.declaration_chains[&fixture.tool.name];
    assert_eq!(chain.deployment_revision, DeploymentRevision::INITIAL);
    assert_eq!(chain.tool_name, fixture.tool.name);
    assert_eq!(chain.effective_definition, presented);
    assert_eq!(chain.occurrences.len(), 1);
    assert_eq!(chain.occurrences[0].middleware.definition.name, "scoped");
    assert_eq!(
        chain.occurrences[0].next_effective_definition,
        fixture.tool.definition
    );
}

#[test]
fn static_agent_policy_is_rejected_instead_of_merged_into_declaration() {
    let fixture = CompilerFixture::new();
    let owner = match &fixture.binding.owner {
        crate::model::tool::ToolBindingOwner::AgentType { agent_type_name } => {
            agent_type_name.clone()
        }
        _ => unreachable!(),
    };
    let inputs = BTreeMap::from([(
        owner,
        BTreeMap::from([(fixture.tool.name.clone(), ToolBindingInput::default())]),
    )]);
    let result = fixture.compile(
        &[],
        &[],
        &BTreeMap::new(),
        &inputs,
        ToolCompatibilityMode::StructuralSubtype,
    );
    assert_eq!(result.errors.len(), 1);
    assert_eq!(
        result.errors[0].tool_name.as_ref(),
        Some(&fixture.tool.name)
    );
}

#[test]
fn dynamic_per_tool_merge_preserves_omitted_empty_order_and_repetitions() {
    let fixture = CompilerFixture::new();
    let binding = |middleware, mode| ToolBindingInput {
        middleware,
        middleware_merge_mode: Some(mode),
        ..Default::default()
    };
    let environment = binding(
        Some(vec![
            installation("environment", 1),
            installation("same", 2),
        ]),
        ToolMiddlewareMergeMode::Prepend,
    );
    let values = |environment: Option<&ToolBindingInput>, owner: Option<&ToolBindingInput>| {
        let result = compile_tool_middleware_chain(
            DeploymentRevision::INITIAL,
            &fixture.tool.definition,
            &fixture.binding,
            &["environment", "same", "agent"]
                .map(|name| registered_middleware(name, ToolMiddlewareScope::Universal)),
            &[],
            environment,
            owner,
            ToolCompatibilityMode::StructuralSubtype,
        );
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        result
            .chain
            .unwrap()
            .occurrences
            .into_iter()
            .map(|item| {
                let parameters = golem_schema::schema::render::to_json_value(
                    item.parameters.graph(),
                    item.parameters.root_type(),
                    item.parameters.value(),
                )
                .unwrap();
                (
                    item.middleware.definition.name,
                    parameters["value"].as_i64(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        values(
            Some(&environment),
            Some(&binding(None, ToolMiddlewareMergeMode::Replace)),
        ),
        [("environment".into(), Some(1)), ("same".into(), Some(2))]
    );
    assert!(
        values(
            Some(&environment),
            Some(&binding(Some(Vec::new()), ToolMiddlewareMergeMode::Replace)),
        )
        .is_empty()
    );
    let agent = vec![installation("same", 3), installation("agent", 4)];
    assert_eq!(
        values(
            Some(&environment),
            Some(&binding(Some(agent), ToolMiddlewareMergeMode::Append)),
        ),
        [
            ("environment".into(), Some(1)),
            ("same".into(), Some(2)),
            ("same".into(), Some(3)),
            ("agent".into(), Some(4)),
        ]
    );
}

#[test]
fn compiler_builds_environment_wide_and_per_tool_universal_middleware_in_order() {
    let mut fixture = CompilerFixture::new();
    let leaf = fixture.tool.definition.clone();
    let presented = simple_tool("presented");
    let registrations = vec![
        registered_middleware("universal", ToolMiddlewareScope::Universal),
        registered_middleware(
            "scoped",
            ToolMiddlewareScope::Monomorphic(Box::new(MonomorphicToolMiddlewareScope {
                presented: presented.clone(),
                expected: Some(leaf),
            })),
        ),
    ];
    let environment_wide = vec![installation("universal", 10)];
    fixture.tool.configuration.binding.middleware = Some(vec![
        installation("universal", 20),
        installation("scoped", 30),
        installation("universal", 40),
    ]);

    let compiled = fixture.compile(
        &registrations,
        &environment_wide,
        &BTreeMap::new(),
        &BTreeMap::new(),
        ToolCompatibilityMode::StructuralSubtype,
    );
    assert!(compiled.errors.is_empty(), "{:?}", compiled.errors);
    let chain = &compiled.declaration_chains.values().next().unwrap();
    assert_eq!(chain.effective_definition, presented);
    assert_eq!(
        chain
            .occurrences
            .iter()
            .map(|occurrence| (
                occurrence.middleware.definition.name.as_str(),
                golem_schema::schema::render::to_json_value(
                    occurrence.parameters.graph(),
                    occurrence.parameters.root_type(),
                    occurrence.parameters.value(),
                )
                .unwrap()["value"]
                    .as_i64(),
            ))
            .collect::<Vec<_>>(),
        [
            ("universal", Some(10)),
            ("universal", Some(20)),
            ("scoped", Some(30)),
            ("universal", Some(40)),
        ]
    );
    assert_eq!(
        chain
            .occurrences
            .iter()
            .map(|occurrence| occurrence.next_effective_definition.name())
            .collect::<Vec<_>>(),
        [
            Some("presented"),
            Some("presented"),
            Some("leaf"),
            Some("leaf")
        ]
    );
    for index in [0, 1, 3] {
        let occurrence = &chain.occurrences[index];
        assert!(occurrence.expected_definition.is_none());
        assert!(occurrence.presented_definition.is_none());
        assert!(occurrence.compatibility.is_none());
    }
    assert!(chain.occurrences[2].expected_definition.is_some());
    assert!(chain.occurrences[2].presented_definition.is_some());
    assert!(chain.occurrences[2].compatibility.is_some());
    assert!(chain.occurrences.iter().all(|item| {
        item.middleware.owner_account_email.as_str() == "middleware@example.com"
            && item.middleware.definition.version == "2.0.0"
            && item.middleware.metadata_version == "pinned-metadata"
            && matches!(
                item.middleware.source,
                ToolMiddlewareSource::Component { .. }
            )
    }));
}

#[test]
fn compiler_narrows_each_occurrence_secret_policy_and_reports_reductions() {
    let mut fixture = CompilerFixture::new();
    let scope = |keys: &[&str]| {
        SecretKeyScope::Keys(
            keys.iter()
                .map(|key| CanonicalAgentSecretPath(vec![(*key).to_string()]))
                .collect(),
        )
    };
    fixture.tool.configuration.binding.secret_keys_readable = scope(&["a", "b"]);
    fixture.tool.configuration.binding.secret_keys_revealable = scope(&["a"]);

    let with_scopes = |value, readable, revealable| {
        let mut result = installation(if value < 3 { "universal" } else { "scoped" }, value);
        result.secret_keys_readable = readable;
        result.secret_keys_revealable = revealable;
        result
    };
    let universal = vec![
        with_scopes(1, None, None),
        with_scopes(2, Some(SecretKeyScope::All), Some(SecretKeyScope::All)),
    ];
    fixture.tool.configuration.binding.middleware = Some(vec![
        with_scopes(3, Some(scope(&[])), Some(scope(&[]))),
        with_scopes(
            4,
            Some(scope(&["a", "b", "outside"])),
            Some(scope(&["a", "b", "outside"])),
        ),
        with_scopes(5, Some(scope(&["b"])), None),
    ]);
    let registrations = [
        registered_middleware("universal", ToolMiddlewareScope::Universal),
        registered_middleware(
            "scoped",
            ToolMiddlewareScope::Monomorphic(Box::new(MonomorphicToolMiddlewareScope {
                presented: simple_tool("leaf"),
                expected: Some(fixture.tool.definition.clone()),
            })),
        ),
    ];

    let compiled = fixture.compile(
        &registrations,
        &universal,
        &BTreeMap::new(),
        &BTreeMap::new(),
        ToolCompatibilityMode::StructuralSubtype,
    );

    assert!(compiled.errors.is_empty(), "{:?}", compiled.errors);
    let policies = compiled
        .declaration_chains
        .values()
        .next()
        .unwrap()
        .occurrences
        .iter()
        .map(|occurrence| {
            (
                occurrence.secret_keys_readable.clone(),
                occurrence.secret_keys_revealable.clone(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        policies,
        vec![
            (scope(&["a", "b"]), scope(&["a"])),
            (scope(&["a", "b"]), scope(&["a"])),
            (scope(&[]), scope(&[])),
            (scope(&["a", "b"]), scope(&["a"])),
            (scope(&["b"]), scope(&[])),
        ]
    );
    assert_eq!(compiled.warnings.len(), 3, "{:?}", compiled.warnings);
    for warning in &compiled.warnings {
        assert_eq!(warning.agent_type_name, None);
        assert_eq!(warning.tool_name.as_ref(), Some(&fixture.tool_name));
        assert_eq!(warning.middleware_name.as_deref(), Some("scoped"));
    }
    assert!(compiled.warnings.iter().any(|warning| {
        warning
            .message
            .contains("occurrence 4 readable secret selector")
    }));
    assert!(compiled.warnings.iter().any(|warning| {
        warning
            .message
            .contains("occurrence 4 revealable secret selector")
    }));
    assert!(compiled.warnings.iter().any(|warning| {
        warning
            .message
            .contains("occurrence 5 revealable secret scope was reduced")
    }));
}

#[test]
fn compiler_decodes_nested_parameters_and_explicit_optional_null() {
    let fixture = CompilerFixture::new();
    let mut registration = registered_middleware("universal", ToolMiddlewareScope::Universal);
    registration.definition.parameter_schema = SchemaGraph::anonymous(SchemaType::record(vec![
        NamedFieldType {
            name: "nested".to_string(),
            body: SchemaType::record(vec![NamedFieldType {
                name: "labels".to_string(),
                body: SchemaType::list(SchemaType::string()),
                metadata: Default::default(),
            }]),
            metadata: Default::default(),
        },
        NamedFieldType {
            name: "note".to_string(),
            body: SchemaType::option(SchemaType::string()),
            metadata: Default::default(),
        },
    ]));
    let mut installed = installation("universal", 0);
    installed.parameters = NormalizedJsonValue::new(serde_json::json!({
        "nested": { "labels": ["one", "two"] },
        "note": null
    }));

    let compiled = fixture.compile(
        &[registration],
        &[installed],
        &BTreeMap::new(),
        &BTreeMap::new(),
        ToolCompatibilityMode::StructuralSubtype,
    );

    assert!(compiled.errors.is_empty(), "{:?}", compiled.errors);
    let parameters = &compiled
        .declaration_chains
        .values()
        .next()
        .unwrap()
        .occurrences[0]
        .parameters;
    assert_eq!(parameters.graph().root, parameters.root_type().clone());
    assert_eq!(
        golem_schema::schema::render::to_json_value(
            parameters.graph(),
            parameters.root_type(),
            parameters.value(),
        )
        .unwrap(),
        serde_json::json!({ "nested": { "labels": ["one", "two"] }, "note": null })
    );
}

#[test]
fn compiler_rejects_wrong_and_missing_parameter_fields_with_occurrence_paths() {
    let fixture = CompilerFixture::new();
    let registration = registered_middleware("universal", ToolMiddlewareScope::Universal);
    let mut wrong = installation("universal", 0);
    wrong.parameters = NormalizedJsonValue::new(serde_json::json!({ "value": "wrong" }));
    let mut missing = installation("universal", 0);
    missing.parameters = NormalizedJsonValue::new(serde_json::json!({}));

    let compiled = fixture.compile(
        &[registration],
        &[wrong, missing],
        &BTreeMap::new(),
        &BTreeMap::new(),
        ToolCompatibilityMode::StructuralSubtype,
    );

    assert!(compiled.declaration_chains.is_empty());
    assert_eq!(compiled.errors.len(), 2);
    assert!(compiled.errors[0].message.contains("occurrence 2"));
    assert!(compiled.errors[0].message.contains("value"));
    assert!(compiled.errors[1].message.contains("occurrence 1"));
    assert!(compiled.errors[1].message.contains("value"));
}

#[test]
fn compiler_rejects_pin_and_leaf_mismatches() {
    let fixture = CompilerFixture::new();
    let universal = registered_middleware("universal", ToolMiddlewareScope::Universal);
    let mut wrong_version = installation("universal", 1);
    wrong_version.version = Some("wrong".to_string());
    let mut wrong_account = installation("universal", 1);
    wrong_account.account = Some("wrong@example.com".into());
    for bad in [wrong_version, wrong_account] {
        let result = fixture.compile(
            std::slice::from_ref(&universal),
            &[bad],
            &BTreeMap::new(),
            &BTreeMap::new(),
            ToolCompatibilityMode::StructuralSubtype,
        );
        assert!(result.declaration_chains.is_empty());
        assert!(!result.errors.is_empty());
    }

    let mut missing = fixture.binding.clone();
    missing.tool_name = ToolName::try_from("missing").unwrap();
    let result = compile_tool_middleware_chains(
        DeploymentRevision::INITIAL,
        std::slice::from_ref(&fixture.tool),
        &[missing],
        &[],
        &[],
        &BTreeMap::new(),
        &BTreeMap::new(),
        &BTreeMap::new(),
        &BTreeMap::new(),
        ToolCompatibilityMode::StructuralSubtype,
    );
    assert!(result.errors[0].message.contains("no registered leaf tool"));
}

#[test]
fn compiler_rejects_environment_wide_monomorphic_middleware_without_selected_bindings() {
    let fixture = CompilerFixture::new();
    let monomorphic = registered_middleware(
        "scoped",
        ToolMiddlewareScope::Monomorphic(Box::new(MonomorphicToolMiddlewareScope {
            presented: simple_tool("leaf"),
            expected: Some(fixture.tool.definition.clone()),
        })),
    );

    let result = compile_tool_middleware_chains(
        DeploymentRevision::INITIAL,
        std::slice::from_ref(&fixture.tool),
        &[],
        &[monomorphic],
        &[installation("scoped", 1)],
        &BTreeMap::new(),
        &BTreeMap::new(),
        &BTreeMap::new(),
        &BTreeMap::new(),
        ToolCompatibilityMode::StructuralSubtype,
    );

    assert!(result.declaration_chains.is_empty());
    assert_eq!(result.errors.len(), 1);
    assert!(result.errors[0].message.contains(
        "monomorphic middleware cannot be installed in the environment-wide middleware list"
    ));
}

#[test]
fn compiler_applies_structural_strict_and_nominal_compatibility_modes() {
    let mut fixture = CompilerFixture::new();
    fixture.tool.configuration.binding.middleware = Some(vec![installation("scoped", 1)]);
    for mode in [
        ToolCompatibilityMode::StructuralSubtype,
        ToolCompatibilityMode::StrictEquality,
        ToolCompatibilityMode::Nominal,
    ] {
        let registration = registered_middleware(
            "scoped",
            ToolMiddlewareScope::Monomorphic(Box::new(MonomorphicToolMiddlewareScope {
                presented: simple_tool("binding"),
                expected: Some(fixture.tool.definition.clone()),
            })),
        );
        let result = fixture.compile(
            &[registration],
            &[],
            &BTreeMap::new(),
            &BTreeMap::new(),
            mode,
        );
        assert!(result.errors.is_empty(), "{mode:?}: {:?}", result.errors);
        assert_eq!(
            result
                .declaration_chains
                .values()
                .next()
                .unwrap()
                .occurrences[0]
                .compatibility
                .as_ref()
                .unwrap()
                .mode,
            mode
        );
    }
}

#[test]
fn middleware_installation_owns_its_filesystem_policy() {
    let effective = effective_installations(
        Some(&ToolBindingInput {
            middleware: Some(vec![installation("audit", 1)]),
            ..Default::default()
        }),
        None,
    );
    assert_eq!(effective[0].filesystem_access, ToolFilesystemAccess::Denied);
}

#[test]
fn adapter_inherits_unknown_errors_at_every_presented_command() {
    let mut presented = simple_tool("outward");
    presented
        .commands
        .nodes
        .push(command("visible", Vec::new()));
    presented.commands.nodes[0].subcommands = vec![CommandIndex(1)];
    let expected = tool(
        "expected",
        error("known", ErrorKind::RuntimeError, 1, SchemaType::string()),
        SchemaGraph::empty(),
    );
    let mut next = simple_tool("inner");
    next.commands.nodes[0].body.as_mut().unwrap().errors =
        vec![empty_error("known"), empty_error("shared")];
    next.commands
        .nodes
        .push(command("unrelated", vec![empty_error("extra")]));
    next.commands.nodes[0].subcommands = vec![CommandIndex(1)];

    let synthesized = synthesize_effective_definition(&presented, Some(&expected), &next).unwrap();
    for node in &synthesized.commands.nodes {
        let names = node
            .body
            .as_ref()
            .unwrap()
            .errors
            .iter()
            .map(|case| case.name.as_str())
            .collect::<Vec<_>>();
        assert!(names.contains(&"extra"));
        assert!(names.contains(&"shared"));
    }
}

#[test]
fn inherited_error_payload_collision_is_rejected() {
    let presented = tool(
        "outward",
        error("same", ErrorKind::RuntimeError, 1, SchemaType::string()),
        SchemaGraph::empty(),
    );
    let next = tool(
        "inner",
        error("same", ErrorKind::RuntimeError, 1, SchemaType::u64()),
        SchemaGraph::empty(),
    );
    assert!(synthesize_effective_definition(&presented, None, &next).is_err());
}

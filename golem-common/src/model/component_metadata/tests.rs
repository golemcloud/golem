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

use super::*;
use crate::base_model::worker::TypedAgentConfigEntry;
use crate::component_introspection::{ExportedInstance, TopLevelExport};
use crate::model::account::{AccountEmail, AccountId};
use crate::model::agent::AgentTypeName;
use crate::model::agent_secret::CanonicalAgentSecretPath;
use crate::model::card::CardId;
use crate::model::component::{ComponentId, ComponentName, ComponentRevision};
use crate::model::deployment::DeploymentRevision;
use crate::model::json::NormalizedJsonValue;
use crate::model::tool::{
    RegisteredTool, SecretKeyScope, ToolBindingInput, ToolBindingOwner, ToolDeclarationConfig,
    ToolDeclarationRevision, ToolDeploymentMetadata, ToolDeploymentState, ToolFilesystemAccess,
    ToolName, ToolProvisionConfig, ToolSource,
};
use crate::model::tool_middleware::{
    CompiledToolDeclarationMiddlewareChain, CompiledToolMiddlewareOccurrence,
    RegisteredToolMiddleware, ToolMiddlewareInstallation, ToolMiddlewareName, ToolMiddlewareSource,
};
use crate::schema::tool::{
    CommandNode, CommandTree, Doc, Globals, Tool, ToolMiddleware, ToolMiddlewareScope,
};
use crate::schema::{SchemaGraph, SchemaValue, TypedSchemaValue};
use std::collections::BTreeSet;
use test_r::test;

fn instance_export(name: &str) -> TopLevelExport {
    TopLevelExport::Instance(ExportedInstance {
        name: name.to_string(),
        functions: vec![],
    })
}

#[test]
fn extract_known_exports_collects_supported_interfaces() {
    let exports = vec![
        instance_export("example:ignored/foo@1.0.0"),
        instance_export("golem:agent/guest@1.5.0"),
        instance_export("golem:api/save-snapshot@1.5.0"),
        instance_export("golem:api/load-snapshot@1.5.0"),
        instance_export("golem:api/oplog-processor@1.5.0"),
        instance_export("golem:tool/guest@0.1.0"),
        instance_export("golem:tool/tool-middleware-guest@0.1.0"),
    ];

    let known = extract_known_exports(&exports).unwrap();

    assert_eq!(
        known,
        KnownExports {
            agent_guest_interface: Some("golem:agent/guest@1.5.0".to_string()),
            save_snapshot_interface: Some("golem:api/save-snapshot@1.5.0".to_string()),
            load_snapshot_interface: Some("golem:api/load-snapshot@1.5.0".to_string()),
            oplog_processor_interface: Some("golem:api/oplog-processor@1.5.0".to_string()),
            tool_guest_interface: Some("golem:tool/guest@0.1.0".to_string()),
            tool_middleware_guest_interface: Some(
                "golem:tool/tool-middleware-guest@0.1.0".to_string(),
            ),
        }
    );
}

#[test]
fn extract_known_exports_rejects_duplicate_capabilities() {
    let exports = vec![
        instance_export("golem:api/save-snapshot@1.5.0"),
        instance_export("golem:api/save-snapshot@1.6.0"),
    ];

    let error = extract_known_exports(&exports).unwrap_err();

    assert!(error.reason.contains("Duplicate save snapshot export"));
    assert!(error.reason.contains("golem:api/save-snapshot@1.5.0"));
    assert!(error.reason.contains("golem:api/save-snapshot@1.6.0"));
}

#[test]
fn component_metadata_helpers_use_exact_known_export_names() {
    let metadata = ComponentMetadata::from_parts(
        KnownExports {
            agent_guest_interface: Some("golem:agent/guest@1.5.0".to_string()),
            save_snapshot_interface: Some("golem:api/save-snapshot@1.5.0".to_string()),
            load_snapshot_interface: Some("golem:api/load-snapshot@1.5.0".to_string()),
            oplog_processor_interface: Some("golem:api/oplog-processor@1.5.0".to_string()),
            tool_guest_interface: None,
            tool_middleware_guest_interface: None,
        },
        vec![],
        vec![],
        BTreeMap::new(),
    );

    assert_eq!(
        metadata.agent_initialize_function_name(),
        Some("golem:agent/guest@1.5.0.{initialize}".to_string())
    );
    assert_eq!(
        metadata.agent_invoke_function_name(),
        Some("golem:agent/guest@1.5.0.{invoke}".to_string())
    );
    assert_eq!(
        metadata.save_snapshot_function_name(),
        Some("golem:api/save-snapshot@1.5.0.{save}".to_string())
    );
    assert_eq!(
        metadata.load_snapshot_function_name(),
        Some("golem:api/load-snapshot@1.5.0.{load}".to_string())
    );
    assert_eq!(
        metadata.oplog_processor_function_name(),
        Some("golem:api/oplog-processor@1.5.0.{process}".to_string())
    );
}

#[test]
fn config_bindings_preserve_static_values_and_origins() {
    use poem_openapi::types::{ParseFromJSON, ToJSON};

    let entry = TypedAgentConfigEntry {
        path: vec!["limits".into(), "maximum".into()],
        value: TypedSchemaValue::new(
            SchemaGraph {
                root: crate::schema::SchemaType::u64(),
                defs: vec![],
            },
            SchemaValue::U64(u64::MAX),
        ),
    };
    let mut binding = ConfigBinding::from(entry);
    binding.origins.push(ConfigBindingOrigin {
        value_path: vec![],
        location: ConfigOriginLocation::Manifest {
            file: "golem.yaml".into(),
        },
        source_path: vec!["config".into(), "limits".into(), "maximum".into()],
        layer: "prod".into(),
    });
    binding.origins.push(ConfigBindingOrigin {
        value_path: vec![],
        location: ConfigOriginLocation::Package(ConfigPackageOrigin {
            source: "https://packages.example.com/settings.golem".into(),
            package_digest: "sha256:package-content".into(),
        }),
        source_path: vec![
            "agents".into(),
            "Main".into(),
            "config".into(),
            "limits".into(),
            "maximum".into(),
        ],
        layer: "package".into(),
    });
    let json = serde_json::to_value(&binding).unwrap();
    assert_eq!(json["valueSource"]["kind"], "static");
    assert_eq!(
        json["origins"][1]["location"],
        serde_json::json!({
            "kind": "package",
            "source": "https://packages.example.com/settings.golem",
            "packageDigest": "sha256:package-content"
        })
    );
    assert_eq!(json, binding.to_json().unwrap());
    assert_eq!(
        ConfigBinding::parse_from_json(Some(json.clone())).unwrap(),
        binding
    );
    assert_eq!(
        serde_json::from_value::<ConfigBinding>(json).unwrap(),
        binding
    );
    let config: ConfigBindings = vec![binding.clone()];
    let binary = crate::serialization::serialize(&config).unwrap();
    assert_eq!(
        crate::serialization::deserialize::<ConfigBindings>(&binary).unwrap(),
        config
    );
    let proto: golem_api_grpc::proto::golem::component::ConfigBinding =
        binding.clone().try_into().unwrap();
    assert_eq!(ConfigBinding::try_from(proto.clone()).unwrap(), binding);
    let mut invalid = proto;
    invalid.value_source = None;
    assert!(ConfigBinding::try_from(invalid).is_err());
    binding.origins.clear();
    let json = serde_json::to_value(&binding).unwrap();
    assert!(json.get("origins").is_none());
    assert_eq!(json, binding.to_json().unwrap());
}

#[test]
fn component_metadata_grpc_roundtrip_preserves_agent_initial_permissions() {
    let agent_type = AgentTypeName("Cart".to_string());
    let card_id = CardId::new();
    let card = crate::model::card::PolymorphicCard {
        card_id,
        parent_ids: Vec::new(),
        lower_positive: crate::model::card::default_agent_initial_permission_grants(
            crate::model::card::recipient::RecipientPattern::Any,
        ),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: jiff::Timestamp::now(),
        expires_at: None,
        system_card: false,
    };

    let metadata = ComponentMetadata::from_parts(
        KnownExports::default(),
        Vec::new(),
        Vec::new(),
        BTreeMap::from([(
            agent_type.clone(),
            AgentTypeProvisionConfig {
                initial_permissions: card.clone(),
                env: BTreeMap::new(),
                config: vec![],
                plugins: Vec::new(),
                files: Vec::new(),
            },
        )]),
    )
    .with_component_provision_config(ComponentProvisionConfig {
        initial_permissions: card.clone(),
        ..Default::default()
    });

    let proto: golem_api_grpc::proto::golem::component::ComponentMetadata =
        metadata.try_into().unwrap();
    let decoded = ComponentMetadata::try_from(proto).unwrap();

    assert_eq!(
        decoded.agent_type_initial_permission_card(&agent_type),
        Some(&card)
    );
    assert_eq!(
        decoded.component_provision_config().initial_permissions,
        card
    );
}

#[test]
fn component_metadata_grpc_roundtrip_preserves_shared_memory_flag() {
    let metadata = ComponentMetadata::from_parts(
        KnownExports::default(),
        vec![LinearMemory {
            initial: LinearMemory::PAGE_SIZE,
            maximum: Some(2 * LinearMemory::PAGE_SIZE),
            shared: true,
        }],
        Vec::new(),
        BTreeMap::new(),
    );

    let proto: golem_api_grpc::proto::golem::component::ComponentMetadata =
        metadata.try_into().unwrap();
    let decoded = ComponentMetadata::try_from(proto).unwrap();

    assert!(decoded.memories()[0].shared);
}

fn sample_tool() -> Tool {
    Tool {
        requires_filesystem: false,
        http_mount: None,
        version: "1.2.3".to_string(),
        commands: CommandTree {
            nodes: vec![CommandNode {
                name: "grep".to_string(),
                aliases: vec!["search".to_string()],
                http: None,
                doc: Doc {
                    summary: "Search files".to_string(),
                    description: "Searches files recursively".to_string(),
                    examples: Vec::new(),
                },
                globals: Globals::default(),
                subcommands: Vec::new(),
                body: None,
            }],
        },
        schema: SchemaGraph::empty(),
    }
}

fn metadata_with_tool() -> ComponentMetadata {
    let tool_name = ToolName::try_from("grep").unwrap();
    let secret_path =
        CanonicalAgentSecretPath(vec!["credentials".to_string(), "github".to_string()]);
    let installation = |name: &str,
                        secret_keys_readable: Option<SecretKeyScope>,
                        secret_keys_revealable: Option<SecretKeyScope>| {
        ToolMiddlewareInstallation {
            name: ToolMiddlewareName::try_from(name).unwrap(),
            version: Some("1.0.0".to_string()),
            parameters: NormalizedJsonValue::new(serde_json::json!({})),
            account: None,
            secret_keys_readable,
            secret_keys_revealable,
            filesystem_access: Default::default(),
        }
    };
    let binding = ToolBindingInput {
        version: Some("1.2.3".to_string()),
        parameters: NormalizedJsonValue::new(serde_json::json!({ "root": "/workspace" })),
        account: Some(crate::model::account::AccountEmail::new(
            "owner@example.com",
        )),
        config_keys_readable: crate::model::tool::ConfigKeyScope::All,
        secret_keys_readable: SecretKeyScope::Keys(BTreeSet::from([secret_path.clone()])),
        secret_keys_revealable: SecretKeyScope::Keys(BTreeSet::new()),
        filesystem_access: Default::default(),
        middleware: Some(vec![
            installation("omitted", None, None),
            installation(
                "wildcard",
                Some(SecretKeyScope::All),
                Some(SecretKeyScope::All),
            ),
            installation(
                "empty",
                Some(SecretKeyScope::Keys(BTreeSet::new())),
                Some(SecretKeyScope::Keys(BTreeSet::new())),
            ),
            installation(
                "concrete",
                Some(SecretKeyScope::Keys(BTreeSet::from([secret_path.clone()]))),
                Some(SecretKeyScope::Keys(BTreeSet::from([secret_path]))),
            ),
        ]),
        middleware_merge_mode: Default::default(),
    };
    ComponentMetadata::from_parts_with_tools(
        KnownExports {
            tool_guest_interface: Some("golem:tool/guest@0.1.0".to_string()),
            ..KnownExports::default()
        },
        Vec::new(),
        Vec::new(),
        BTreeMap::new(),
        BTreeMap::from([(
            tool_name,
            ToolDeploymentMetadata {
                definition: sample_tool(),
                configuration: ToolDeclarationConfig {
                    tools: BTreeSet::from([
                        ToolName::try_from("nested-search").unwrap(),
                        ToolName::try_from("nested-audit").unwrap(),
                    ]),
                    provision: ToolProvisionConfig {
                        config: NormalizedJsonValue::new(serde_json::json!({
                            "logLevel": "debug"
                        })),
                        env: BTreeMap::from([("RUST_LOG".to_string(), "debug".to_string())]),
                        plugins: Vec::new(),
                        files: Vec::new(),
                    },
                    binding,
                    initial_permissions:
                        crate::model::component::AgentTypeInitialPermissions::default_for_recipient(
                            crate::model::card::recipient::RecipientPattern::Any,
                        ),
                },
                components: BTreeSet::from([ComponentName("CallerComponent".to_string())]),
                agents: BTreeSet::from([AgentTypeName("CoderAgent".to_string())]),
            },
        )]),
    )
}

#[test]
fn component_metadata_grpc_roundtrip_preserves_tool_envelope() {
    let metadata = metadata_with_tool();
    assert!(metadata.agent_type_ids().is_empty());
    assert!(metadata.tool_type_ids().is_empty());
    let agent_type_ids = BTreeMap::from([(
        AgentTypeName("CoderAgent".to_string()),
        TypeId::try_from(41u32).unwrap(),
    )]);
    let tool_type_ids = BTreeMap::from([(
        ToolName::try_from("grep").unwrap(),
        TypeId::try_from(73u32).unwrap(),
    )]);
    let metadata = metadata.with_type_ids(agent_type_ids.clone(), tool_type_ids.clone());
    let proto: golem_api_grpc::proto::golem::component::ComponentMetadata =
        metadata.clone().try_into().unwrap();
    let decoded = ComponentMetadata::try_from(proto.clone()).unwrap();

    assert_eq!(decoded, metadata);
    assert_eq!(proto.agent_type_ids["CoderAgent"], 41);
    assert_eq!(proto.tool_type_ids["grep"], 73);

    for mut transformed in [
        decoded.with_provision_configs(decoded.agent_type_provision_configs().clone()),
        decoded.with_tools(decoded.tools().clone()),
        decoded.with_tool_middlewares(decoded.tool_middlewares().clone()),
        decoded.with_component_provision_config(decoded.component_provision_config().clone()),
    ] {
        transformed.redact_host_managed_values_for_external();
        assert_eq!(transformed.agent_type_ids(), &agent_type_ids);
        assert_eq!(transformed.tool_type_ids(), &tool_type_ids);
    }

    let replaced = decoded.with_type_ids(BTreeMap::new(), BTreeMap::new());
    assert!(replaced.agent_type_ids().is_empty());
    assert!(replaced.tool_type_ids().is_empty());
    assert_eq!(decoded.agent_type_ids(), &agent_type_ids);
    assert_eq!(decoded.tool_type_ids(), &tool_type_ids);

    let mut zero_agent_id = proto.clone();
    zero_agent_id
        .agent_type_ids
        .insert("CoderAgent".to_string(), 0);
    assert!(
        ComponentMetadata::try_from(zero_agent_id)
            .unwrap_err()
            .contains("zero")
    );
    let mut zero_tool_id = proto.clone();
    zero_tool_id.tool_type_ids.insert("grep".to_string(), 0);
    assert!(
        ComponentMetadata::try_from(zero_tool_id)
            .unwrap_err()
            .contains("zero")
    );

    let mut missing_scope = proto;
    missing_scope
        .tools
        .values_mut()
        .next()
        .unwrap()
        .configuration
        .as_mut()
        .unwrap()
        .binding
        .as_mut()
        .unwrap()
        .config_keys_readable = None;
    let error = ComponentMetadata::try_from(missing_scope).unwrap_err();
    assert!(error.contains("Missing ToolBindingInput.config_keys_readable"));
}

#[test]
fn component_metadata_serializes_tools_under_tools_field() {
    let json = serde_json::to_value(metadata_with_tool()).unwrap();

    assert!(json.get("tools").is_some());
    assert!(json.get("toolDeploymentMetadata").is_none());
}

#[test]
fn component_metadata_response_pairs_declarations_with_optional_type_ids() {
    use crate::model::agent::{AgentMode, Snapshotting};
    use crate::schema::InputSchema;
    use crate::schema::agent::{AgentConstructorSchema, AgentTypeKind};
    use poem_openapi::types::{ParseFromJSON, ToJSON};

    let agent = |name: &str| AgentTypeSchema {
        type_name: AgentTypeName(name.to_string()),
        kind: AgentTypeKind::Regular,
        description: format!("Declaration of {name}"),
        source_language: "rust".to_string(),
        schema: SchemaGraph::empty(),
        constructor: AgentConstructorSchema {
            name: None,
            description: "Create the agent".to_string(),
            prompt_hint: None,
            input_schema: InputSchema::parameters([]),
        },
        methods: vec![],
        dependencies: vec![],
        mode: AgentMode::Durable,
        serial: true,
        http_mount: None,
        snapshotting: Snapshotting::Disabled(golem_schema::Empty {}),
        config: vec![],
        a2a: None,
    };
    let allocated_agent = agent("grep");
    let unallocated_agent = agent("unallocated");
    let tool = ToolDeploymentMetadata {
        definition: sample_tool(),
        configuration: ToolDeclarationConfig {
            tools: Default::default(),
            provision: ToolProvisionConfig::default(),
            binding: Default::default(),
            initial_permissions: Default::default(),
        },
        components: BTreeSet::new(),
        agents: BTreeSet::new(),
    };
    let tools = BTreeMap::from([
        (ToolName::try_from("grep").unwrap(), tool.clone()),
        (ToolName::try_from("unallocated").unwrap(), tool),
    ]);
    let metadata = ComponentMetadata::from_parts_with_tools(
        KnownExports::default(),
        vec![],
        vec![unallocated_agent.clone(), allocated_agent.clone()],
        BTreeMap::new(),
        tools,
    )
    .with_type_ids(
        BTreeMap::from([(
            allocated_agent.type_name.clone(),
            TypeId::try_from(73_u32).unwrap(),
        )]),
        BTreeMap::from([(
            ToolName::try_from("grep").unwrap(),
            TypeId::try_from(211_u32).unwrap(),
        )]),
    );
    let response = ComponentMetadataDto::from(metadata.clone());
    assert_eq!(response.agent_types[0].declaration, unallocated_agent);
    assert_eq!(response.agent_types[0].type_id, None);
    assert_eq!(response.agent_types[1].declaration, allocated_agent);
    assert_eq!(response.agent_types[1].type_id.unwrap().get(), 73);
    assert_eq!(
        response.tools[&ToolName::try_from("grep").unwrap()]
            .type_id
            .unwrap()
            .get(),
        211
    );
    assert_eq!(
        response.tools[&ToolName::try_from("unallocated").unwrap()].type_id,
        None
    );

    let json = serde_json::to_value(&response).unwrap();
    assert!(json.get("rootPackageName").is_none());
    assert!(json.get("rootPackageVersion").is_none());
    assert_eq!(json["agentTypes"][0]["typeId"], serde_json::Value::Null);
    assert_eq!(json["agentTypes"][1]["typeId"], 73);
    assert_eq!(
        json["agentTypes"][1]["declaration"],
        serde_json::to_value(&allocated_agent).unwrap()
    );
    assert_eq!(json["tools"]["grep"]["typeId"], 211);
    assert_eq!(
        json["tools"]["unallocated"]["typeId"],
        serde_json::Value::Null
    );
    assert!(json.get("agentTypeIds").is_none());
    assert!(json.get("toolTypeIds").is_none());
    let poem_json = response.to_json().unwrap();
    assert!(poem_json.get("rootPackageName").is_none());
    assert!(poem_json.get("rootPackageVersion").is_none());
    assert_eq!(poem_json["agentTypes"], json["agentTypes"]);
    assert_eq!(poem_json["tools"]["grep"]["typeId"], 211);
    assert_eq!(
        poem_json["tools"]["unallocated"]["typeId"],
        serde_json::Value::Null
    );
    assert!(poem_json.get("agentTypeIds").is_none());
    assert!(poem_json.get("toolTypeIds").is_none());
    let decoded: ComponentMetadataDto = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(ComponentMetadata::from(decoded), metadata);
    let decoded = ComponentMetadataDto::parse_from_json(Some(poem_json)).unwrap();
    assert_eq!(ComponentMetadata::from(decoded), metadata);

    let mut invalid = json;
    invalid["tools"]["grep"]["typeId"] = serde_json::json!(0);
    assert!(serde_json::from_value::<ComponentMetadataDto>(invalid.clone()).is_err());
    assert!(ComponentMetadataDto::parse_from_json(Some(invalid)).is_err());
    let internal_json = serde_json::to_value(&metadata).unwrap();
    assert_eq!(internal_json["agentTypeIds"]["grep"], 73);
    assert_eq!(internal_json["toolTypeIds"]["grep"], 211);
    assert!(internal_json["agentTypes"][1].get("declaration").is_none());
}

#[test]
fn component_metadata_dto_round_trips_processor_config_defaults() {
    use crate::model::agent::AgentConfigSource;
    use crate::schema::SchemaType;
    use crate::schema::agent::AgentConfigDeclarationSchema;
    use poem_openapi::types::{ParseFromJSON, ToJSON};

    let declaration = OplogProcessorConfigDeclaration {
        schema: SchemaGraph::empty(),
        fields: vec![AgentConfigDeclarationSchema {
            source: AgentConfigSource::Local,
            path: vec!["limit".into()],
            value_type: SchemaType::u32(),
            default_value: Some(SchemaValue::U32(7)),
        }],
    };
    let mut metadata = ComponentMetadata::default();
    metadata.set_oplog_processor_config(declaration.clone());
    let response = ComponentMetadataDto::from(metadata);
    let json = response.to_json().unwrap();
    assert_eq!(
        json["oplogProcessorConfig"],
        serde_json::to_value(&declaration).unwrap()
    );
    let decoded = ComponentMetadataDto::parse_from_json(Some(json)).unwrap();
    assert_eq!(
        ComponentMetadata::from(decoded).oplog_processor_config(),
        Some(&declaration)
    );
}

#[test]
fn component_metadata_binary_roundtrip_preserves_tool_envelope() {
    let metadata = metadata_with_tool();
    let bytes = crate::serialization::serialize(&metadata).unwrap();
    let decoded: ComponentMetadata = crate::serialization::deserialize(&bytes).unwrap();

    assert_eq!(decoded, metadata);
}

#[test]
fn tool_deployment_state_proto_rejects_registered_tool_from_another_revision() {
    let registered_tool = RegisteredTool {
        type_id: crate::model::type_id::TypeId::try_from(1_u32).unwrap(),
        declaration_revision: ToolDeclarationRevision::INITIAL,
        registration: crate::model::tool::ToolRegistration {
            shell: false,
            name: ToolName::try_from("grep").unwrap(),
            deployment_revision: DeploymentRevision::try_from(1_u64).unwrap(),
            release_id: None,
            definition: sample_tool(),
            configuration: ToolDeclarationConfig {
                tools: Default::default(),
                provision: ToolProvisionConfig::default(),
                binding: Default::default(),
                initial_permissions: Default::default(),
            },
            source: ToolSource::Component {
                component_id: ComponentId::new(),
                component_revision: ComponentRevision::try_from(1_u64).unwrap(),
                component_name: ComponentName("tools:grep".to_string()),
            },
            owner_account_id: AccountId(uuid::Uuid::new_v4()),
            owner_account_email: AccountEmail::new("owner@example.com"),
            metadata_version: "0.1.0".to_string(),
            metadata_digest: Default::default(),
            initial_card: None,
        },
    };
    let proto = golem_api_grpc::proto::golem::registry::ToolDeploymentState {
        deployment_revision: 2,
        registered_tools: vec![registered_tool.into()],
        tool_bindings: Vec::new(),
        mcp_imports: Vec::new(),
        tool_middleware_configuration: desert_rust::serialize_to_byte_vec(
            &crate::model::tool_middleware::ToolMiddlewareConfiguration::default(),
        )
        .unwrap(),
        registered_tool_middlewares: Vec::new(),
        tool_declaration_middleware_chains: Vec::new(),
    };

    let decoded = ToolDeploymentState::try_from(proto);

    assert!(
        decoded.is_err(),
        "a coherent deployment snapshot must reject entries from another revision"
    );
}

#[test]
fn tool_deployment_state_proto_rejects_revealable_secrets_outside_readable_scope() {
    let deployment_revision = DeploymentRevision::try_from(1_u64).unwrap();
    let tool_name = ToolName::try_from("grep").unwrap();
    let agent_type_name = AgentTypeName("Agent".to_string());
    let source = ToolSource::Component {
        component_id: ComponentId::new(),
        component_revision: ComponentRevision::try_from(1_u64).unwrap(),
        component_name: ComponentName("tools:grep".to_string()),
    };
    let owner_account_id = AccountId(uuid::Uuid::new_v4());
    let owner_account_email = AccountEmail::new("owner@example.com");
    let definition = sample_tool();
    let metadata_digest =
        crate::model::tool_release::tool_metadata_digest("0.1.0", &definition).unwrap();
    let registered = RegisteredTool {
        type_id: crate::model::type_id::TypeId::try_from(1_u32).unwrap(),
        declaration_revision: ToolDeclarationRevision::INITIAL,
        registration: crate::model::tool::ToolRegistration {
            shell: false,
            name: tool_name.clone(),
            deployment_revision,
            release_id: None,
            definition,
            configuration: ToolDeclarationConfig {
                tools: Default::default(),
                provision: ToolProvisionConfig::default(),
                binding: Default::default(),
                initial_permissions: Default::default(),
            },
            source: source.clone(),
            owner_account_id,
            owner_account_email: owner_account_email.clone(),
            metadata_version: "0.1.0".to_string(),
            metadata_digest,
            initial_card: None,
        },
    };
    let mut registered = registered;
    registered
        .registration
        .configuration
        .binding
        .secret_keys_readable = SecretKeyScope::Keys(BTreeSet::new());
    registered
        .registration
        .configuration
        .binding
        .secret_keys_revealable = SecretKeyScope::All;
    let component_id = ComponentId::new();
    let state = ToolDeploymentState {
        deployment_revision,
        registered_tools: BTreeMap::from([(tool_name.clone(), registered)]),
        tool_bindings: BTreeMap::from([
            (
                ToolBindingOwner::AgentType { agent_type_name },
                BTreeSet::from([tool_name.clone()]),
            ),
            (
                ToolBindingOwner::ComponentBaseline { component_id },
                BTreeSet::from([tool_name]),
            ),
        ]),
        mcp_imports: Vec::new(),
        tool_middleware_configuration: Default::default(),
        registered_tool_middlewares: BTreeMap::new(),
        tool_declaration_middleware_chains: BTreeMap::new(),
    };
    let proto: golem_api_grpc::proto::golem::registry::ToolDeploymentState = state.into();

    let decoded = ToolDeploymentState::try_from(proto);

    assert!(
        decoded.is_err(),
        "declaration revealable secret keys must remain a subset of readable keys"
    );
}

#[test]
fn tool_deployment_state_proto_roundtrip_preserves_coherent_snapshot() {
    let deployment_revision = DeploymentRevision::try_from(1_u64).unwrap();
    let tool_name = ToolName::try_from("workspace-search").unwrap();
    let agent_type_name = AgentTypeName("Agent".to_string());
    let source = ToolSource::Component {
        component_id: ComponentId::new(),
        component_revision: ComponentRevision::try_from(1_u64).unwrap(),
        component_name: ComponentName("tools:grep".to_string()),
    };
    let owner_account_id = AccountId(uuid::Uuid::new_v4());
    let owner_account_email = AccountEmail::new("owner@example.com");
    let definition = sample_tool();
    let metadata_digest =
        crate::model::tool_release::tool_metadata_digest("0.1.0", &definition).unwrap();
    let registered = RegisteredTool {
        type_id: crate::model::type_id::TypeId::try_from(73_u32).unwrap(),
        declaration_revision: ToolDeclarationRevision::try_from(7_u64).unwrap(),
        registration: crate::model::tool::ToolRegistration {
            shell: false,
            name: tool_name.clone(),
            deployment_revision,
            release_id: None,
            definition,
            configuration: ToolDeclarationConfig {
                tools: Default::default(),
                provision: ToolProvisionConfig {
                    env: BTreeMap::from([("LOG_LEVEL".into(), "debug".into())]),
                    ..Default::default()
                },
                binding: ToolBindingInput {
                    parameters: NormalizedJsonValue::new(serde_json::json!({"root": "/workspace"})),
                    ..Default::default()
                },
                initial_permissions:
                    crate::model::component::AgentTypeInitialPermissions::default_for_recipient(
                        crate::model::card::recipient::RecipientPattern::Any,
                    ),
            },
            source: source.clone(),
            owner_account_id,
            owner_account_email: owner_account_email.clone(),
            metadata_version: "0.1.0".to_string(),
            metadata_digest,
            initial_card: Some({
                let mut card =
                    crate::model::component::AgentTypeInitialPermissions::default_for_recipient(
                        crate::model::card::recipient::RecipientPattern::Any,
                    )
                    .to_polymorphic_card();
                card.system_card = false;
                card.parent_ids = vec![crate::model::card::CardId::new()];
                card
            }),
        },
    };
    let component_id = ComponentId::new();
    let state = ToolDeploymentState {
        deployment_revision,
        registered_tools: BTreeMap::from([(tool_name.clone(), registered)]),
        tool_bindings: BTreeMap::from([
            (
                ToolBindingOwner::AgentType { agent_type_name },
                BTreeSet::from([tool_name.clone()]),
            ),
            (
                ToolBindingOwner::ComponentBaseline { component_id },
                BTreeSet::from([tool_name]),
            ),
        ]),
        mcp_imports: Vec::new(),
        tool_middleware_configuration: crate::model::tool_middleware::ToolMiddlewareConfiguration {
            compatibility_mode:
                crate::schema::tool::compatibility::ToolCompatibilityMode::StrictEquality,
            environment_bindings: BTreeMap::from([(
                ToolName::try_from("future-mcp-tool").unwrap(),
                crate::model::tool::ToolBindingInput {
                    middleware: Some(Vec::new()),
                    middleware_merge_mode: Some(
                        crate::model::tool_middleware::ToolMiddlewareMergeMode::Replace,
                    ),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        },
        registered_tool_middlewares: BTreeMap::new(),
        tool_declaration_middleware_chains: BTreeMap::new(),
    };

    let mut unknown_tool_proto: golem_api_grpc::proto::golem::registry::ToolDeploymentState =
        state.clone().into();
    unknown_tool_proto.tool_bindings[0]
        .tool_names
        .push("unknown-tool".into());
    assert!(
        ToolDeploymentState::try_from(unknown_tool_proto).is_err(),
        "reachability must reference a registered declaration"
    );

    let mut duplicate_owner_proto: golem_api_grpc::proto::golem::registry::ToolDeploymentState =
        state.clone().into();
    duplicate_owner_proto
        .tool_bindings
        .push(duplicate_owner_proto.tool_bindings[0].clone());
    assert!(
        ToolDeploymentState::try_from(duplicate_owner_proto).is_err(),
        "reachability owners must be unique"
    );

    let mut duplicate_tool_proto: golem_api_grpc::proto::golem::registry::ToolDeploymentState =
        state.clone().into();
    let duplicate = duplicate_tool_proto.tool_bindings[0].tool_names[0].clone();
    duplicate_tool_proto.tool_bindings[0]
        .tool_names
        .push(duplicate);
    assert!(
        ToolDeploymentState::try_from(duplicate_tool_proto).is_err(),
        "reachable names must be unique"
    );

    let proto: golem_api_grpc::proto::golem::registry::ToolDeploymentState = state.clone().into();
    assert_eq!(proto.registered_tools[0].type_id, 73);
    assert_eq!(proto.registered_tools[0].name, "workspace-search");
    assert_eq!(proto.registered_tools[0].declaration_revision, 7);
    assert!(proto.registered_tools[0].source.is_some());
    assert!(proto.registered_tools[0].tagged_source.is_some());
    assert_eq!(proto.tool_bindings[0].tool_names, vec!["workspace-search"]);
    let decoded = ToolDeploymentState::try_from(proto.clone()).unwrap();

    assert_eq!(decoded, state);
    let decoded_tool = &decoded.registered_tools[&ToolName::try_from("workspace-search").unwrap()];
    assert_eq!(decoded_tool.registration.definition.name(), Some("grep"));
    let bytes = crate::serialization::serialize(decoded_tool).unwrap();
    assert_eq!(
        crate::serialization::deserialize::<RegisteredTool>(&bytes).unwrap(),
        *decoded_tool
    );

    let mut zero_id_proto = proto.clone();
    zero_id_proto.registered_tools[0].type_id = 0;
    assert!(ToolDeploymentState::try_from(zero_id_proto).is_err());

    let registered = state.registered_tools.values().next().unwrap();
    let mut json = serde_json::to_value(registered).unwrap();
    assert_eq!(json["typeId"], 73);
    assert_eq!(json["name"], "workspace-search");
    assert_eq!(json["declarationRevision"], 7);
    assert!(json.get("registration").is_none());
    assert!(json.get("definition").is_some());
    assert_eq!(
        serde_json::from_value::<RegisteredTool>(json.clone()).unwrap(),
        *registered
    );
    json.as_object_mut().unwrap().remove("typeId");
    assert!(serde_json::from_value::<RegisteredTool>(json).is_err());

    let mut middleware_state = state.clone();
    let owner = middleware_state
        .tool_bindings
        .keys()
        .find(|owner| matches!(owner, ToolBindingOwner::AgentType { .. }))
        .unwrap()
        .clone();
    let tool_name = middleware_state.tool_bindings[&owner]
        .iter()
        .next()
        .unwrap()
        .clone();
    let key = CanonicalAgentSecretPath(vec!["allowed".to_string()]);
    let allowed = SecretKeyScope::Keys(BTreeSet::from([key]));
    let binding = &mut middleware_state
        .registered_tools
        .get_mut(&tool_name)
        .unwrap()
        .registration
        .configuration
        .binding;
    binding.secret_keys_readable = allowed.clone();
    binding.secret_keys_revealable = allowed.clone();
    let middleware_name = ToolMiddlewareName::try_from("audit").unwrap();
    let middleware_definition = ToolMiddleware {
        name: middleware_name.to_string(),
        version: "1.0.0".to_string(),
        aliases: Vec::new(),
        doc: Doc::default(),
        parameter_schema: SchemaGraph::empty(),
        scope: ToolMiddlewareScope::Universal,
    };
    let middleware = RegisteredToolMiddleware {
        deployment_revision,
        release_id: None,
        metadata_digest: crate::model::tool_middleware_release::tool_middleware_metadata_digest(
            "0.1.0",
            &middleware_definition,
        )
        .unwrap(),
        definition: middleware_definition,
        provision: ToolProvisionConfig::default(),
        source: ToolMiddlewareSource::Component {
            component_id: ComponentId::new(),
            component_revision: ComponentRevision::INITIAL,
            component_name: ComponentName("middleware:audit".to_string()),
        },
        owner_account_id: AccountId::new(),
        owner_account_email: AccountEmail::new("middleware@example.com"),
        metadata_version: "0.1.0".to_string(),
    };
    middleware_state
        .registered_tool_middlewares
        .insert(middleware_name, middleware.clone());
    let effective_definition = middleware_state.registered_tools[&tool_name]
        .registration
        .definition
        .clone();
    middleware_state.tool_declaration_middleware_chains.insert(
        tool_name.clone(),
        CompiledToolDeclarationMiddlewareChain {
            deployment_revision,
            tool_name: tool_name.clone(),
            effective_definition: effective_definition.clone(),
            occurrences: vec![CompiledToolMiddlewareOccurrence {
                middleware,
                parameters: TypedSchemaValue::new(
                    SchemaGraph::empty(),
                    SchemaValue::Record { fields: Vec::new() },
                ),
                provision: ToolProvisionConfig::default(),
                config_keys_readable: Default::default(),
                secret_keys_readable: allowed.clone(),
                secret_keys_revealable: allowed.clone(),
                filesystem_access: ToolFilesystemAccess::Unset,
                expected_definition: None,
                presented_definition: None,
                next_effective_definition: effective_definition,
                compatibility: None,
            }],
        },
    );
    let valid_middleware_proto: golem_api_grpc::proto::golem::registry::ToolDeploymentState =
        middleware_state.clone().into();
    assert!(ToolDeploymentState::try_from(valid_middleware_proto).is_ok());

    let hosted = middleware_state
        .declaration_activation(&tool_name, &owner)
        .unwrap()
        .unwrap();
    let mut no_callers = middleware_state.clone();
    no_callers.tool_bindings.clear();
    let standalone = no_callers
        .declaration_activation(&tool_name, &ToolBindingOwner::Declaration)
        .unwrap()
        .unwrap();
    assert_eq!(standalone.registered_tool, hosted.registered_tool);
    assert_eq!(standalone.binding.parameters, hosted.binding.parameters);
    assert_eq!(standalone.binding.secret_keys_readable, allowed);
    assert_eq!(standalone.binding.secret_keys_revealable, allowed);
    assert_eq!(
        standalone.middleware_chain.as_ref().unwrap().occurrences,
        hosted.middleware_chain.as_ref().unwrap().occurrences
    );

    let mut excessive_readable = middleware_state.clone();
    excessive_readable
        .tool_declaration_middleware_chains
        .get_mut(&tool_name)
        .unwrap()
        .occurrences[0]
        .secret_keys_readable = SecretKeyScope::All;
    assert!(
        ToolDeploymentState::try_from(
            golem_api_grpc::proto::golem::registry::ToolDeploymentState::from(excessive_readable)
        )
        .is_err()
    );

    let mut excessive_revealable = middleware_state.clone();
    excessive_revealable
        .registered_tools
        .get_mut(&tool_name)
        .unwrap()
        .registration
        .configuration
        .binding
        .secret_keys_revealable = SecretKeyScope::Keys(BTreeSet::new());
    assert!(
        ToolDeploymentState::try_from(
            golem_api_grpc::proto::golem::registry::ToolDeploymentState::from(excessive_revealable)
        )
        .is_err()
    );

    let mut revealable_outside_readable = middleware_state;
    revealable_outside_readable
        .tool_declaration_middleware_chains
        .get_mut(&tool_name)
        .unwrap()
        .occurrences[0]
        .secret_keys_readable = SecretKeyScope::Keys(BTreeSet::new());
    assert!(
        ToolDeploymentState::try_from(
            golem_api_grpc::proto::golem::registry::ToolDeploymentState::from(
                revealable_outside_readable
            )
        )
        .is_err()
    );

    let mut missing_owner_proto = proto;
    missing_owner_proto.tool_bindings[0].owner = None;
    let error = ToolDeploymentState::try_from(missing_owner_proto).unwrap_err();
    assert!(error.contains("missing tool reachability owner"));
}

#[test]
fn tool_deployment_state_proto_roundtrip_preserves_host_source() {
    let deployment_revision = DeploymentRevision::INITIAL;
    let tool_name = ToolName::try_from("grep").unwrap();
    let definition = sample_tool();
    let metadata_version = "0.1.0".to_string();
    let state = ToolDeploymentState {
        deployment_revision,
        registered_tools: BTreeMap::from([(
            tool_name.clone(),
            RegisteredTool {
                type_id: crate::model::type_id::TypeId::try_from(1_u32).unwrap(),
                declaration_revision: ToolDeclarationRevision::INITIAL,
                registration: crate::model::tool::ToolRegistration {
                    shell: false,
                    name: tool_name,
                    deployment_revision,
                    release_id: None,
                    metadata_digest: crate::model::tool_release::tool_metadata_digest(
                        &metadata_version,
                        &definition,
                    )
                    .unwrap(),
                    definition,
                    configuration: ToolDeclarationConfig {
                        tools: Default::default(),
                        provision: ToolProvisionConfig::default(),
                        binding: Default::default(),
                        initial_permissions: Default::default(),
                    },
                    source: ToolSource::Host {
                        host_tool_id: crate::model::tool::HostToolId::try_from(
                            "host-search".to_string(),
                        )
                        .unwrap(),
                        implementation_version: "host-v1".to_string(),
                    },
                    owner_account_id: AccountId::SYSTEM,
                    owner_account_email: AccountEmail::new("system@golem.cloud"),
                    metadata_version,
                    initial_card: None,
                },
            },
        )]),
        tool_bindings: BTreeMap::new(),
        mcp_imports: vec![crate::model::mcp_import::McpImport {
            url: "http://internal.example/mcp".to_string(),
            auth: Some(crate::model::mcp_import::McpImportAuth {
                kind: crate::model::mcp_import::McpInlineCredentialKind::Bearer,
                credential_digest: crate::model::diff::Hash::new(blake3::hash(b"credential")),
            }),
            security_scheme: None,
            prefix: Some("upstream".to_string()),
            include: Some(Vec::new()),
            exclude: None,
            version: Some(crate::base_model::mcp_import::PROTOCOL_VERSION.to_string()),
            initial_card: Some(
                crate::model::component::AgentTypeInitialPermissions::from_patterns(
                    vec![],
                    vec![],
                    vec![],
                    vec![],
                ),
            ),
            issued_initial_card: Some({
                let mut card = crate::model::component::AgentTypeInitialPermissions::from_patterns(
                    vec![],
                    vec![],
                    vec![],
                    vec![],
                )
                .to_polymorphic_card();
                card.parent_ids = vec![crate::model::card::CardId::new()];
                card
            }),
        }],
        tool_middleware_configuration: Default::default(),
        registered_tool_middlewares: BTreeMap::new(),
        tool_declaration_middleware_chains: BTreeMap::new(),
    };

    let proto: golem_api_grpc::proto::golem::registry::ToolDeploymentState = state.clone().into();
    assert!(proto.registered_tools[0].source.is_none());
    assert!(proto.registered_tools[0].tagged_source.is_some());

    assert_eq!(ToolDeploymentState::try_from(proto).unwrap(), state);
    let bytes = crate::serialization::serialize(&state).unwrap();
    assert_eq!(
        crate::serialization::deserialize::<ToolDeploymentState>(&bytes).unwrap(),
        state
    );
    let json = serde_json::to_string(&state).unwrap();
    assert_eq!(
        serde_json::from_str::<ToolDeploymentState>(&json).unwrap(),
        state
    );
}

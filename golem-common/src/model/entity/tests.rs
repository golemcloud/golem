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
use crate::base_model::caller::test_support::sample_caller;
use crate::base_model::caller::{AgentPrincipal, Principal};
use crate::model::AgentId;
use crate::model::account::{AccountEmail, AccountId};
use crate::model::agent::AgentTypeName;
use crate::model::component::{ComponentName, InstalledPlugin, PluginPriority};
use crate::model::environment::EnvironmentId;
use crate::model::invocation_session_public::{
    MAX_ENV_OVERLAY_BYTES, MAX_ENV_OVERLAY_ENTRIES, validate_env_overlay,
};
use crate::model::json::NormalizedJsonValue;
use crate::model::tool::{SecretKeyScope, ToolSource};
use crate::schema::tool::CommandTree;
use std::collections::BTreeMap;
use test_r::test;
use uuid::Uuid;

fn tool_definition() -> Tool {
    Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree { nodes: Vec::new() },
        schema: crate::schema::SchemaGraph::empty(),
    }
}

fn owner() -> OwnedAgentId {
    OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 1))
}

fn activation() -> EntityActivation {
    let component_id = ComponentId::new();
    let component_revision = ComponentRevision::try_from(7_u64).unwrap();
    let deployment_revision = DeploymentRevision::try_from(11_u64).unwrap();
    let source = ToolSource::Component {
        component_id,
        component_revision,
        component_name: ComponentName("tools:search".to_string()),
    };
    let binding = CompiledToolBinding {
        deployment_revision,
        release_id: None,
        owner: crate::model::tool::ToolBindingOwner::AgentType {
            agent_type_name: AgentTypeName("Example".to_string()),
        },
        tool_name: ToolName::try_from("search").unwrap(),
        version: "1.0.0".to_string(),
        metadata_version: "0.1.0".to_string(),
        metadata_digest: Default::default(),
        account_id: AccountId::new(),
        account_email: AccountEmail::new("owner@example.com"),
        parameters: NormalizedJsonValue::new(serde_json::json!({})),
        config_keys_readable: crate::model::tool::ConfigKeyScope::All,
        secret_keys_readable: SecretKeyScope::All,
        secret_keys_revealable: SecretKeyScope::All,
        filesystem_access: crate::model::tool::ToolFilesystemAccess::Unset,
        source,
        shell: false,
    };

    EntityActivation::new(
        ExecutableTarget::new(component_id, component_revision),
        deployment_revision,
        EntityActivationPolicy::Tool {
            implementation_name: binding.tool_name.clone(),
            provision: ToolProvisionConfig::default(),
            binding: Box::new(binding),
            mcp_import: None,
        },
        FilesystemCapability::Incapable,
    )
    .unwrap()
}

fn middleware_activation() -> EntityActivation {
    EntityActivation::new(
        ExecutableTarget::new(
            ComponentId::new(),
            ComponentRevision::try_from(9_u64).unwrap(),
        ),
        DeploymentRevision::try_from(12_u64).unwrap(),
        EntityActivationPolicy::ToolMiddleware {
            middleware_name: ToolMiddlewareName::try_from("audit").unwrap(),
            provision: ToolProvisionConfig::default(),
            config_keys_readable: crate::model::tool::ConfigKeyScope::All,
            secret_keys_readable: SecretKeyScope::All,
            secret_keys_revealable: SecretKeyScope::All,
            filesystem_access: ToolFilesystemAccess::Unset,
        },
        FilesystemCapability::Incapable,
    )
    .unwrap()
}

fn host_activation() -> EntityActivation {
    let component_activation = activation();
    let deployment_revision = component_activation.deployment_revision;
    let mut policy = component_activation.policy;
    let host_tool_id = HostToolId::try_from("native-search".to_string()).unwrap();
    let implementation_version = "1.2.3".to_string();
    let EntityActivationPolicy::Tool { binding, .. } = &mut policy else {
        unreachable!()
    };
    binding.source = ToolSource::Host {
        host_tool_id: host_tool_id.clone(),
        implementation_version: implementation_version.clone(),
    };

    EntityActivation::new_host(
        host_tool_id,
        implementation_version,
        deployment_revision,
        policy,
        FilesystemCapability::Incapable,
    )
    .unwrap()
}

#[test]
fn equal_tool_and_middleware_names_are_distinct_selectors() {
    let tool = AgentEntity::Tool(ToolName::try_from("search").unwrap());
    let middleware = AgentEntity::ToolMiddleware(ToolMiddlewareName::try_from("search").unwrap());

    assert_ne!(tool, middleware);
}

#[test]
fn entity_ids_project_to_the_unchanged_owner() {
    let owner = owner();
    let entity_id = OwnedAgentEntityId {
        owner: owner.clone(),
        entity: AgentEntity::Tool(ToolName::try_from("search").unwrap()),
    };
    let invocation_id =
        EntityInvocationId::new(entity_id.clone(), OplogIndex::from_u64(42)).unwrap();

    assert_eq!(entity_id.owner_id(), &owner);
    assert_eq!(invocation_id.owner_id(), &owner);
    assert_eq!(invocation_id.start_index(), OplogIndex::from_u64(42));
}

#[test]
fn entity_invocation_id_json_roundtrip_is_structured() {
    let invocation_id = EntityInvocationId::new(
        OwnedAgentEntityId {
            owner: owner(),
            entity: AgentEntity::Tool(ToolName::try_from("search").unwrap()),
        },
        OplogIndex::from_u64(42),
    )
    .unwrap();

    let json = serde_json::to_value(&invocation_id).unwrap();
    let decoded: EntityInvocationId = serde_json::from_value(json.clone()).unwrap();

    assert_eq!(decoded, invocation_id);
    assert_eq!(json["entityId"]["entity"]["kind"], "tool");
    assert_eq!(json["entityId"]["entity"]["name"], "search");
    assert_eq!(json["startIndex"], 42);
}

#[test]
fn entity_invocation_id_protobuf_roundtrip_is_structured() {
    let invocation_id = EntityInvocationId::new(
        OwnedAgentEntityId {
            owner: owner(),
            entity: AgentEntity::ToolMiddleware(ToolMiddlewareName::try_from("audit").unwrap()),
        },
        OplogIndex::from_u64(84),
    )
    .unwrap();

    let protobuf: golem_api_grpc::proto::golem::worker::EntityInvocationId =
        invocation_id.clone().into();
    let decoded: EntityInvocationId = protobuf.try_into().unwrap();

    assert_eq!(decoded, invocation_id);
}

#[test]
fn entity_invocation_id_converts_to_its_card_reference_and_back() {
    let owner = owner();
    let fingerprint = AgentFingerprint(Uuid::from_u128(37));
    for entity in [
        AgentEntity::Tool(ToolName::try_from("search").unwrap()),
        AgentEntity::ToolMiddleware(ToolMiddlewareName::try_from("search").unwrap()),
    ] {
        let invocation_id = EntityInvocationId::new(
            OwnedAgentEntityId {
                owner: owner.clone(),
                entity: entity.clone(),
            },
            OplogIndex::from_u64(59),
        )
        .unwrap();

        let card_ref = invocation_id.card_ref(fingerprint);

        assert_eq!(card_ref.environment_id(), owner.environment_id);
        assert_eq!(card_ref.agent_id(), owner.agent_id);
        assert_eq!(card_ref.fingerprint(), fingerprint);
        assert_eq!(card_ref.entity(), &entity);
        assert_eq!(card_ref.start_index(), OplogIndex::from_u64(59));
        assert_eq!(EntityInvocationId::from(&card_ref), invocation_id);
    }
}

fn owner_principal(owner: &OwnedAgentId) -> Principal {
    Principal::Agent(AgentPrincipal::of_agent(
        "https://golem.example".to_string(),
        owner.agent_id,
        crate::model::AgentFingerprint(uuid::Uuid::from_u128(0xf1)),
        AgentTypeName("Relay".to_string()),
        owner.environment_id,
    ))
}

#[test]
fn entity_invocation_request_binary_roundtrip_preserves_activation() {
    let activation = activation();
    let request = EntityInvocationRequest {
        entity: AgentEntity::Tool(ToolName::try_from("search").unwrap()),
        call_mode: EntityCallMode::Asynchronous,
        operation: EntityInvocationDescriptor::Tool(ToolInvocationDescriptor {
            attempt_ordinal: 7,
            command_path: vec!["files".to_string(), "search".to_string()],
            args: vec![
                crate::model::card::ToolArgPattern::LongFlag {
                    name: crate::model::card::ToolIdentifier("ignore-case".into()),
                    value: None,
                },
                crate::model::card::ToolArgPattern::Positional(
                    crate::model::card::ToolInvocationValue::Literal("needle".into()),
                ),
                crate::model::card::ToolArgPattern::Positional(
                    crate::model::card::ToolInvocationValue::Opaque,
                ),
            ],
            has_stdin: true,
            has_stdout: true,
            declares_stdout: true,
            has_stderr: true,
            declares_stderr: true,
            output_contract: ToolOutputContract {
                result: None,
                errors: Vec::new(),
            },
        }),
        caller: sample_caller(),
        plan: EntityInvocationPlanReference::Root {
            plan: EntityInvocationPlan::new(vec![EntityInvocationPlanLayer::Tool { activation }])
                .unwrap(),
        },
        authority_wallet: Vec::new(),
        env_overlay: [
            ("TERM".to_string(), "xterm-256color".to_string()),
            ("COLUMNS".to_string(), "132".to_string()),
        ]
        .into_iter()
        .collect(),
    };

    let bytes = desert_rust::serialize_to_byte_vec(&request).unwrap();
    let decoded: EntityInvocationRequest = desert_rust::deserialize(&bytes).unwrap();

    assert_eq!(decoded, request);
    assert_eq!(decoded.caller, sample_caller());
}

#[test]
fn entity_invocation_plan_roundtrip_and_descendant_reference_do_not_repeat_plan() {
    let parameters = TypedSchemaValue::new(
        crate::schema::SchemaGraph::anonymous(crate::schema::SchemaType::string()),
        crate::schema::SchemaValue::String("outer".to_string()),
    );
    let definition = tool_definition();
    let plan = EntityInvocationPlan::new(vec![
        EntityInvocationPlanLayer::Middleware {
            activation: middleware_activation(),
            parameters: parameters.clone(),
            skip_on_cache_hit: false,
            expected_definition: None,
            presented_definition: None,
            next_effective_definition: definition.clone(),
            compatibility: None,
        },
        EntityInvocationPlanLayer::Middleware {
            activation: middleware_activation(),
            parameters: TypedSchemaValue::new(
                crate::schema::SchemaGraph::anonymous(crate::schema::SchemaType::u64()),
                crate::schema::SchemaValue::U64(7),
            ),
            skip_on_cache_hit: false,
            expected_definition: None,
            presented_definition: None,
            next_effective_definition: definition,
            compatibility: None,
        },
        EntityInvocationPlanLayer::Tool {
            activation: host_activation(),
        },
    ])
    .unwrap();
    let root = EntityInvocationPlanReference::Root { plan: plan.clone() };
    let descendant = EntityInvocationPlanReference::Descendant {
        root_start_index: OplogIndex::from_u64(41),
        position: 1,
    };

    let root_bytes = desert_rust::serialize_to_byte_vec(&root).unwrap();
    let descendant_bytes = desert_rust::serialize_to_byte_vec(&descendant).unwrap();
    let decoded: EntityInvocationPlanReference = desert_rust::deserialize(&root_bytes).unwrap();

    assert_eq!(decoded, root);
    let EntityInvocationPlanLayer::Middleware {
        parameters: decoded_parameters,
        ..
    } = plan.layer(0).unwrap()
    else {
        panic!("outer layer must be middleware")
    };
    assert_eq!(decoded_parameters, &parameters);
    assert!(matches!(
        plan.layer(2).unwrap().activation().source(),
        EntityActivationSource::Host { .. }
    ));
    assert!(descendant_bytes.len() < root_bytes.len());
}

#[test]
fn entity_invocation_plan_validates_each_middleware_policy_against_recorded_leaf() {
    use crate::model::agent_secret::CanonicalAgentSecretPath;
    use std::collections::BTreeSet;

    let scope = |keys: &[&str]| {
        SecretKeyScope::Keys(BTreeSet::from_iter(
            keys.iter()
                .map(|key| CanonicalAgentSecretPath(vec![(*key).to_string()])),
        ))
    };
    let set_middleware_scopes =
        |mut activation: EntityActivation, readable: SecretKeyScope, revealable: SecretKeyScope| {
            let EntityActivationPolicy::ToolMiddleware {
                secret_keys_readable,
                secret_keys_revealable,
                ..
            } = &mut activation.policy
            else {
                unreachable!()
            };
            *secret_keys_readable = readable;
            *secret_keys_revealable = revealable;
            activation
        };
    let set_leaf_scopes =
        |mut activation: EntityActivation, readable: SecretKeyScope, revealable: SecretKeyScope| {
            let EntityActivationPolicy::Tool { binding, .. } = &mut activation.policy else {
                unreachable!()
            };
            binding.secret_keys_readable = readable;
            binding.secret_keys_revealable = revealable;
            activation
        };
    let plan = |middlewares: Vec<EntityActivation>, leaf: EntityActivation| {
        let mut layers = middlewares
            .into_iter()
            .map(|activation| EntityInvocationPlanLayer::Middleware {
                activation,
                parameters: TypedSchemaValue::new(
                    crate::schema::SchemaGraph::anonymous(crate::schema::SchemaType::tuple(
                        Vec::new(),
                    )),
                    crate::schema::SchemaValue::Tuple {
                        elements: Vec::new(),
                    },
                ),
                skip_on_cache_hit: false,
                expected_definition: None,
                presented_definition: None,
                next_effective_definition: tool_definition(),
                compatibility: None,
            })
            .collect::<Vec<_>>();
        layers.push(EntityInvocationPlanLayer::Tool { activation: leaf });
        EntityInvocationPlan::new(layers)
    };

    let leaf = set_leaf_scopes(activation(), scope(&["a", "b"]), scope(&["a"]));
    assert!(
        plan(
            vec![
                set_middleware_scopes(middleware_activation(), scope(&["a"]), scope(&["a"])),
                set_middleware_scopes(middleware_activation(), scope(&["b"]), scope(&[])),
            ],
            leaf.clone(),
        )
        .is_ok()
    );
    assert!(
        plan(
            vec![set_middleware_scopes(
                middleware_activation(),
                scope(&["outside"]),
                scope(&[]),
            )],
            leaf.clone(),
        )
        .is_err(),
        "middleware readable scope must not exceed the recorded leaf"
    );
    assert!(
        plan(
            vec![set_middleware_scopes(
                middleware_activation(),
                scope(&["a"]),
                scope(&["b"]),
            )],
            leaf.clone(),
        )
        .is_err(),
        "middleware revealable scope must not exceed the recorded leaf"
    );
    assert!(
        plan(
            vec![set_middleware_scopes(
                middleware_activation(),
                scope(&[]),
                scope(&["a"]),
            )],
            leaf,
        )
        .is_err(),
        "middleware revealable scope must remain within its readable scope"
    );
}

#[test]
fn entity_invocation_plan_rejects_middleware_activation_in_tool_layer() {
    let result = EntityInvocationPlan::new(vec![EntityInvocationPlanLayer::Tool {
        activation: middleware_activation(),
    }]);

    assert!(result.is_err());
}

#[test]
fn entity_invocation_plan_rejects_tool_activation_in_middleware_layer() {
    let result = EntityInvocationPlan::new(vec![
        EntityInvocationPlanLayer::Middleware {
            activation: activation(),
            parameters: TypedSchemaValue::new(
                crate::schema::SchemaGraph::anonymous(crate::schema::SchemaType::tuple(Vec::new())),
                crate::schema::SchemaValue::Tuple {
                    elements: Vec::new(),
                },
            ),
            skip_on_cache_hit: false,
            expected_definition: None,
            presented_definition: None,
            next_effective_definition: tool_definition(),
            compatibility: None,
        },
        EntityInvocationPlanLayer::Tool {
            activation: activation(),
        },
    ]);

    assert!(result.is_err());
}

#[test]
fn invocation_scope_protobuf_roundtrip_preserves_activation_fingerprint() {
    let owner = owner();
    let scope = EntityInvocationScope::new(
        EntityInvocationId::new(
            OwnedAgentEntityId {
                owner: owner.clone(),
                entity: AgentEntity::Tool(ToolName::try_from("search").unwrap()),
            },
            OplogIndex::from_u64(84),
        )
        .unwrap(),
        OplogIndex::from_u64(81),
        Arc::new(activation()),
        owner_principal(&owner),
        InvocationExecutionMode::ReplayingCompleted,
        InvocationId(uuid::Uuid::from_u128(0x0123456789abcdef_fedcba9876543210)),
        true,
        InvocationId(uuid::Uuid::from_u128(0x0123456789abcdef_fedcba9876543211)),
    )
    .unwrap();

    let protobuf: golem_api_grpc::proto::golem::worker::EntityInvocationScope =
        scope.clone().into();
    let execution_id = protobuf.idempotency_key.as_ref().unwrap();
    assert_eq!(execution_id.high_bits, 0x0123456789abcdef);
    assert_eq!(execution_id.low_bits, 0xfedcba9876543210);
    let session_id = protobuf.stream_session_idempotency_key.as_ref().unwrap();
    assert_eq!(session_id.high_bits, 0x0123456789abcdef);
    assert_eq!(session_id.low_bits, 0xfedcba9876543211);
    let decoded: EntityInvocationScope = protobuf.try_into().unwrap();
    let json = serde_json::to_string(&scope).unwrap();
    let json_decoded: EntityInvocationScope = serde_json::from_str(&json).unwrap();

    assert_eq!(decoded, scope);
    assert_eq!(json_decoded, scope);
    assert_eq!(
        scope.idempotency_key().0.as_u128(),
        0x0123456789abcdef_fedcba9876543210
    );
    assert_eq!(
        scope.stream_session_idempotency_key().0.as_u128(),
        0x0123456789abcdef_fedcba9876543211
    );
    assert_eq!(scope.mode(), InvocationExecutionMode::ReplayingCompleted);
    assert!(scope.logical_key_positions());
    for field in ["idempotencyKey", "streamSessionIdempotencyKey"] {
        let mut invalid = serde_json::to_value(&scope).unwrap();
        invalid[field] = serde_json::json!("arbitrary-session-seed");
        assert!(serde_json::from_value::<EntityInvocationScope>(invalid).is_err());
    }
}

#[test]
fn invocation_scope_protobuf_requires_idempotency_key() {
    let owner = owner();
    let scope = EntityInvocationScope::new(
        EntityInvocationId::new(
            OwnedAgentEntityId {
                owner: owner.clone(),
                entity: AgentEntity::Tool(ToolName::try_from("search").unwrap()),
            },
            OplogIndex::from_u64(84),
        )
        .unwrap(),
        OplogIndex::from_u64(81),
        Arc::new(activation()),
        owner_principal(&owner),
        InvocationExecutionMode::Live,
        InvocationId(uuid::Uuid::from_u128(0x0123456789abcdef_fedcba9876543212)),
        false,
        InvocationId(uuid::Uuid::from_u128(0x0123456789abcdef_fedcba9876543213)),
    )
    .unwrap();
    let mut protobuf: golem_api_grpc::proto::golem::worker::EntityInvocationScope = scope.into();
    protobuf.idempotency_key = None;

    assert_eq!(
        EntityInvocationScope::try_from(protobuf).unwrap_err(),
        "Missing EntityInvocationScope.idempotency_key"
    );
}

#[test]
fn middleware_invocation_scope_roundtrips_through_binary_and_protobuf() {
    let owner = owner();
    let middleware_activation = Arc::new(middleware_activation());
    let scope = EntityInvocationScope::new(
        EntityInvocationId::new(
            OwnedAgentEntityId {
                owner: owner.clone(),
                entity: AgentEntity::ToolMiddleware(ToolMiddlewareName::try_from("audit").unwrap()),
            },
            OplogIndex::from_u64(91),
        )
        .unwrap(),
        OplogIndex::from_u64(84),
        middleware_activation.clone(),
        owner_principal(&owner),
        InvocationExecutionMode::ReplayingIncomplete,
        InvocationId(uuid::Uuid::from_u128(0x0123456789abcdef_fedcba9876543214)),
        true,
        InvocationId(uuid::Uuid::from_u128(0x0123456789abcdef_fedcba9876543215)),
    )
    .unwrap();
    let request = EntityInvocationRequest {
        entity: scope.invocation_id().entity().clone(),
        call_mode: EntityCallMode::Synchronous,
        operation: EntityInvocationDescriptor::Tool(ToolInvocationDescriptor {
            attempt_ordinal: 1,
            command_path: vec!["test".to_string()],
            args: Vec::new(),
            has_stdin: false,
            has_stdout: false,
            declares_stdout: false,
            has_stderr: false,
            declares_stderr: false,
            output_contract: ToolOutputContract {
                result: None,
                errors: Vec::new(),
            },
        }),
        caller: crate::base_model::caller::Caller::entry(scope.calling_principal().clone()),
        plan: EntityInvocationPlanReference::Root {
            plan: EntityInvocationPlan::new(vec![
                EntityInvocationPlanLayer::Middleware {
                    activation: middleware_activation.as_ref().clone(),
                    parameters: TypedSchemaValue::new(
                        crate::schema::SchemaGraph::anonymous(crate::schema::SchemaType::tuple(
                            Vec::new(),
                        )),
                        crate::schema::SchemaValue::Tuple {
                            elements: Vec::new(),
                        },
                    ),
                    skip_on_cache_hit: false,
                    expected_definition: None,
                    presented_definition: None,
                    next_effective_definition: tool_definition(),
                    compatibility: None,
                },
                EntityInvocationPlanLayer::Tool {
                    activation: activation(),
                },
            ])
            .unwrap(),
        },
        authority_wallet: Vec::new(),
        env_overlay: Default::default(),
    };

    let request_bytes = desert_rust::serialize_to_byte_vec(&request).unwrap();
    assert_eq!(
        desert_rust::deserialize::<EntityInvocationRequest>(&request_bytes).unwrap(),
        request
    );
    let protobuf: golem_api_grpc::proto::golem::worker::EntityInvocationScope =
        scope.clone().into();
    assert_eq!(EntityInvocationScope::try_from(protobuf).unwrap(), scope);
}

#[test]
fn activation_protobuf_rejects_content_that_does_not_match_fingerprint() {
    let activation = activation();
    let mut protobuf: golem_api_grpc::proto::golem::worker::EntityActivation = activation.into();
    protobuf.fingerprint.as_mut().unwrap().value[0] ^= 1;

    let result = EntityActivation::try_from(protobuf);

    assert_eq!(
        result.unwrap_err(),
        "EntityActivation fingerprint does not match its contents"
    );
}

#[test]
fn mcp_activation_is_pinned_and_bound_to_bridge_revision_and_owner_environment() {
    use crate::model::mcp_import::{McpImportSource, mcp_import_bridge_source};

    let owner = owner();
    let base = host_activation();
    let ToolSource::Host {
        host_tool_id,
        implementation_version,
    } = mcp_import_bridge_source()
    else {
        unreachable!()
    };
    let mut policy = base.policy.clone();
    let EntityActivationPolicy::Tool {
        binding,
        mcp_import,
        ..
    } = &mut policy
    else {
        unreachable!()
    };
    binding.source = mcp_import_bridge_source();
    *mcp_import = Some(Box::new(McpImportActivation {
        source: McpImportSource {
            environment_id: owner.environment_id,
            deployment_revision: base.deployment_revision,
            import_index: 3,
            upstream_tool_name: "Search_Remote".into(),
        },
        protocol_version: "2026-07-28".into(),
        projected_tool: b"projection snapshot".to_vec(),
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
    }));
    let make = |policy| {
        EntityActivation::new_host(
            host_tool_id.clone(),
            implementation_version.clone(),
            base.deployment_revision,
            policy,
            FilesystemCapability::Incapable,
        )
    };
    let activation = make(policy.clone()).unwrap();
    let bytes = desert_rust::serialize_to_byte_vec(&activation).unwrap();
    assert_eq!(
        desert_rust::deserialize::<EntityActivation>(&bytes).unwrap(),
        activation
    );
    let proto: golem_api_grpc::proto::golem::worker::EntityActivation = activation.clone().into();
    assert_eq!(EntityActivation::try_from(proto).unwrap(), activation);

    for mutation in 0..5 {
        let mut changed = policy.clone();
        let EntityActivationPolicy::Tool { mcp_import, .. } = &mut changed else {
            unreachable!()
        };
        match mutation {
            0 => *mcp_import = None,
            1 => {
                mcp_import.as_mut().unwrap().source.deployment_revision = 99_u64.try_into().unwrap()
            }
            2 => mcp_import
                .as_mut()
                .unwrap()
                .source
                .upstream_tool_name
                .clear(),
            3 => mcp_import.as_mut().unwrap().projected_tool.clear(),
            _ => mcp_import.as_mut().unwrap().protocol_version.clear(),
        }
        assert!(make(changed).is_err(), "invalid mutation {mutation}");
    }

    let mut changed = policy.clone();
    let EntityActivationPolicy::Tool { mcp_import, .. } = &mut changed else {
        unreachable!()
    };
    mcp_import.as_mut().unwrap().projected_tool.push(1);
    assert_ne!(
        make(changed).unwrap().fingerprint(),
        activation.fingerprint()
    );

    let make_scope = |owner: OwnedAgentId| {
        EntityInvocationScope::new(
            EntityInvocationId::new(
                OwnedAgentEntityId {
                    owner: owner.clone(),
                    entity: activation.entity(),
                },
                OplogIndex::from_u64(8),
            )
            .unwrap(),
            OplogIndex::from_u64(7),
            Arc::new(activation.clone()),
            owner_principal(&owner),
            InvocationExecutionMode::ReplayingCompleted,
            InvocationId(uuid::Uuid::from_u128(0x0123456789abcdef_fedcba9876543216)),
            true,
            InvocationId(uuid::Uuid::from_u128(0x0123456789abcdef_fedcba9876543217)),
        )
    };
    assert!(make_scope(owner.clone()).is_ok());
    let other_environment = OwnedAgentId {
        environment_id: EnvironmentId::new(),
        ..owner
    };
    assert!(make_scope(other_environment).is_err());
}

#[test]
fn host_activation_roundtrips_through_binary_json_and_protobuf() {
    let activation = host_activation();
    assert!(activation.executable_opt().is_none());

    let bytes = desert_rust::serialize_to_byte_vec(&activation).unwrap();
    assert_eq!(
        desert_rust::deserialize::<EntityActivation>(&bytes).unwrap(),
        activation
    );

    let json = serde_json::to_string(&activation).unwrap();
    assert_eq!(
        serde_json::from_str::<EntityActivation>(&json).unwrap(),
        activation
    );

    let protobuf: golem_api_grpc::proto::golem::worker::EntityActivation =
        activation.clone().into();
    assert!(matches!(
        protobuf.source,
        Some(golem_api_grpc::proto::golem::worker::entity_activation::Source::Host(_))
    ));
    assert_eq!(EntityActivation::try_from(protobuf).unwrap(), activation);
}

#[test]
fn host_activation_rejects_source_policy_identity_mismatches() {
    let activation = host_activation();
    let EntityActivationPolicy::Tool {
        provision, binding, ..
    } = activation.policy
    else {
        unreachable!()
    };

    for (host_tool_id, implementation_version) in [
        (
            HostToolId::try_from("other-host".to_string()).unwrap(),
            "1.2.3".to_string(),
        ),
        (
            HostToolId::try_from("native-search".to_string()).unwrap(),
            "9.9.9".to_string(),
        ),
    ] {
        let result = EntityActivation::new_host(
            host_tool_id,
            implementation_version,
            activation.deployment_revision,
            EntityActivationPolicy::Tool {
                implementation_name: binding.tool_name.clone(),
                provision: provision.clone(),
                binding: binding.clone(),
                mcp_import: None,
            },
            activation.filesystem,
        );
        assert_eq!(
            result.unwrap_err(),
            "Entity host source does not match the tool binding source"
        );
    }
}

#[test]
fn host_activation_rejects_invalid_source_contracts() {
    let activation = host_activation();
    let EntityActivationPolicy::Tool {
        provision, binding, ..
    } = activation.policy
    else {
        unreachable!()
    };
    let host_tool_id = HostToolId::try_from("native-search".to_string()).unwrap();

    assert_eq!(
        EntityActivation::new_host(
            host_tool_id.clone(),
            "  ".to_string(),
            activation.deployment_revision,
            EntityActivationPolicy::Tool {
                implementation_name: binding.tool_name.clone(),
                provision,
                binding,
                mcp_import: None,
            },
            activation.filesystem,
        )
        .unwrap_err(),
        "Entity host source implementation version cannot be empty"
    );

    assert_eq!(
        EntityActivation::new_host(
            host_tool_id,
            "1.2.3".to_string(),
            DeploymentRevision::try_from(12_u64).unwrap(),
            middleware_activation().policy,
            FilesystemCapability::Incapable,
        )
        .unwrap_err(),
        "Host entity activation is not supported for tool middleware"
    );
}

#[test]
fn host_activation_protobuf_rejects_empty_host_tool_id() {
    let mut protobuf: golem_api_grpc::proto::golem::worker::EntityActivation =
        host_activation().into();
    let Some(golem_api_grpc::proto::golem::worker::entity_activation::Source::Host(host)) =
        protobuf.source.as_mut()
    else {
        unreachable!()
    };
    host.host_tool_id.clear();

    assert!(EntityActivation::try_from(protobuf).is_err());
}

#[test]
fn activation_json_rejects_content_that_does_not_match_fingerprint() {
    let mut json = serde_json::to_value(activation()).unwrap();
    json["fingerprint"][0] = serde_json::json!(json["fingerprint"][0].as_u64().unwrap() ^ 1);

    let result = serde_json::from_value::<EntityActivation>(json);

    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("fingerprint does not match")
    );
}

#[test]
fn malformed_tool_middleware_name_is_rejected_by_json() {
    let result =
        serde_json::from_str::<AgentEntity>(r#"{"kind":"toolMiddleware","name":"Not Kebab Case"}"#);

    assert!(result.is_err());
}

#[test]
fn zero_entity_invocation_start_index_is_rejected_by_protobuf() {
    let entity_id = OwnedAgentEntityId {
        owner: owner(),
        entity: AgentEntity::Tool(ToolName::try_from("search").unwrap()),
    };
    let protobuf = golem_api_grpc::proto::golem::worker::EntityInvocationId {
        entity_id: Some(entity_id.into()),
        start_index: 0,
    };

    let result = EntityInvocationId::try_from(protobuf);

    assert_eq!(
        result.unwrap_err(),
        "Entity invocation Start index cannot be zero"
    );
}

#[test]
fn invocation_scope_rejects_parent_that_does_not_precede_invocation_start() {
    let owner = owner();
    let activation = Arc::new(activation());
    let entity_id = OwnedAgentEntityId {
        owner: owner.clone(),
        entity: AgentEntity::Tool(ToolName::try_from("search").unwrap()),
    };
    let principal = owner_principal(&owner);

    for parent_start_index in [OplogIndex::from_u64(42), OplogIndex::from_u64(43)] {
        let scope = EntityInvocationScope::new(
            EntityInvocationId::new(entity_id.clone(), OplogIndex::from_u64(42)).unwrap(),
            parent_start_index,
            activation.clone(),
            principal.clone(),
            InvocationExecutionMode::Live,
            InvocationId(uuid::Uuid::from_u128(0x0123456789abcdef_fedcba9876543218)),
            true,
            InvocationId(uuid::Uuid::from_u128(0x0123456789abcdef_fedcba9876543219)),
        );

        assert!(
            scope.is_err(),
            "a durable parent Start must precede its nested entity invocation Start"
        );
    }
}

#[test]
fn missing_owner_agent_uuid_is_rejected_by_protobuf() {
    let protobuf = golem_api_grpc::proto::golem::worker::OwnedAgentEntityId {
        environment_id: Some(EnvironmentId::new().into()),
        owner_agent_id: Some(golem_api_grpc::proto::golem::worker::AgentId { value: None }),
        entity: Some(AgentEntity::Tool(ToolName::try_from("search").unwrap()).into()),
    };

    let result = OwnedAgentEntityId::try_from(protobuf);

    assert_eq!(result.unwrap_err(), "Missing value in AgentId");
}

#[test]
fn activation_rejects_executable_that_differs_from_binding_source() {
    let activation = activation();
    let result = EntityActivation::new(
        ExecutableTarget::new(
            ComponentId::new(),
            activation.executable_opt().unwrap().component_revision,
        ),
        activation.deployment_revision,
        activation.policy,
        activation.filesystem,
    );

    assert_eq!(
        result.unwrap_err(),
        "Entity executable does not match the tool binding source"
    );
}

#[test]
fn entity_tool_middleware_name_desert_decodes_and_re_encodes_stored_names() {
    // Older versions stored names as sent, so a stored name may break the rules.
    assert!(ToolMiddlewareName::try_from("Audit_Log").is_err());
    let stored = desert_rust::serialize_to_byte_vec(&"Audit_Log".to_string()).unwrap();
    let decoded = desert_rust::deserialize::<ToolMiddlewareName>(&stored).unwrap();
    assert_eq!(decoded.as_str(), "Audit_Log");
    assert_eq!(
        desert_rust::serialize_to_byte_vec(&decoded).unwrap(),
        stored
    );

    let valid = ToolMiddlewareName::try_from("audit-log").unwrap();
    let valid_bytes = desert_rust::serialize_to_byte_vec(&"audit-log".to_string()).unwrap();
    assert_eq!(
        desert_rust::deserialize::<ToolMiddlewareName>(&valid_bytes).unwrap(),
        valid
    );
    assert_eq!(
        desert_rust::serialize_to_byte_vec(&valid).unwrap(),
        valid_bytes
    );

    let entity = AgentEntity::ToolMiddleware(valid);
    let bytes = desert_rust::serialize_to_byte_vec(&entity).unwrap();
    assert_eq!(
        desert_rust::deserialize::<AgentEntity>(&bytes).unwrap(),
        entity
    );
}

#[test]
fn entity_scope_refuses_a_calling_principal_that_is_not_its_owner_agent() {
    use crate::base_model::caller::ToolPrincipal;

    let owner = owner();
    let scope_with = |calling_principal: Principal| {
        EntityInvocationScope::new(
            EntityInvocationId::new(
                OwnedAgentEntityId {
                    owner: owner.clone(),
                    entity: AgentEntity::Tool(ToolName::try_from("search").unwrap()),
                },
                OplogIndex::from_u64(84),
            )
            .unwrap(),
            OplogIndex::from_u64(81),
            Arc::new(activation()),
            calling_principal,
            InvocationExecutionMode::Live,
            InvocationId(uuid::Uuid::from_u128(0x5c0e)),
            false,
            InvocationId(uuid::Uuid::from_u128(0x5c0f)),
        )
    };
    let accepted = scope_with(owner_principal(&owner)).unwrap();

    // Another agent of the owner's type.
    let other_agent = owner_principal(&OwnedAgentId::new(
        owner.environment_id,
        &AgentId::from_parts(7, 2),
    ));
    let owners_tool = Principal::Tool(ToolPrincipal {
        issuer: "https://golem.example".to_string(),
        environment_id: owner.environment_id,
        tool_name: ToolName::try_from("search").unwrap(),
    });
    for refused in [other_agent, owners_tool, Principal::Anonymous] {
        let kind = refused.kind();
        assert_eq!(
            scope_with(refused.clone()).unwrap_err(),
            "Entity invocation calling principal must be its owner agent",
            "{kind} was accepted by the constructor"
        );

        let mut json = serde_json::to_value(&accepted).unwrap();
        json["callingPrincipal"] = serde_json::to_value(&refused).unwrap();
        let error = serde_json::from_value::<EntityInvocationScope>(json)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("calling principal must be its owner agent"),
            "{kind} was accepted from JSON: {error}"
        );

        let mut protobuf: golem_api_grpc::proto::golem::worker::EntityInvocationScope =
            accepted.clone().into();
        protobuf.calling_principal = Some(refused.into());
        assert_eq!(
            EntityInvocationScope::try_from(protobuf).unwrap_err(),
            "Entity invocation calling principal must be its owner agent",
            "{kind} was accepted from protobuf"
        );
    }
}

/// An oplog processor installation with `value` as its one parameter.
fn pinned_processor(grant: u128, value: &str) -> InstalledPlugin {
    InstalledPlugin {
        installation_id: Uuid::from_u128(grant).into(),
        installation_name: format!("processor-{grant}"),
        environment_plugin_grant_id: Some(Uuid::from_u128(grant).into()),
        priority: PluginPriority(0),
        parameters: BTreeMap::from([("callback-url".to_string(), value.to_string())]),
        plugin_registration_id: Some(Uuid::from_u128(0x100).into()),
        plugin_name: "processor".to_string(),
        plugin_version: "1.0.0".to_string(),
        oplog_processor_component_id: Some(Uuid::from_u128(0x101).into()),
        oplog_processor_component_revision: Some(ComponentRevision::INITIAL),
        installed_by: Uuid::from_u128(0x102).into(),
    }
}

/// `activation` with `plugin` pinned in its policy's provision.
fn pinning(activation: EntityActivation, plugin: InstalledPlugin) -> EntityActivation {
    let mut policy = activation.policy.clone();
    let (EntityActivationPolicy::Tool { provision, .. }
    | EntityActivationPolicy::ToolMiddleware { provision, .. }) = &mut policy;
    provision.plugins = vec![plugin];
    EntityActivation::new_with_source(
        activation.source.clone(),
        activation.deployment_revision,
        policy,
        activation.filesystem,
    )
    .unwrap()
}

#[test]
fn an_activation_without_installation_parameters_has_a_fingerprint_over_its_contents() {
    let original = pinning(activation(), pinned_processor(0x41, "tool-value-9c2e"));

    let cleaned = original.without_installation_parameters().unwrap().unwrap();

    let plugins = &cleaned.policy().provision().plugins;
    assert_eq!(plugins.len(), 1);
    assert!(plugins[0].parameters.is_empty());
    assert_eq!(
        plugins[0].environment_plugin_grant_id,
        original.policy().provision().plugins[0].environment_plugin_grant_id
    );
    assert_eq!(cleaned.source, original.source);
    assert_eq!(cleaned.deployment_revision, original.deployment_revision);
    assert_eq!(cleaned.filesystem, original.filesystem);
    assert_ne!(cleaned.fingerprint(), original.fingerprint());
    assert_eq!(
        cleaned,
        EntityActivation::new_with_source(
            cleaned.source.clone(),
            cleaned.deployment_revision,
            cleaned.policy.clone(),
            cleaned.filesystem,
        )
        .unwrap()
    );
    // Both decodings that check the fingerprint accept the cleaned activation.
    let json = serde_json::to_string(&cleaned).unwrap();
    assert_eq!(
        serde_json::from_str::<EntityActivation>(&json).unwrap(),
        cleaned
    );
    let protobuf: golem_api_grpc::proto::golem::worker::EntityActivation = cleaned.clone().into();
    assert_eq!(EntityActivation::try_from(protobuf).unwrap(), cleaned);
    // The activation that ran keeps its parameters.
    assert_eq!(
        original.policy().provision().plugins[0].parameters,
        BTreeMap::from([("callback-url".to_string(), "tool-value-9c2e".to_string())])
    );
}

#[test]
fn an_activation_without_pinned_parameters_does_not_change() {
    assert_eq!(
        activation().without_installation_parameters().unwrap(),
        None
    );
    assert_eq!(
        middleware_activation()
            .without_installation_parameters()
            .unwrap(),
        None
    );
    let mut plugin = pinned_processor(0x42, "unused");
    plugin.parameters.clear();
    assert_eq!(
        pinning(activation(), plugin)
            .without_installation_parameters()
            .unwrap(),
        None
    );
}

#[test]
fn a_plan_without_installation_parameters_cleans_every_layer() {
    let layers = |middleware: EntityActivation, tool: EntityActivation| {
        EntityInvocationPlan::new(vec![
            EntityInvocationPlanLayer::Middleware {
                activation: middleware,
                parameters: TypedSchemaValue::new(
                    crate::schema::SchemaGraph::anonymous(crate::schema::SchemaType::u64()),
                    crate::schema::SchemaValue::U64(7),
                ),
                skip_on_cache_hit: false,
                expected_definition: None,
                presented_definition: None,
                next_effective_definition: tool_definition(),
                compatibility: None,
            },
            EntityInvocationPlanLayer::Tool { activation: tool },
        ])
        .unwrap()
    };
    let plan = layers(
        pinning(
            middleware_activation(),
            pinned_processor(0x43, "middleware-value"),
        ),
        pinning(activation(), pinned_processor(0x44, "tool-value")),
    );

    let cleaned = plan.without_installation_parameters().unwrap().unwrap();

    assert_eq!(cleaned.len(), plan.len());
    cleaned.validate().unwrap();
    for position in 0..plan.len() as u32 {
        let activation = cleaned.layer(position).unwrap().activation();
        assert!(
            activation
                .policy()
                .provision()
                .plugins
                .iter()
                .all(|plugin| plugin.parameters.is_empty())
        );
        assert_ne!(
            activation.fingerprint(),
            plan.layer(position).unwrap().activation().fingerprint()
        );
    }
    assert_eq!(
        layers(middleware_activation(), activation())
            .without_installation_parameters()
            .unwrap(),
        None
    );
}

#[test]
fn env_overlay_validation_bounds_entries_and_bytes() {
    let entries = |count: usize| -> EnvOverlay {
        (0..count)
            .map(|index| (format!("V{index}"), String::new()))
            .collect()
    };
    assert!(validate_env_overlay(&entries(MAX_ENV_OVERLAY_ENTRIES)).is_ok());
    assert!(validate_env_overlay(&entries(MAX_ENV_OVERLAY_ENTRIES + 1)).is_err());

    // Names count toward the byte limit as well as values.
    let sized = |bytes: usize| -> EnvOverlay {
        BTreeMap::from([("TERM".to_string(), "x".repeat(bytes - "TERM".len()))])
    };
    assert!(validate_env_overlay(&sized(MAX_ENV_OVERLAY_BYTES)).is_ok());
    assert!(validate_env_overlay(&sized(MAX_ENV_OVERLAY_BYTES + 1)).is_err());
}

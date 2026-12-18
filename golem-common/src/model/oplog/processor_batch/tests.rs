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

use crate::base_model::caller::test_support::{account_principal, sample_caller, user_principal};
use crate::base_model::caller::{Caller, Claims, Principal, UserPrincipal};
use crate::base_model::component::PluginInstallationId;
use crate::base_model::tool::ToolName;
use crate::model::agent::{AgentMode, OwnerKind, TypedAgentConfigEntry};
use crate::model::card::{InvocationWalletPin, WalletVersionToken};
use crate::model::component::{ComponentRevision, InstalledPlugin, PluginPriority};
use crate::model::deployment::DeploymentRevision;
use crate::model::entity::{
    AgentEntity, EntityActivation, EntityCallMode, EntityInvocationDescriptor,
    EntityInvocationPlan, EntityInvocationPlanReference, EntityInvocationRequest,
    FilesystemCapability, ToolInvocationDescriptor, ToolOutputContract,
};
use crate::model::environment::EnvironmentId;
use crate::model::invocation_context::{InvocationContextStack, TraceId};
use crate::model::json::NormalizedJsonValue;
use crate::model::oplog::host_functions::HostFunctionName;
use crate::model::oplog::payload::types::AgentMetadataForGuests;
use crate::model::oplog::{
    CreateParameters, CreateRequest, CreateRequestKind, DurableFunctionType, HostRequest,
    HostRequestEntityInvocation, HostStreamKind, OplogEntry, OplogPayload, PayloadId,
    RawSnapshotData, StandaloneToolInvocation, UpdateDescription,
};
use crate::model::regions::OplogRegion;
use crate::model::tool::{
    CompiledToolBinding, ToolActivationSnapshot, ToolBindingOwner, ToolDeclarationConfig,
    ToolFilesystemAccess, ToolProvisionConfig, ToolRegistration, ToolSource,
};
use crate::model::tool_middleware::{
    CompiledToolMiddlewareChain, CompiledToolMiddlewareOccurrence, RegisteredToolMiddleware,
    ToolMiddlewareSource,
};
use crate::model::{
    AccountId, AgentFingerprint, AgentId, AgentStatus, ComponentId, InvocationId,
    InvocationRequestOperation, OplogIndex, StoredAgentInvocationPayload, Timestamp,
};
use crate::schema::IntoTypedSchemaValue;
use crate::schema::graph::{SchemaGraph, TypedSchemaValue};
use crate::schema::schema_type::SchemaType;
use crate::schema::schema_value::SchemaValue;
use crate::schema::tool::{CommandNode, CommandTree, Tool, ToolMiddleware, ToolMiddlewareScope};
use prost::Message;
use std::collections::BTreeMap;
use std::sync::Arc;
use test_r::test;
use uuid::Uuid;

/// Text that only the claims of `user_principal()` hold: its email.
const CLAIM_MARKER: &[u8] = b"a@b.example";

fn holds_marker(bytes: &[u8]) -> bool {
    bytes
        .windows(CLAIM_MARKER.len())
        .any(|window| window == CLAIM_MARKER)
}

/// Whether the entry holds the user's claims anywhere, at any depth: in its stored encoding, which
/// the processor's own oplog keeps, or in the gRPC form that the remote path sends.
fn holds_claims(entry: &OplogEntry) -> bool {
    let stored = crate::serialization::serialize(entry).unwrap();
    let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
        entry.clone().try_into().unwrap();
    holds_marker(&stored) || holds_marker(&proto.encode_to_vec())
}

/// The user of `user_principal()`, with the empty claim set.
fn user_without_claims() -> Principal {
    let Principal::User(user) = user_principal() else {
        unreachable!("user_principal() is a user")
    };
    Principal::User(UserPrincipal {
        pair: user.pair,
        claims: Claims::from_json("{}".to_string()).unwrap(),
        authenticated_at: user.authenticated_at,
    })
}

/// `sample_caller()` as a processor must see it: the same roles and tokens, and the user without
/// claims.
fn sample_caller_without_claims() -> Caller {
    let caller = sample_caller();
    Caller {
        original: user_without_claims(),
        immediate: caller.immediate,
        tokens: caller.tokens,
    }
}

fn assert_same_record(actual: &Caller, expected: &Caller) {
    assert!(
        actual.original.same_record(&expected.original)
            && actual.immediate.same_record(&expected.immediate)
            && actual.tokens == expected.tokens,
        "expected {expected:?}, got {actual:?}"
    );
}

fn method_payload(caller: Caller) -> StoredAgentInvocationPayload {
    StoredAgentInvocationPayload::AgentMethod {
        input: SchemaValue::Record { fields: Vec::new() }
            .try_into()
            .unwrap(),
        allow_streams: false,
        caller,
        parent_invocation: None,
        scope_card: None,
    }
}

/// The tool deployment that an external tool invocation pins.
fn tool_activation() -> ToolActivationSnapshot {
    let source = ToolSource::Component {
        component_id: ComponentId(Uuid::from_u128(0xc0)),
        component_revision: ComponentRevision::INITIAL,
        component_name: "test:tool".try_into().unwrap(),
    };
    let tool_name = ToolName::try_from("grep").unwrap();
    ToolActivationSnapshot {
        declaration_revision: crate::model::tool::ToolDeclarationRevision::INITIAL,
        registered_tool: ToolRegistration {
            shell: false,
            name: tool_name.clone(),
            deployment_revision: DeploymentRevision::INITIAL,
            release_id: None,
            definition: Tool {
                version: "1.0.0".to_string(),
                requires_filesystem: false,
                http_mount: None,
                commands: CommandTree {
                    nodes: vec![CommandNode {
                        name: tool_name.to_string(),
                        aliases: Vec::new(),
                        doc: Default::default(),
                        http: None,
                        globals: Default::default(),
                        subcommands: Vec::new(),
                        body: None,
                    }],
                },
                schema: SchemaGraph::empty(),
            },
            configuration: ToolDeclarationConfig {
                tools: Default::default(),
                provision: Default::default(),
                binding: Default::default(),
                initial_permissions: Default::default(),
            },
            source: source.clone(),
            owner_account_id: Default::default(),
            owner_account_email: "owner@example.com".into(),
            metadata_version: String::new(),
            metadata_digest: Default::default(),
            initial_card: None,
        },
        binding: CompiledToolBinding {
            deployment_revision: DeploymentRevision::INITIAL,
            release_id: None,
            owner: ToolBindingOwner::Declaration,
            tool_name,
            version: "1.0.0".to_string(),
            metadata_version: String::new(),
            metadata_digest: Default::default(),
            account_id: Default::default(),
            account_email: "owner@example.com".into(),
            parameters: NormalizedJsonValue::new(serde_json::Value::Null),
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

fn guest_metadata() -> AgentMetadataForGuests {
    AgentMetadataForGuests {
        agent_id: AgentId::from_parts(7, 2),
        agent_type_name: None,
        fingerprint: AgentFingerprint(Uuid::nil()),
        args: Vec::new(),
        env: Vec::new(),
        config: BTreeMap::new(),
        status: AgentStatus::Running,
        component_revision: ComponentRevision::INITIAL,
        retry_count: 0,
        environment_id: EnvironmentId(Uuid::from_u128(0xe0)),
    }
}

fn inline<T>(value: T) -> OplogPayload<T>
where
    T: desert_rust::BinaryCodec + std::fmt::Debug + Clone + PartialEq,
{
    OplogPayload::Inline(Box::new(value))
}

fn serialized_inline<T>(value: T) -> OplogPayload<T>
where
    T: desert_rust::BinaryCodec + std::fmt::Debug + Clone + PartialEq,
{
    OplogPayload::SerializedInline {
        bytes: crate::serialization::serialize(&value).unwrap(),
        cached: None,
    }
}

fn started(payload: OplogPayload<StoredAgentInvocationPayload>) -> OplogEntry {
    OplogEntry::AgentInvocationStarted {
        ancestors: Default::default(),
        timestamp: Timestamp::now_utc().rounded(),
        invocation_id: Uuid::from_u128(0x1).into(),
        operation: Box::new(InvocationRequestOperation::AgentMethod {
            method_name: "report".to_string(),
        }),
        payload,
        trace_id: TraceId::generate(),
        trace_states: Vec::new(),
        invocation_context: Vec::new(),
        wallet_pin: Box::new(InvocationWalletPin {
            wallet_token: WalletVersionToken {
                wallet_id_hash: [0x42; 32],
                generation: 1,
            },
            pinned_card_ids: Vec::new(),
            scope_card_id: None,
        }),
    }
}

fn pending(payload: OplogPayload<StoredAgentInvocationPayload>) -> OplogEntry {
    OplogEntry::PendingAgentInvocation {
        ancestors: Default::default(),
        timestamp: Timestamp::now_utc().rounded(),
        not_before: None,
        invocation_id: Uuid::from_u128(0x2).into(),
        operation: Box::new(InvocationRequestOperation::AgentMethod {
            method_name: "report".to_string(),
        }),
        payload,
        trace_id: TraceId::generate(),
        trace_states: Vec::new(),
        invocation_context: Vec::new(),
        caller_waits: true,
        creation_record: None,
    }
}

/// The request of a tool call that the agent makes for `caller`, as an entity `Start` records it.
fn tool_call_request(caller: Caller) -> HostRequest {
    let metadata = EntityInvocationRequest {
        entity: AgentEntity::Tool(ToolName::try_from("grep").unwrap()),
        call_mode: EntityCallMode::Synchronous,
        operation: EntityInvocationDescriptor::Tool(ToolInvocationDescriptor {
            attempt_ordinal: 1,
            command_path: vec!["grep".to_string()],
            args: Vec::new(),
            has_stdin: false,
            has_stdout: true,
            declares_stdout: true,
            has_stderr: false,
            declares_stderr: false,
            output_contract: ToolOutputContract {
                result: None,
                errors: Vec::new(),
            },
        }),
        caller,
        plan: EntityInvocationPlanReference::Descendant {
            root_start_index: OplogIndex::from_u64(3),
            position: 0,
        },
        authority_wallet: Vec::new(),
        env_overlay: Default::default(),
    };
    HostRequest::EntityInvocation(HostRequestEntityInvocation {
        metadata: desert_rust::serialize_to_byte_vec(&metadata).unwrap(),
        input: TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::tuple(Vec::new())),
            SchemaValue::Tuple {
                elements: Vec::new(),
            },
        ),
        stream_session_idempotency_key: InvocationId(Uuid::from_u128(0x3)),
    })
}

fn tool_call_start(request: OplogPayload<HostRequest>) -> OplogEntry {
    OplogEntry::Start {
        timestamp: Timestamp::now_utc().rounded(),
        parent_start_index: None,
        function_name: HostFunctionName::Custom("golem::entity::invoke".to_string()),
        invocation_id: None,
        observational_owner: None,
        request: Some(request),
        durable_function_type: DurableFunctionType::WriteRemote,
        span_started: None,
        denial: None,
        creation_record: None,
        tool_contract: None,
    }
}

fn create(caller: Caller) -> OplogEntry {
    create_entry(caller, None)
}

/// The create entry of the owner that a user's standalone tool call starts. The user is both the
/// creator and the caller of the tool.
fn standalone_tool_create(caller: Caller) -> OplogEntry {
    let tool = StandaloneToolInvocation {
        consumer: consumer_identity(),
        tool_name: ToolName::try_from("grep").unwrap(),
        command_path: vec!["search".to_string()],
        invocation_id: InvocationId(Uuid::from_u128(0x7)),
        caller: caller.clone(),
        activation: tool_activation(),
    };
    create_entry(caller, Some(Box::new(tool)))
}

fn consumer_identity() -> crate::model::environment::EnvironmentIdentity {
    crate::model::environment::EnvironmentIdentity {
        environment_id: EnvironmentId(Uuid::from_u128(0xe0)),
        environment_name: "consumer".try_into().unwrap(),
        application_id: Uuid::from_u128(0xa0).into(),
        application_name: crate::model::application::ApplicationName("consumer-app".into()),
        account_id: AccountId(Uuid::from_u128(0xacc0)),
        account_email: crate::model::account::AccountEmail::new("consumer@example.com"),
    }
}

#[test]
fn standalone_create_preserves_componentless_host_and_consumer_identity() {
    let mut activation = tool_activation();
    let source = ToolSource::Host {
        host_tool_id: "test-host".to_string().try_into().unwrap(),
        implementation_version: "1".into(),
    };
    activation.binding.source = source.clone();
    activation.registered_tool.source = source;
    let consumer = consumer_identity();
    let invocation = StandaloneToolInvocation {
        consumer: consumer.clone(),
        tool_name: "grep".try_into().unwrap(),
        command_path: Vec::new(),
        invocation_id: InvocationId(Uuid::from_u128(0x7)),
        caller: Caller::entry(account_principal()),
        activation,
    };
    let agent_id = AgentId::standalone_tool_invocation(
        consumer.environment_id,
        0x71u32.try_into().unwrap(),
        invocation.invocation_id,
    );
    assert_eq!(invocation.executable_component(), None);
    invocation
        .validate_owner(agent_id, consumer.environment_id, None)
        .unwrap();
    let mut entry = create_entry(
        invocation.caller.clone(),
        Some(Box::new(invocation.clone())),
    );
    if let OplogEntry::Create { parameters, .. } = &mut entry {
        parameters.component_id = None;
        parameters.agent_id = agent_id;
        parameters.component_size = 0;
        parameters.initial_total_linear_memory_size = 0;
    }
    let bytes = crate::serialization::serialize(&entry).unwrap();
    let restored: OplogEntry = crate::serialization::deserialize(&bytes).unwrap();
    assert_eq!(restored, entry);
    let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
        entry.clone().try_into().unwrap();
    let restored: OplogEntry = proto.try_into().unwrap();
    assert_eq!(restored, entry);
    let OplogEntry::Create { parameters, .. } = restored else {
        panic!("expected Create")
    };
    assert_eq!(parameters.component_id, None);
    assert_eq!(parameters.created_by, consumer.account_id);
    assert_eq!(parameters.standalone_tool.unwrap().consumer, consumer);
}

#[test]
fn standalone_executable_identity_does_not_replace_consumer_identity() {
    let invocation = StandaloneToolInvocation {
        consumer: consumer_identity(),
        tool_name: "grep".try_into().unwrap(),
        command_path: Vec::new(),
        invocation_id: InvocationId(Uuid::from_u128(0x7)),
        caller: Caller::entry(account_principal()),
        activation: tool_activation(),
    };
    let (component, _) = invocation.executable_component().unwrap();
    let agent_id = AgentId::standalone_tool_invocation(
        invocation.consumer.environment_id,
        0x71u32.try_into().unwrap(),
        invocation.invocation_id,
    );
    invocation
        .validate_owner(
            agent_id,
            invocation.consumer.environment_id,
            Some(component),
        )
        .unwrap();
    assert_ne!(
        invocation.consumer.account_id,
        invocation.activation.registered_tool.owner_account_id
    );
    assert_ne!(
        invocation.consumer.account_email,
        invocation.activation.registered_tool.owner_account_email
    );
    assert!(
        invocation
            .validate_owner(agent_id, EnvironmentId::new(), Some(component))
            .is_err()
    );
    assert!(
        invocation
            .validate_owner(agent_id, invocation.consumer.environment_id, None)
            .is_err()
    );
    let mut component_attributed = invocation.clone();
    component_attributed.activation.binding.owner = ToolBindingOwner::ComponentBaseline {
        component_id: component,
    };
    assert!(
        component_attributed
            .validate_owner(
                agent_id,
                invocation.consumer.environment_id,
                Some(component)
            )
            .is_err()
    );
    let mut different_source = invocation.clone();
    different_source.activation.registered_tool.source = ToolSource::Host {
        host_tool_id: "test-host".to_string().try_into().unwrap(),
        implementation_version: "1".into(),
    };
    assert!(
        different_source
            .validate_owner(
                agent_id,
                invocation.consumer.environment_id,
                Some(component)
            )
            .is_err()
    );
}

fn create_entry(
    caller: Caller,
    standalone_tool: Option<Box<StandaloneToolInvocation>>,
) -> OplogEntry {
    let owner_kind = if standalone_tool.is_some() {
        OwnerKind::StandaloneTool
    } else {
        OwnerKind::ComponentAgent
    };
    OplogEntry::Create {
        timestamp: Timestamp::now_utc().rounded(),
        parameters: Box::new(CreateParameters {
            component_id: Some(ComponentId(Uuid::from_u128(0xc0))),
            agent_type_name: None,
            canonical_key: None,
            constructor_parameters: None,
            agent_id: AgentId::from_parts(7, 4),
            owner_kind,
            agent_mode: AgentMode::Durable,
            component_revision: ComponentRevision::INITIAL,
            env: Vec::new(),
            environment_id: EnvironmentId(Uuid::from_u128(0xe0)),
            created_by: AccountId(Uuid::from_u128(0xacc0)),
            parent: None,
            component_size: 17,
            initial_total_linear_memory_size: 29,
            initial_active_plugins: Default::default(),
            local_agent_config: Vec::new(),
            instance_id: Uuid::from_u128(0x4),
            create_request: CreateRequest::new(
                CreateRequestKind::GetOrCreate,
                None,
                caller,
                &InvocationContextStack::fresh_rounded(),
            ),
            standalone_tool,
            never_live: false,
        }),
    }
}

/// The stored payload of an invocation entry, decoded.
fn invocation_payload(entry: &OplogEntry) -> StoredAgentInvocationPayload {
    let (OplogEntry::AgentInvocationStarted { payload, .. }
    | OplogEntry::PendingAgentInvocation { payload, .. }) = entry
    else {
        panic!("expected an invocation entry, got {entry:?}")
    };
    inline_value(payload)
}

fn inline_value<T>(payload: &OplogPayload<T>) -> T
where
    T: desert_rust::BinaryCodec + std::fmt::Debug + Clone + PartialEq,
{
    match payload {
        OplogPayload::Inline(value) => (**value).clone(),
        OplogPayload::SerializedInline { bytes, .. } => {
            crate::serialization::deserialize(bytes).unwrap()
        }
        other => panic!("expected an inline payload, got {other:?}"),
    }
}

fn caller_of(payload: &StoredAgentInvocationPayload) -> &Caller {
    match payload {
        StoredAgentInvocationPayload::ManualUpdate { requester } => requester,
        StoredAgentInvocationPayload::AgentInitialization { caller, .. }
        | StoredAgentInvocationPayload::AgentMethod { caller, .. }
        | StoredAgentInvocationPayload::ExternalTool { caller, .. }
        | StoredAgentInvocationPayload::LoadSnapshot { caller, .. }
        | StoredAgentInvocationPayload::SaveSnapshot { caller }
        | StoredAgentInvocationPayload::ProcessOplogEntries { caller, .. }
        | StoredAgentInvocationPayload::WebhookDelivery { caller, .. } => caller,
    }
}

/// The caller inside the tool-call request of a `Start` or `HostStreamFrame` entry.
fn tool_call_caller(entry: &OplogEntry) -> Caller {
    let request = match entry {
        OplogEntry::Start {
            request: Some(request),
            ..
        } => request,
        OplogEntry::HostStreamFrame { payload, .. } => payload,
        other => panic!("expected an entry with a host request, got {other:?}"),
    };
    let HostRequest::EntityInvocation(request) = inline_value(request) else {
        panic!("expected a tool-call request")
    };
    desert_rust::deserialize::<EntityInvocationRequest>(&request.metadata)
        .unwrap()
        .caller
}

#[test]
fn an_invocation_reaches_a_processor_without_the_users_claims() {
    let entries = [
        started(inline(method_payload(sample_caller()))),
        started(serialized_inline(method_payload(sample_caller()))),
        pending(inline(method_payload(sample_caller()))),
        pending(serialized_inline(method_payload(sample_caller()))),
    ];
    for entry in entries {
        assert!(holds_claims(&entry), "the stored entry holds the claims");

        let received = entry.clone().for_oplog_processor().unwrap();

        assert!(!holds_claims(&received), "{received:?}");
        assert_same_record(
            caller_of(&invocation_payload(&received)),
            &sample_caller_without_claims(),
        );
        assert!(holds_claims(&entry), "the stored entry does not change");
    }
}

#[test]
fn every_kind_of_invocation_loses_the_users_claims() {
    let payloads = [
        StoredAgentInvocationPayload::ManualUpdate {
            requester: sample_caller(),
        },
        StoredAgentInvocationPayload::AgentInitialization {
            input: SchemaValue::Record { fields: Vec::new() },
            caller: sample_caller(),
            parent_invocation: None,
        },
        method_payload(sample_caller()),
        StoredAgentInvocationPayload::ExternalTool {
            input: Box::new(TypedSchemaValue::new(
                SchemaGraph::anonymous(SchemaType::tuple(Vec::new())),
                SchemaValue::Tuple {
                    elements: Vec::new(),
                },
            )),
            stdin: false,
            stdout: true,
            stderr: false,
            activation: Box::new(tool_activation()),
            caller: sample_caller(),
            parent_invocation: None,
            scope_card: None,
            env_overlay: Default::default(),
            authority: None,
        },
        StoredAgentInvocationPayload::LoadSnapshot {
            snapshot: RawSnapshotData {
                data: vec![1, 2, 3],
                mime_type: "application/octet-stream".to_string(),
            },
            caller: sample_caller(),
        },
        StoredAgentInvocationPayload::SaveSnapshot {
            caller: sample_caller(),
        },
        StoredAgentInvocationPayload::ProcessOplogEntries {
            account_id: AccountId(Uuid::from_u128(0xacc0)),
            config: Vec::new(),
            metadata: guest_metadata(),
            first_entry_index: OplogIndex::INITIAL,
            entries: vec![started(serialized_inline(method_payload(sample_caller())))],
            caller: sample_caller(),
        },
        StoredAgentInvocationPayload::WebhookDelivery {
            accepted_at: Timestamp::now_utc().rounded(),
            request: Box::new(crate::base_model::webhook::WebhookRequest {
                method: "POST".to_string(),
                headers: vec![crate::base_model::webhook::WebhookHeader {
                    name: "content-type".to_string(),
                    value: b"application/json".to_vec(),
                }],
                body: b"{}".to_vec(),
            }),
            caller: sample_caller(),
        },
    ];
    for payload in payloads {
        let entry = started(serialized_inline(payload));
        assert!(holds_claims(&entry));

        let received = entry.for_oplog_processor().unwrap();

        assert!(!holds_claims(&received), "{received:?}");
        assert_same_record(
            caller_of(&invocation_payload(&received)),
            &sample_caller_without_claims(),
        );
    }
}

#[test]
fn a_nested_batch_reaches_a_processor_without_the_installation_parameters() {
    /// Text that only the installation parameters of the nested batch hold.
    const PARAMETER_MARKER: &[u8] = b"processor-p-parameter-7e2a";
    let holds_parameter = |bytes: &[u8]| {
        bytes
            .windows(PARAMETER_MARKER.len())
            .any(|window| window == PARAMETER_MARKER)
    };
    // An account caller has no claims, so only the parameters change the entry.
    let entry = started(serialized_inline(
        StoredAgentInvocationPayload::ProcessOplogEntries {
            account_id: AccountId(Uuid::from_u128(0xacc0)),
            config: vec![TypedAgentConfigEntry {
                path: vec!["target".to_string()],
                value: String::from_utf8(PARAMETER_MARKER.to_vec())
                    .unwrap()
                    .into_typed_schema_value()
                    .unwrap(),
            }],
            metadata: guest_metadata(),
            first_entry_index: OplogIndex::INITIAL,
            entries: Vec::new(),
            caller: Caller::entry(account_principal()),
        },
    ));
    assert!(holds_parameter(
        &crate::serialization::serialize(&entry).unwrap()
    ));

    let received = entry.for_oplog_processor().unwrap();

    let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
        received.clone().try_into().unwrap();
    assert!(!holds_parameter(
        &crate::serialization::serialize(&received).unwrap()
    ));
    assert!(!holds_parameter(&proto.encode_to_vec()));
    let StoredAgentInvocationPayload::ProcessOplogEntries {
        config, metadata, ..
    } = invocation_payload(&received)
    else {
        panic!("expected a batch request, got {received:?}")
    };
    assert!(config.is_empty());
    assert_eq!(metadata, guest_metadata());
}

#[test]
fn an_update_requester_reaches_a_processor_without_the_users_claims() {
    let entry = OplogEntry::PendingUpdate {
        timestamp: Timestamp::now_utc().rounded(),
        description: UpdateDescription::Automatic {
            target_revision: ComponentRevision::new(2).unwrap(),
        },
        update_attempt_index: Some(OplogIndex::from_u64(4)),
        requester: Box::new(sample_caller()),
    };
    assert!(holds_claims(&entry));

    let received = entry.for_oplog_processor().unwrap();

    assert!(!holds_claims(&received), "{received:?}");
    let OplogEntry::PendingUpdate { requester, .. } = &received else {
        panic!("expected a pending update, got {received:?}")
    };
    assert_same_record(requester, &sample_caller_without_claims());
}

#[test]
fn a_control_requester_reaches_a_processor_without_the_users_claims() {
    let timestamp = Timestamp::now_utc().rounded();
    let requester = Box::new(sample_caller());
    let installation_id = PluginInstallationId(Uuid::from_u128(0x77));
    let entries = [
        OplogEntry::Resumed {
            timestamp,
            requester: Some(requester.clone()),
        },
        OplogEntry::CancelPendingInvocation {
            timestamp,
            invocation_id: InvocationId::new(),
            requester: Some(requester.clone()),
            removal_reason: None,
        },
        OplogEntry::SimulatedCrash {
            timestamp,
            requester: requester.clone(),
        },
        OplogEntry::ResumeRequested {
            timestamp,
            requester: requester.clone(),
        },
        OplogEntry::Revert {
            timestamp,
            dropped_region: OplogRegion {
                start: OplogIndex::from_u64(2),
                end: OplogIndex::from_u64(3),
            },
            restored_revision: ComponentRevision::new(4).unwrap(),
            requester: requester.clone(),
        },
        OplogEntry::ActivatePlugin {
            timestamp,
            installation_id,
            requester: requester.clone(),
        },
        OplogEntry::DeactivatePlugin {
            timestamp,
            installation_id,
            requester,
        },
    ];
    for entry in entries {
        assert!(holds_claims(&entry));

        let received = entry.for_oplog_processor().unwrap();

        assert!(!holds_claims(&received), "{received:?}");
        let (OplogEntry::Resumed {
            requester: Some(requester),
            ..
        }
        | OplogEntry::CancelPendingInvocation {
            requester: Some(requester),
            ..
        }
        | OplogEntry::SimulatedCrash { requester, .. }
        | OplogEntry::ResumeRequested { requester, .. }
        | OplogEntry::Revert { requester, .. }
        | OplogEntry::ActivatePlugin { requester, .. }
        | OplogEntry::DeactivatePlugin { requester, .. }) = &received
        else {
            panic!("expected a control record, got {received:?}")
        };
        assert_same_record(requester, &sample_caller_without_claims());
    }
}

#[test]
fn a_processor_never_receives_the_delivery_state_of_a_processor_installation() {
    let timestamp = Timestamp::now_utc().rounded();
    let checkpoint = |delivery| OplogEntry::OplogProcessorCheckpoint {
        timestamp,
        installation_id: PluginInstallationId(Uuid::from_u128(0x9)),
        source_component_revision: ComponentRevision::INITIAL,
        target_agent_id: AgentId::from_parts(7, 5),
        confirmed_up_to: OplogIndex::from_u64(3),
        sending_up_to: OplogIndex::from_u64(5),
        last_batch_start: OplogIndex::from_u64(4),
        delivery,
    };
    // The delivery state holds the agent's metadata, and with it the caller that created the agent.
    let entry = checkpoint(Some(
        crate::serialization::serialize(&sample_caller()).unwrap(),
    ));
    assert!(holds_claims(&entry));

    let received = entry.for_oplog_processor().unwrap();

    assert_eq!(received, checkpoint(None));
}

#[test]
fn a_tool_call_request_reaches_a_processor_without_the_users_claims() {
    let entries = [
        tool_call_start(inline(tool_call_request(sample_caller()))),
        tool_call_start(serialized_inline(tool_call_request(sample_caller()))),
        OplogEntry::HostStreamFrame {
            timestamp: Timestamp::now_utc().rounded(),
            parent_start_index: OplogIndex::from_u64(3),
            kind: HostStreamKind::P3HttpRequestBody,
            payload: inline(tool_call_request(sample_caller())),
        },
        OplogEntry::HostStreamFrame {
            timestamp: Timestamp::now_utc().rounded(),
            parent_start_index: OplogIndex::from_u64(3),
            kind: HostStreamKind::P3HttpRequestBody,
            payload: serialized_inline(tool_call_request(sample_caller())),
        },
    ];
    for entry in entries {
        assert!(holds_claims(&entry));

        let received = entry.for_oplog_processor().unwrap();

        assert!(!holds_claims(&received), "{received:?}");
        assert_same_record(
            &tool_call_caller(&received),
            &sample_caller_without_claims(),
        );
    }
}

#[test]
fn the_creator_reaches_a_processor_without_the_users_claims() {
    let entry = create(sample_caller());
    assert!(holds_claims(&entry));

    let received = entry.for_oplog_processor().unwrap();

    assert!(!holds_claims(&received), "{received:?}");
    let OplogEntry::Create { parameters, .. } = &received else {
        panic!("expected a create entry, got {received:?}")
    };
    assert_same_record(
        &parameters.create_request.caller,
        &sample_caller_without_claims(),
    );
}

#[test]
fn the_caller_of_a_standalone_tool_reaches_a_processor_without_the_users_claims() {
    let entry = standalone_tool_create(sample_caller());
    assert!(holds_claims(&entry));

    let received = entry.for_oplog_processor().unwrap();

    assert!(!holds_claims(&received), "{received:?}");
    let OplogEntry::Create { parameters, .. } = &received else {
        panic!("expected a create entry, got {received:?}")
    };
    let tool = parameters
        .standalone_tool
        .as_ref()
        .expect("the processor still learns which tool call owns the oplog");
    assert_same_record(&tool.caller, &sample_caller_without_claims());
    assert_same_record(
        &parameters.create_request.caller,
        &sample_caller_without_claims(),
    );
}

/// An oplog processor installation that a standalone tool pins, with `marker` in its parameters.
fn pinned_processor(grant: u128, marker: &[u8]) -> InstalledPlugin {
    InstalledPlugin {
        installation_id: Uuid::from_u128(grant).into(),
        installation_name: format!("processor-{grant}"),
        environment_plugin_grant_id: Some(Uuid::from_u128(grant).into()),
        priority: PluginPriority(0),
        parameters: BTreeMap::from([(
            "target".to_string(),
            String::from_utf8(marker.to_vec()).unwrap(),
        )]),
        plugin_registration_id: Some(Uuid::from_u128(0x100).into()),
        plugin_name: "processor".to_string(),
        plugin_version: "1.0.0".to_string(),
        oplog_processor_component_id: Some(Uuid::from_u128(0x101).into()),
        oplog_processor_component_revision: Some(ComponentRevision::INITIAL),
        installed_by: Uuid::from_u128(0x102).into(),
    }
}

/// A tool activation that pins `tool` for the tool and `middleware` for its one middleware
/// occurrence. As in a compiled chain, the occurrence holds `middleware` twice: in its own
/// provision and in its middleware's registration. The tool's own environment holds one variable.
fn activation_with_pinned_processors(
    tool: InstalledPlugin,
    middleware: InstalledPlugin,
) -> ToolActivationSnapshot {
    let mut activation = tool_activation();
    activation.registered_tool.configuration.provision = ToolProvisionConfig {
        plugins: vec![tool],
        env: BTreeMap::from([("LEVEL".to_string(), "debug".to_string())]),
        ..Default::default()
    };
    let binding = activation.binding.clone();
    let definition = activation.registered_tool.definition.clone();
    activation.middleware_chain = Some(CompiledToolMiddlewareChain {
        deployment_revision: binding.deployment_revision,
        owner: binding.owner.clone(),
        tool_name: binding.tool_name.clone(),
        effective_definition: definition.clone(),
        occurrences: vec![CompiledToolMiddlewareOccurrence {
            middleware: RegisteredToolMiddleware {
                deployment_revision: binding.deployment_revision,
                release_id: None,
                definition: ToolMiddleware {
                    name: "audit".to_string(),
                    version: "1.0.0".to_string(),
                    aliases: vec![],
                    doc: Default::default(),
                    scope: ToolMiddlewareScope::Universal,
                    skip_on_cache_hit: false,
                    parameter_schema: SchemaGraph::empty(),
                },
                provision: ToolProvisionConfig {
                    plugins: vec![middleware.clone()],
                    ..Default::default()
                },
                source: ToolMiddlewareSource::Component {
                    component_id: Uuid::from_u128(0x103).into(),
                    component_revision: ComponentRevision::INITIAL,
                    component_name: "test:audit".try_into().unwrap(),
                },
                owner_account_id: binding.account_id,
                owner_account_email: binding.account_email.clone(),
                metadata_version: String::new(),
                metadata_digest: Default::default(),
            },
            parameters: 0u32.into_typed_schema_value().unwrap(),
            provision: ToolProvisionConfig {
                plugins: vec![middleware],
                ..Default::default()
            },
            config_keys_readable: Default::default(),
            secret_keys_readable: Default::default(),
            secret_keys_revealable: Default::default(),
            filesystem_access: ToolFilesystemAccess::Denied,
            expected_definition: None,
            presented_definition: None,
            next_effective_definition: definition,
            compatibility: None,
        }],
    });
    activation
}

#[test]
fn a_standalone_tool_reaches_a_processor_without_its_pinned_installation_parameters() {
    const TOOL_MARKER: &[u8] = b"pinned-tool-parameter-3b9d";
    const MIDDLEWARE_MARKER: &[u8] = b"pinned-middleware-parameter-5e1c";
    let holds =
        |bytes: &[u8], marker: &[u8]| bytes.windows(marker.len()).any(|window| window == marker);
    // The stored encoding, which the processor's own oplog keeps, and the gRPC form.
    let forms = |entry: &OplogEntry| {
        let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
            entry.clone().try_into().unwrap();
        [
            crate::serialization::serialize(entry).unwrap(),
            proto.encode_to_vec(),
        ]
    };
    let pinned_activation = || {
        activation_with_pinned_processors(
            pinned_processor(0x31, TOOL_MARKER),
            pinned_processor(0x32, MIDDLEWARE_MARKER),
        )
    };
    // An account caller has no claims, so only the pinned parameters change the entries.
    let tool = StandaloneToolInvocation {
        consumer: consumer_identity(),
        tool_name: ToolName::try_from("grep").unwrap(),
        command_path: vec!["search".to_string()],
        invocation_id: InvocationId(Uuid::from_u128(0x7)),
        caller: Caller::entry(account_principal()),
        activation: pinned_activation(),
    };
    let create = create_entry(Caller::entry(account_principal()), Some(Box::new(tool)));
    // Each invocation of the tool stores the same activation as its `create` entry.
    let invocation = started(serialized_inline(
        StoredAgentInvocationPayload::ExternalTool {
            input: Box::new(TypedSchemaValue::new(
                SchemaGraph::anonymous(SchemaType::tuple(Vec::new())),
                SchemaValue::Tuple {
                    elements: Vec::new(),
                },
            )),
            stdin: false,
            stdout: true,
            stderr: false,
            activation: Box::new(pinned_activation()),
            caller: Caller::entry(account_principal()),
            parent_invocation: None,
            scope_card: None,
            env_overlay: Default::default(),
            authority: None,
        },
    ));

    for entry in [create, invocation] {
        for bytes in forms(&entry) {
            assert!(holds(&bytes, TOOL_MARKER) && holds(&bytes, MIDDLEWARE_MARKER));
        }

        let received = entry.for_oplog_processor().unwrap();

        for bytes in forms(&received) {
            assert!(!holds(&bytes, TOOL_MARKER), "{received:?}");
            assert!(!holds(&bytes, MIDDLEWARE_MARKER), "{received:?}");
        }
        let activation = match &received {
            OplogEntry::Create { parameters, .. } => parameters
                .standalone_tool
                .as_ref()
                .unwrap()
                .activation
                .clone(),
            OplogEntry::AgentInvocationStarted { payload, .. } => match inline_value(payload) {
                StoredAgentInvocationPayload::ExternalTool { activation, .. } => *activation,
                other => panic!("expected an external tool invocation, got {other:?}"),
            },
            other => panic!("expected a create or an invocation entry, got {other:?}"),
        };
        let pinned = activation.processor_plugins().collect::<Vec<_>>();
        assert_eq!(pinned.len(), 2);
        assert!(pinned.iter().all(|plugin| plugin.parameters.is_empty()));
        assert_eq!(
            activation.registered_tool.configuration.provision.env,
            BTreeMap::from([("LEVEL".to_string(), "debug".to_string())])
        );
    }
}

/// The request of a tool call whose root plan is `plan`, as the root entity `Start` records it.
fn root_tool_call_request(plan: EntityInvocationPlan) -> HostRequest {
    let HostRequest::EntityInvocation(mut request) =
        tool_call_request(Caller::entry(account_principal()))
    else {
        unreachable!()
    };
    let mut metadata: EntityInvocationRequest =
        desert_rust::deserialize(&request.metadata).unwrap();
    metadata.plan = EntityInvocationPlanReference::Root { plan };
    request.metadata = desert_rust::serialize_to_byte_vec(&metadata).unwrap();
    HostRequest::EntityInvocation(request)
}

/// The root plan inside the tool-call request of a `Start` or `HostStreamFrame` entry.
fn root_plan(entry: &OplogEntry) -> EntityInvocationPlan {
    let request = match entry {
        OplogEntry::Start {
            request: Some(request),
            ..
        } => request,
        OplogEntry::HostStreamFrame { payload, .. } => payload,
        other => panic!("expected a tool call entry, got {other:?}"),
    };
    let HostRequest::EntityInvocation(request) = inline_value(request) else {
        panic!("expected a tool-call request")
    };
    let metadata: EntityInvocationRequest = desert_rust::deserialize(&request.metadata).unwrap();
    let EntityInvocationPlanReference::Root { plan } = metadata.plan else {
        panic!("expected a root plan")
    };
    plan
}

/// Every kind of entry that carries a tool's activation: a standalone tool's `create` entry, an
/// `external-tool` invocation, and the `Start` and `HostStreamFrame` of a tool call with its root
/// plan. A new carrier of the same activation fails here.
#[test]
fn every_carrier_of_a_tool_activation_reaches_a_processor_without_its_pinned_installation_parameters()
 {
    const TOOL_MARKER: &[u8] = b"pinned-tool-parameter-3b9d";
    const MIDDLEWARE_MARKER: &[u8] = b"pinned-middleware-parameter-5e1c";
    let holds =
        |bytes: &[u8], marker: &[u8]| bytes.windows(marker.len()).any(|window| window == marker);
    // The stored encoding, which the processor's own oplog keeps, and the gRPC form.
    let forms = |entry: &OplogEntry| {
        let proto: golem_api_grpc::proto::golem::worker::RawOplogEntry =
            entry.clone().try_into().unwrap();
        [
            crate::serialization::serialize(entry).unwrap(),
            proto.encode_to_vec(),
        ]
    };
    let activation = activation_with_pinned_processors(
        pinned_processor(0x31, TOOL_MARKER),
        pinned_processor(0x32, MIDDLEWARE_MARKER),
    );
    let plan = activation.runtime_plan().unwrap();
    let external_tool = || StoredAgentInvocationPayload::ExternalTool {
        input: Box::new(TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::tuple(Vec::new())),
            SchemaValue::Tuple {
                elements: Vec::new(),
            },
        )),
        stdin: false,
        stdout: true,
        stderr: false,
        activation: Box::new(activation.clone()),
        caller: Caller::entry(account_principal()),
        parent_invocation: None,
        scope_card: None,
        env_overlay: Default::default(),
        authority: None,
    };
    let frame = |payload| OplogEntry::HostStreamFrame {
        timestamp: Timestamp::now_utc().rounded(),
        parent_start_index: OplogIndex::from_u64(3),
        kind: HostStreamKind::P3HttpRequestBody,
        payload,
    };
    let carriers = [
        (
            "create",
            create_entry(
                Caller::entry(account_principal()),
                Some(Box::new(StandaloneToolInvocation {
                    consumer: consumer_identity(),
                    tool_name: ToolName::try_from("grep").unwrap(),
                    command_path: vec!["search".to_string()],
                    invocation_id: InvocationId(Uuid::from_u128(0x7)),
                    caller: Caller::entry(account_principal()),
                    activation: activation.clone(),
                })),
            ),
        ),
        (
            "agent-invocation-started",
            started(serialized_inline(external_tool())),
        ),
        (
            "pending-agent-invocation",
            pending(serialized_inline(external_tool())),
        ),
        (
            "start, inline",
            tool_call_start(inline(root_tool_call_request(plan.clone()))),
        ),
        (
            "start, serialized",
            tool_call_start(serialized_inline(root_tool_call_request(plan.clone()))),
        ),
        (
            "host-stream-frame, inline",
            frame(inline(root_tool_call_request(plan.clone()))),
        ),
        (
            "host-stream-frame, serialized",
            frame(serialized_inline(root_tool_call_request(plan.clone()))),
        ),
    ];

    for (kind, entry) in carriers {
        for bytes in forms(&entry) {
            assert!(
                holds(&bytes, TOOL_MARKER) && holds(&bytes, MIDDLEWARE_MARKER),
                "{kind}: the entry holds both parameters before the cleaning"
            );
        }

        let received = entry.for_oplog_processor().unwrap();

        for bytes in forms(&received) {
            assert!(!holds(&bytes, TOOL_MARKER), "{kind}: {received:?}");
            assert!(!holds(&bytes, MIDDLEWARE_MARKER), "{kind}: {received:?}");
        }
    }
}

#[test]
fn a_tool_calls_root_plan_reaches_a_processor_with_valid_activations() {
    let plan = activation_with_pinned_processors(
        pinned_processor(0x31, b"pinned-tool-parameter-3b9d"),
        pinned_processor(0x32, b"pinned-middleware-parameter-5e1c"),
    )
    .runtime_plan()
    .unwrap();
    let entry = tool_call_start(serialized_inline(root_tool_call_request(plan.clone())));

    let received = root_plan(&entry.for_oplog_processor().unwrap());

    assert_eq!(received.len(), plan.len());
    received.validate().unwrap();
    for position in 0..plan.len() as u32 {
        let before = plan.layer(position).unwrap().activation();
        let after = received.layer(position).unwrap().activation();
        let grants = |activation: &EntityActivation| {
            activation
                .policy()
                .provision()
                .plugins
                .iter()
                .map(|plugin| plugin.environment_plugin_grant_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(grants(after), grants(before));
        assert!(
            after
                .policy()
                .provision()
                .plugins
                .iter()
                .all(|plugin| plugin.parameters.is_empty())
        );
        assert_eq!(after.source(), before.source());
        assert_eq!(after.deployment_revision(), before.deployment_revision());
        assert_ne!(after.fingerprint(), before.fingerprint());
        // The fingerprint matches the cleaned contents: both checked decodings accept it.
        let json = serde_json::to_string(after).unwrap();
        assert_eq!(
            &serde_json::from_str::<EntityActivation>(&json).unwrap(),
            after
        );
        let proto: golem_api_grpc::proto::golem::worker::EntityActivation = after.clone().into();
        assert_eq!(&EntityActivation::try_from(proto).unwrap(), after);
    }
}

#[test]
fn an_external_payload_keeps_its_reference() {
    let payload_id = PayloadId(Uuid::from_u128(0x5));
    let entry = started(OplogPayload::External {
        payload_id: payload_id.clone(),
        md5_hash: vec![1, 2, 3],
        cached: Some(Arc::new(method_payload(sample_caller()))),
    });

    let received = entry.for_oplog_processor().unwrap();

    let OplogEntry::AgentInvocationStarted {
        payload:
            OplogPayload::External {
                payload_id: received_id,
                md5_hash,
                cached,
            },
        ..
    } = &received
    else {
        panic!("expected an external payload, got {received:?}")
    };
    assert_eq!(received_id, &payload_id);
    assert_eq!(md5_hash, &vec![1, 2, 3]);
    assert!(cached.is_none(), "the in-memory copy with the claims goes");
}

#[test]
fn a_secret_stand_in_reaches_a_processor_without_its_token() {
    use crate::base_model::oplog::secret::{SecretStandInIdentity, SecretStandInMapping};
    use crate::schema::schema_value::SecretOwner;

    let mapping = SecretStandInMapping {
        holder_environment_id: EnvironmentId(Uuid::from_u128(1)),
        holder: AgentId::from_parts(7, 4),
        identity: SecretStandInIdentity {
            environment_id: EnvironmentId(Uuid::from_u128(2)),
            owner: SecretOwner::Tool {
                tool_name: "audit".into(),
            },
            secret_id: Uuid::from_u128(3),
        },
        path: vec!["service".into(), "token".into()],
        stand_in: format!("golem_secret_{}", "b7".repeat(32)),
    };
    let original = OplogEntry::SecretStandInCreated {
        timestamp: Timestamp::from(0),
        mapping: Box::new(mapping.clone()),
    };
    let mut expected = original.clone();
    let OplogEntry::SecretStandInCreated { mapping, .. } = &mut expected else {
        unreachable!()
    };
    mapping.stand_in = "‹secret service.token›".into();

    let received = original.clone().for_oplog_processor().unwrap();

    assert_eq!(received, expected);
    assert_eq!(received.clone().for_oplog_processor().unwrap(), received);
    assert_ne!(original, received);
}

#[test]
fn an_entry_without_claims_keeps_its_bytes() {
    let no_user = Caller::entry(account_principal());
    let user_without_claims = Caller::entry(user_without_claims());
    let entries = [
        started(serialized_inline(method_payload(no_user.clone()))),
        started(serialized_inline(method_payload(user_without_claims))),
        tool_call_start(serialized_inline(tool_call_request(no_user.clone()))),
        create(no_user.clone()),
        standalone_tool_create(no_user),
        OplogEntry::GrowMemory {
            timestamp: Timestamp::now_utc().rounded(),
            delta: 100,
        },
        OplogEntry::AgentInvocationReturned {
            timestamp: Timestamp::now_utc().rounded(),
            invocation_id: Uuid::from_u128(0x6).into(),
            result: serialized_inline(crate::model::oplog::ReturnedValue {
                value: vec![1, 2, 3],
                stream_bindings: Vec::new(),
            }),
            method_name: Some("report".to_string()),
            component_revision: ComponentRevision::INITIAL,
        },
    ];
    for entry in entries {
        let stored = crate::serialization::serialize(&entry).unwrap();

        let received = entry.for_oplog_processor().unwrap();

        assert_eq!(crate::serialization::serialize(&received).unwrap(), stored);
    }
}

/// A batch entry whose inline payload holds `bytes`, prepared for a processor.
fn prepare_inline_bytes(bytes: Vec<u8>) -> Result<OplogEntry, String> {
    started(OplogPayload::SerializedInline {
        bytes,
        cached: None,
    })
    .for_oplog_processor()
}

#[test]
fn an_empty_inline_payload_is_an_error() {
    assert_eq!(
        prepare_inline_bytes(Vec::new()).unwrap_err(),
        "missing serialization version"
    );
}

#[test]
fn an_inline_payload_of_an_unknown_version_is_an_error() {
    assert_eq!(
        prepare_inline_bytes(vec![255, 10, 20]).unwrap_err(),
        "unknown serialization version: 255"
    );
}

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

use super::RemoteAgentType;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::{
    AgentMode, AgentTypeName, RegisteredAgentType, RegisteredAgentTypeImplementer, Snapshotting,
};
use golem_common::model::application::{ApplicationId, ApplicationName};
use golem_common::model::component::{ComponentId, ComponentName, ComponentRevision};
use golem_common::model::component_metadata::{ComponentMetadata, KnownExports};
use golem_common::model::diff::Hash;
use golem_common::model::environment::{EnvironmentId, EnvironmentName};
use golem_common::model::oplog::payload::{
    HostResponseGolemAgentAgentType, HostResponseGolemRpcResolvedAgentType, RpcAgentTypeReference,
};
use golem_common::schema::agent::{
    AgentConstructorSchema, AgentMethodSchema, AgentTypeKind, AgentTypeSchema, InputSchema,
    OutputSchema, RegisteredAgentTypeSchema,
};
use golem_common::schema::{SchemaGraph, SchemaType};
use golem_service_base::model::component::Component;
use std::collections::BTreeMap;
use test_r::test;

fn component() -> Component {
    let schema = AgentTypeSchema {
        type_name: AgentTypeName("Counter".into()),
        kind: AgentTypeKind::Regular,
        description: "selected schema".into(),
        source_language: "rust".into(),
        schema: SchemaGraph::empty(),
        constructor: AgentConstructorSchema {
            name: None,
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::Parameters(vec![]),
        },
        methods: [
            ("count", SchemaType::u64()),
            ("events", SchemaType::stream(Some(SchemaType::u64()))),
        ]
        .into_iter()
        .map(|(name, output)| AgentMethodSchema {
            name: name.into(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::Parameters(vec![]),
            output_schema: OutputSchema::Single(Box::new(output)),
            http_endpoint: vec![],
            read_only: None,
        })
        .collect(),
        dependencies: vec![],
        mode: AgentMode::Durable,
        serial: true,
        http_mount: None,
        snapshotting: Snapshotting::Disabled(golem_schema::Empty {}),
        config: vec![],
        a2a: None,
    };
    Component {
        id: ComponentId::new(),
        revision: ComponentRevision::try_from(17u64).unwrap(),
        environment_id: EnvironmentId::new(),
        component_name: ComponentName("provider".into()),
        hash: Hash::empty(),
        application_id: ApplicationId::new(),
        account_id: AccountId::new(),
        account_email: AccountEmail::new("current@example.com"),
        application_name: ApplicationName("app".into()),
        environment_name: EnvironmentName::try_from("test".to_string()).unwrap(),
        component_size: 0,
        metadata: ComponentMetadata::from_parts(
            KnownExports::default(),
            vec![],
            vec![schema],
            BTreeMap::new(),
        ),
        created_at: jiff::Timestamp::UNIX_EPOCH,
        wasm_hash: Hash::empty(),
        package_metadata: None,
        object_store_key: String::new(),
    }
}

#[test]
fn rpc_reference_reconstructs_the_schema_and_recorded_ownership() {
    let component = component();
    let owner = crate::test_tools::consumer_identity(component.environment_id);
    let registered = RegisteredAgentType {
        type_id: 29u32.try_into().unwrap(),
        agent_type: component
            .metadata
            .find_agent_type_by_name(&AgentTypeName("Counter".into()))
            .unwrap()
            .clone(),
        implemented_by: RegisteredAgentTypeImplementer {
            component_id: component.id,
            component_revision: component.revision,
            component_name: "recorded-provider".into(),
            account_id: AccountId::new(),
            account_email: AccountEmail::new("recorded@example.com"),
        },
    };
    let reference = RpcAgentTypeReference::from(&registered);
    let bytes = desert_rust::serialize_to_byte_vec(&reference).unwrap();
    let recorded = desert_rust::deserialize(&bytes).unwrap();
    let remote = RemoteAgentType::from_reference(recorded, &component, &owner).unwrap();
    assert_eq!(
        remote.registered, registered,
        "mutable metadata must not replace the recorded ownership"
    );
    let expected = RemoteAgentType::new(registered, &component, &owner).unwrap();
    assert_eq!(remote.owner, expected.owner);
    assert_eq!(
        *remote.method_streams,
        BTreeMap::from([("count".into(), false), ("events".into(), true),])
    );

    let absent = RpcAgentTypeReference {
        agent_type_name: AgentTypeName("Absent".into()),
        ..reference
    };
    assert!(
        RemoteAgentType::from_reference(absent, &component, &owner).is_err(),
        "a missing recorded type must not fall back to another type"
    );
}

#[test]
fn rpc_resolution_payload_does_not_grow_with_the_reflected_schema() {
    let component = component();
    let mut registered = RegisteredAgentType {
        type_id: 29u32.try_into().unwrap(),
        agent_type: component
            .metadata
            .find_agent_type_by_name(&AgentTypeName("Counter".into()))
            .unwrap()
            .clone(),
        implemented_by: RegisteredAgentTypeImplementer {
            component_id: component.id,
            component_revision: component.revision,
            component_name: component.component_name.0,
            account_id: component.account_id,
            account_email: component.account_email,
        },
    };
    let rpc = |registered: &RegisteredAgentType| {
        desert_rust::serialize_to_byte_vec(&HostResponseGolemRpcResolvedAgentType {
            result: Ok(Some(RpcAgentTypeReference::from(registered))),
        })
        .unwrap()
    };
    let before = rpc(&registered);
    registered.agent_type.description = "large unused schema documentation".repeat(10_000);
    assert_eq!(rpc(&registered), before);
    let reflection = HostResponseGolemAgentAgentType {
        type_id: Some(registered.type_id),
        result: Ok(Some(RegisteredAgentTypeSchema {
            agent_type: registered.agent_type.clone(),
            implemented_by: registered.implemented_by,
        })),
    };
    let bytes = desert_rust::serialize_to_byte_vec(&reflection).unwrap();
    assert!(bytes.len() > before.len() + registered.agent_type.description.len());
    let recovered: HostResponseGolemAgentAgentType = desert_rust::deserialize(&bytes).unwrap();
    assert_eq!(
        recovered, reflection,
        "explicit reflection must still record the full schema"
    );
}

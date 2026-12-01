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

use crate::model::agent::{A2aDetails, AgentMode, AgentTypeName, Snapshotting};
use crate::schema::agent::{
    AgentConstructorSchema, AgentMethodSchema, AgentTypeKind, AgentTypeSchema, InputSchema,
    NamedField, OutputSchema,
};
use crate::schema::graph::{SchemaGraph, SchemaTypeDef};
use crate::schema::metadata::{Role, TypeId};
use crate::schema::multimodal::{standard_multimodal_schema_type, task_update_schema_type};
use crate::schema::schema_type::{
    DiscriminatorRule, ResultSpec, SchemaType, UnionBranch, UnionSpec, VariantCaseType,
};
use crate::schema::unstructured::unstructured_text_schema_type;
use crate::schema::validation::a2a_handler::{
    A2aHandlerError, A2aHandlerOutput, rejected_case_of, validate_a2a_handler,
};
use crate::schema::validation::placement::PlacementError;
use golem_schema::Empty;
use test_r::test;

fn case(name: &str, payload: SchemaType) -> VariantCaseType {
    VariantCaseType {
        name: name.into(),
        payload: Some(payload),
        metadata: Default::default(),
    }
}

/// A `MultimodalCustom`-style value: a `Role::Multimodal` list with the given cases.
fn custom_multimodal(cases: &[&str]) -> SchemaType {
    let mut ty = SchemaType::list(SchemaType::variant(
        cases
            .iter()
            .map(|name| case(name, unstructured_text_schema_type(Default::default())))
            .collect(),
    ));
    ty.metadata_mut().role = Some(Role::Multimodal);
    ty
}

fn stream(item: SchemaType) -> SchemaType {
    SchemaType::stream(Some(item))
}

fn result(ok: Option<SchemaType>, err: Option<SchemaType>) -> SchemaType {
    SchemaType::result(ResultSpec {
        ok: ok.map(Box::new),
        err: err.map(Box::new),
    })
}

fn record() -> SchemaType {
    SchemaType::record_from_fields([("value", SchemaType::string())])
}

fn agent(parameters: Vec<(&str, SchemaType)>, output: Option<SchemaType>) -> AgentTypeSchema {
    AgentTypeSchema {
        type_name: AgentTypeName("Support".into()),
        kind: AgentTypeKind::Regular,
        description: String::new(),
        source_language: String::new(),
        schema: SchemaGraph::empty(),
        constructor: AgentConstructorSchema {
            name: Some("new".into()),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::Parameters(vec![]),
        },
        methods: vec![AgentMethodSchema {
            name: "on-message".into(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::parameters(
                parameters
                    .into_iter()
                    .map(|(name, ty)| NamedField::user_supplied(name, ty)),
            ),
            output_schema: match output {
                None => OutputSchema::Unit,
                Some(ty) => OutputSchema::Single(Box::new(ty)),
            },
            http_endpoint: vec![],
            read_only: None,
        }],
        dependencies: vec![],
        mode: AgentMode::Durable,
        serial: true,
        http_mount: None,
        snapshotting: Snapshotting::Disabled(Empty {}),
        config: vec![],
        a2a: Some(A2aDetails {
            handler: "on-message".into(),
            accepts: vec![],
            produces: vec![],
            skills: vec![],
        }),
    }
}

fn handler(output: Option<SchemaType>) -> AgentTypeSchema {
    agent(vec![("message", standard_multimodal_schema_type())], output)
}

fn error_of(agent_type: &AgentTypeSchema) -> A2aHandlerError {
    validate_a2a_handler(agent_type).expect_err("handler must be rejected")
}

#[test]
fn every_allowed_handler_output_is_accepted_alone_and_inside_a_result() {
    let err = || Some(SchemaType::string());
    let cases = [
        (None, A2aHandlerOutput::Unit),
        (
            Some(standard_multimodal_schema_type()),
            A2aHandlerOutput::Multimodal,
        ),
        (
            Some(custom_multimodal(&["text", "summary"])),
            A2aHandlerOutput::Multimodal,
        ),
        (
            Some(stream(standard_multimodal_schema_type())),
            A2aHandlerOutput::MultimodalStream,
        ),
        (
            Some(stream(custom_multimodal(&["summary"]))),
            A2aHandlerOutput::MultimodalStream,
        ),
        (
            Some(stream(task_update_schema_type())),
            A2aHandlerOutput::TaskUpdateStream,
        ),
    ];
    for (output, expected) in cases {
        let plain = handler(output.clone());
        let validated = validate_a2a_handler(&plain).unwrap().unwrap();
        assert_eq!(validated.output, expected, "{output:?}");
        assert!(!validated.has_declared_error);
        plain.validate().unwrap();

        let wrapped = handler(Some(result(output.clone(), err())));
        let validated = validate_a2a_handler(&wrapped).unwrap().unwrap();
        assert_eq!(validated.output, expected, "result of {output:?}");
        assert!(validated.has_declared_error);
        wrapped.validate().unwrap();
    }
}

#[test]
fn handler_input_and_output_may_be_named_definitions() {
    let mut agent_type = agent(
        vec![("message", SchemaType::ref_to(TypeId::new("message")))],
        Some(SchemaType::ref_to(TypeId::new("updates"))),
    );
    agent_type.schema.defs = vec![
        SchemaTypeDef {
            id: TypeId::new("message"),
            name: Some("message".into()),
            body: standard_multimodal_schema_type(),
        },
        SchemaTypeDef {
            id: TypeId::new("updates"),
            name: Some("updates".into()),
            body: stream(task_update_schema_type()),
        },
    ];
    let validated = validate_a2a_handler(&agent_type).unwrap().unwrap();
    assert_eq!(validated.output, A2aHandlerOutput::TaskUpdateStream);
}

#[test]
fn each_handler_contract_violation_has_its_own_error() {
    let two_task_update_streams = SchemaType::record_from_fields([
        ("updates", stream(task_update_schema_type())),
        ("more", stream(task_update_schema_type())),
    ]);
    let cases: Vec<(AgentTypeSchema, A2aHandlerError)> = vec![
        (
            agent(
                vec![
                    ("message", standard_multimodal_schema_type()),
                    ("extra", record()),
                ],
                None,
            ),
            A2aHandlerError::WrongParameterCount { count: 2 },
        ),
        (
            agent(vec![], None),
            A2aHandlerError::WrongParameterCount { count: 0 },
        ),
        (
            agent(vec![("message", custom_multimodal(&["text"]))], None),
            A2aHandlerError::InputIsCustomMultimodal {
                parameter: "message".into(),
            },
        ),
        (
            agent(vec![("message", record())], None),
            A2aHandlerError::InputIsNotStandardMultimodal {
                parameter: "message".into(),
            },
        ),
        (
            handler(Some(two_task_update_streams.clone())),
            A2aHandlerError::SeveralStreams {
                count: 2,
                in_result: false,
            },
        ),
        (
            handler(Some(result(
                Some(two_task_update_streams),
                Some(SchemaType::string()),
            ))),
            A2aHandlerError::SeveralStreams {
                count: 2,
                in_result: true,
            },
        ),
        (
            handler(Some(result(
                Some(stream(task_update_schema_type())),
                Some(stream(task_update_schema_type())),
            ))),
            A2aHandlerError::StreamInError,
        ),
        (
            handler(Some(stream(record()))),
            A2aHandlerError::StreamItemNotAllowed {
                found: "a record",
                in_result: false,
            },
        ),
        (
            handler(Some(record())),
            A2aHandlerError::OutputNotAllowed {
                found: "a record",
                in_result: false,
            },
        ),
        (
            handler(Some(result(Some(record()), Some(SchemaType::string())))),
            A2aHandlerError::OutputNotAllowed {
                found: "a record",
                in_result: true,
            },
        ),
    ];
    let mut messages = Vec::new();
    for (agent_type, expected) in cases {
        assert_eq!(error_of(&agent_type), expected);
        let message = agent_type.validate().unwrap_err();
        assert!(
            message.contains(&format!(
                "A2A handler `on-message` is not valid: {expected}"
            )),
            "{message}"
        );
        messages.push(expected.to_string());
    }
    let distinct: std::collections::HashSet<_> = messages.iter().collect();
    assert_eq!(distinct.len(), messages.len(), "{messages:#?}");
}

/// A stream that a list, fixed list, map or union branch holds is still a
/// stream of the handler output.
#[test]
fn streams_behind_collections_and_unions_are_found() {
    let cases = vec![
        (
            handler(Some(result(
                Some(standard_multimodal_schema_type()),
                Some(SchemaType::list(stream(SchemaType::string()))),
            ))),
            A2aHandlerError::StreamInError,
        ),
        (
            handler(Some(result(
                Some(standard_multimodal_schema_type()),
                Some(SchemaType::fixed_list(stream(SchemaType::string()), 2)),
            ))),
            A2aHandlerError::StreamInError,
        ),
        (
            handler(Some(result(
                Some(standard_multimodal_schema_type()),
                Some(SchemaType::map(
                    SchemaType::string(),
                    stream(SchemaType::string()),
                )),
            ))),
            A2aHandlerError::StreamInError,
        ),
        (
            handler(Some(result(
                Some(standard_multimodal_schema_type()),
                Some(SchemaType::union(UnionSpec {
                    branches: vec![UnionBranch {
                        tag: "streamed".into(),
                        body: SchemaType::record_from_fields([(
                            "items",
                            stream(SchemaType::string()),
                        )]),
                        discriminator: DiscriminatorRule::Prefix {
                            prefix: "s:".into(),
                        },
                        metadata: Default::default(),
                    }],
                })),
            ))),
            A2aHandlerError::StreamInError,
        ),
        (
            handler(Some(SchemaType::record_from_fields([
                ("updates", stream(task_update_schema_type())),
                ("more", SchemaType::list(stream(task_update_schema_type()))),
            ]))),
            A2aHandlerError::SeveralStreams {
                count: 2,
                in_result: false,
            },
        ),
    ];
    for (agent_type, expected) in cases {
        assert_eq!(error_of(&agent_type), expected);
    }
}

#[test]
fn handler_must_name_an_existing_method() {
    let mut missing = handler(None);
    missing.a2a.as_mut().unwrap().handler = "on-messages".into();
    assert_eq!(error_of(&missing), A2aHandlerError::MissingMethod);

    let mut constructor = handler(None);
    constructor.a2a.as_mut().unwrap().handler = "new".into();
    assert_eq!(
        error_of(&constructor),
        A2aHandlerError::HandlerIsConstructor
    );

    for agent_type in [missing, constructor] {
        assert!(matches!(
            crate::schema::validation::validate_agent_type_placement(&agent_type)
                .unwrap_err()
                .as_slice(),
            [PlacementError::InvalidA2aHandler { .. }]
        ));
    }
}

#[test]
fn agent_type_without_a2a_has_no_handler_to_check() {
    let mut agent_type = agent(vec![("a", record()), ("b", record())], Some(record()));
    agent_type.a2a = None;
    assert_eq!(validate_a2a_handler(&agent_type).unwrap(), None);
    agent_type.validate().unwrap();
}

#[test]
fn rejected_is_only_a_case_of_the_declared_error_variant_or_enum() {
    let errors = SchemaType::variant(vec![
        case("failed", SchemaType::string()),
        case("rejected", standard_multimodal_schema_type()),
    ]);
    let validated_rejected = |agent_type: &AgentTypeSchema| {
        validate_a2a_handler(agent_type)
            .unwrap()
            .unwrap()
            .rejected_case
    };

    // The case of the declared error variant.
    let declared = handler(Some(result(
        Some(standard_multimodal_schema_type()),
        Some(errors.clone()),
    )));
    assert_eq!(validated_rejected(&declared), Some(1));

    // Through a named definition of the error type.
    let mut named = handler(Some(result(
        Some(standard_multimodal_schema_type()),
        Some(SchemaType::ref_to(TypeId::new("errors"))),
    )));
    named.schema.defs = vec![SchemaTypeDef {
        id: TypeId::new("errors"),
        name: Some("errors".into()),
        body: errors.clone(),
    }];
    assert_eq!(validated_rejected(&named), Some(1));

    // A case of an error enum, whose cases carry no payload.
    let error_enum =
        SchemaType::r#enum(vec!["unavailable".into(), "busy".into(), "rejected".into()]);
    let declared_enum = handler(Some(result(
        Some(standard_multimodal_schema_type()),
        Some(error_enum.clone()),
    )));
    assert_eq!(validated_rejected(&declared_enum), Some(2));
    let mut named_enum = handler(Some(result(
        Some(standard_multimodal_schema_type()),
        Some(SchemaType::ref_to(TypeId::new("errors"))),
    )));
    named_enum.schema.defs = vec![SchemaTypeDef {
        id: TypeId::new("errors"),
        name: Some("errors".into()),
        body: error_enum,
    }];
    assert_eq!(validated_rejected(&named_enum), Some(2));

    let not_rejected = [
        // An error enum without a `rejected` case.
        handler(Some(result(
            Some(standard_multimodal_schema_type()),
            Some(SchemaType::r#enum(vec![
                "unavailable".into(),
                "Rejected".into(),
            ])),
        ))),
        // Flags of the error named `rejected`.
        handler(Some(result(
            Some(standard_multimodal_schema_type()),
            Some(SchemaType::flags(vec!["rejected".into()])),
        ))),
        // A parameter named `rejected`.
        agent(vec![("rejected", standard_multimodal_schema_type())], None),
        // A stream whose items have a `rejected` case.
        handler(Some(stream(custom_multimodal(&["rejected"])))),
        // An `Ok` case named `rejected`.
        handler(Some(result(
            Some(custom_multimodal(&["rejected"])),
            Some(SchemaType::string()),
        ))),
        // A record field of the error named `rejected`.
        handler(Some(result(
            Some(standard_multimodal_schema_type()),
            Some(SchemaType::record_from_fields([(
                "rejected",
                SchemaType::string(),
            )])),
        ))),
        // An error that is not a variant or an enum is one unnamed case.
        handler(Some(result(
            Some(standard_multimodal_schema_type()),
            Some(SchemaType::string()),
        ))),
        handler(Some(result(Some(standard_multimodal_schema_type()), None))),
    ];
    for agent_type in not_rejected {
        assert_eq!(validated_rejected(&agent_type), None, "{agent_type:?}");
        agent_type.validate().unwrap();
    }

    assert_eq!(rejected_case_of(&SchemaGraph::empty(), &errors), Some(1));
}

#[test]
fn agent_type_validation_rejects_a_shape_role_on_a_wrong_shape_or_place() {
    let mut misshaped = SchemaType::list(SchemaType::variant(vec![case(
        "text",
        SchemaType::string(),
    )]));
    misshaped.metadata_mut().role = Some(Role::StandardMultimodal);
    let message = agent(vec![("message", misshaped)], None)
        .validate()
        .unwrap_err();
    assert!(
        message.contains("method 'on-message' parameter 'message'")
            && message.contains("has the wrong shape"),
        "{message}"
    );

    let mut misshaped_update = SchemaType::variant(vec![case("progress", SchemaType::string())]);
    misshaped_update.metadata_mut().role = Some(Role::TaskUpdate);
    let mut in_definition = handler(Some(SchemaType::ref_to(TypeId::new("update"))));
    in_definition.schema.defs = vec![SchemaTypeDef {
        id: TypeId::new("update"),
        name: Some("update".into()),
        body: misshaped_update,
    }];
    in_definition.a2a = None;
    let message = in_definition.validate().unwrap_err();
    assert!(
        message.contains("has the wrong shape") && message.contains("TaskUpdate"),
        "{message}"
    );

    let mut on_field = handler(None);
    on_field.a2a = None;
    on_field.methods[0].input_schema = InputSchema::parameters([NamedField {
        metadata: crate::schema::metadata::MetadataEnvelope {
            role: Some(Role::StandardMultimodal),
            ..Default::default()
        },
        ..NamedField::user_supplied("message", standard_multimodal_schema_type())
    }]);
    let message = on_field.validate().unwrap_err();
    assert!(message.contains("must mark a type"), "{message}");

    let mut in_constructor = handler(None);
    in_constructor.constructor.input_schema = InputSchema::parameters([NamedField::user_supplied(
        "greeting",
        standard_multimodal_schema_type(),
    )]);
    assert!(matches!(
        crate::schema::validation::validate_agent_type_placement(&in_constructor)
            .unwrap_err()
            .as_slice(),
        [PlacementError::MultimodalListNotAllowedInConstructor]
    ));
}

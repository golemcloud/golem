use super::*;
use crate::schema::graph::{SchemaGraph, SchemaTypeDef};
use crate::schema::metadata::TypeId;
use crate::schema::schema_type::{NamedFieldType, VariantCaseType};
use crate::schema::tool::{
    CommandAnnotations, CommandTree, Doc, ErrorCase, ErrorKind, Formatter,
    MonomorphicToolMiddlewareScope, Positionals, ResultSpec, StreamSpec, ToolMiddlewareScope,
};
use test_r::test;

fn tool(name: &str) -> Tool {
    Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree {
            nodes: vec![CommandNode {
                name: name.to_string(),
                aliases: vec![],
                doc: Doc::default(),
                http: None,
                globals: Globals::default(),
                subcommands: vec![],
                body: None,
            }],
        },
        schema: SchemaGraph::empty(),
    }
}

#[test]
fn resource_read_resolves_existing_outputs_and_one_declared_error() {
    let mut definition = tool("report");
    definition.commands.nodes[0].body = Some(CommandBody {
        positionals: Positionals::default(),
        options: vec![],
        flags: vec![],
        constraints: vec![],
        stdin: Some(StreamSpec {
            doc: Doc::default(),
            mime: vec![],
            required: false,
        }),
        stdout: Some(StreamSpec {
            doc: Doc::default(),
            mime: vec!["text/plain".into()],
            required: false,
        }),
        stderr: None,
        result: Some(ResultSpec {
            type_: SchemaType::u32(),
            doc: Doc::default(),
            formatters: vec![Formatter {
                name: "json".into(),
                doc: Doc::default(),
            }],
            default_formatter: "json".into(),
        }),
        errors: ["report-missing", "access-denied"]
            .into_iter()
            .map(|name| ErrorCase {
                name: name.into(),
                doc: Doc::default(),
                kind: ErrorKind::RuntimeError,
                exit_code: 1,
                payload: None,
            })
            .collect(),
        annotations: None,
        prompt_hint: None,
        resource_read: None,
    });
    // Reference validation permits a declaration without MCP eligibility or export.
    assert_eq!(validate_tool(&definition), Ok(()));
    for payload in [
        ResourcePayload::Result,
        ResourcePayload::Stream("stdout".into()),
    ] {
        for not_found in [None, Some("report-missing".into())] {
            definition.commands.nodes[0]
                .body
                .as_mut()
                .unwrap()
                .resource_read = Some(ResourceReadSpec {
                payload: payload.clone(),
                not_found,
            });
            assert_eq!(validate_tool(&definition), Ok(()));
            assert_eq!(
                serde_json::from_str::<Tool>(&serde_json::to_string(&definition).unwrap()).unwrap(),
                definition
            );
            #[cfg(all(
                any(feature = "guest", feature = "host"),
                not(all(feature = "guest", feature = "host"))
            ))]
            {
                use crate::schema::tool::wit::wire;
                let encoded = wire::Tool::try_from(&definition).unwrap();
                let selected = encoded.commands.nodes[0]
                    .body
                    .as_ref()
                    .unwrap()
                    .resource_read
                    .as_ref()
                    .unwrap();
                match &payload {
                    ResourcePayload::Result => {
                        assert!(matches!(selected.payload, wire::ResourcePayload::Result))
                    }
                    ResourcePayload::Stream(name) => assert!(
                        matches!(&selected.payload, wire::ResourcePayload::Stream(actual) if actual == name)
                    ),
                }
                assert_eq!(Tool::try_from(&encoded).unwrap(), definition);
            }
            #[cfg(feature = "full")]
            {
                use prost::Message;
                let encoded =
                    crate::proto::golem::tool::Tool::from(definition.clone()).encode_to_vec();
                let decoded = crate::proto::golem::tool::Tool::decode(encoded.as_slice()).unwrap();
                assert_eq!(Tool::try_from(decoded).unwrap(), definition);
            }
        }
    }
    for payload in [
        ResourcePayload::Stream("stdin".into()),
        ResourcePayload::Stream("stderr".into()),
        ResourcePayload::Stream("missing".into()),
    ] {
        definition.commands.nodes[0]
            .body
            .as_mut()
            .unwrap()
            .resource_read = Some(ResourceReadSpec {
            payload,
            not_found: None,
        });
        assert!(matches!(validate_tool(&definition).unwrap_err().as_slice(),
            [ToolValidationError::InvalidResourceRead { command, .. }] if command == "report"));
    }
    let body = definition.commands.nodes[0].body.as_mut().unwrap();
    body.resource_read = Some(ResourceReadSpec {
        payload: ResourcePayload::Result,
        not_found: Some("missing".into()),
    });
    assert!(validate_tool(&definition).is_err());
    let body = definition.commands.nodes[0].body.as_mut().unwrap();
    body.resource_read.as_mut().unwrap().not_found = Some("report-missing".into());
    body.errors.push(body.errors[0].clone());
    assert!(validate_tool(&definition).is_err());
    let body = definition.commands.nodes[0].body.as_mut().unwrap();
    body.errors.pop();
    body.result = None;
    assert!(validate_tool(&definition).is_err());
    definition.commands.nodes[0]
        .body
        .as_mut()
        .unwrap()
        .resource_read = None;
    assert_eq!(validate_tool(&definition), Ok(()));
}

#[test]
fn rejects_malformed_middleware_identity_and_both_embedded_tools() {
    let middleware = ToolMiddleware {
        name: "Bad_Name".to_string(),
        version: "middleware-v3".to_string(),
        aliases: vec!["Bad_Name".to_string()],
        doc: Doc::default(),
        scope: ToolMiddlewareScope::Monomorphic(Box::new(MonomorphicToolMiddlewareScope {
            presented: tool("BadPresented"),
            expected: Some(tool("BadExpected")),
        })),
        skip_on_cache_hit: false,
        parameter_schema: SchemaGraph::empty(),
    };

    let errors = validate_tool_middleware(&middleware).unwrap_err();
    assert!(errors.iter().any(|e| matches!(
        e,
        ToolMiddlewareValidationError::InvalidIdentifier {
            kind: "tool middleware name",
            ..
        }
    )));
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ToolMiddlewareValidationError::DuplicateIdentity { .. }))
    );
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ToolMiddlewareValidationError::InvalidPresentedTool(_)))
    );
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ToolMiddlewareValidationError::InvalidExpectedTool(_)))
    );
}

#[test]
fn rejects_empty_tool_and_middleware_versions() {
    let mut invalid_tool = tool("valid");
    invalid_tool.version.clear();
    assert!(
        validate_tool(&invalid_tool)
            .unwrap_err()
            .contains(&ToolValidationError::EmptyVersion)
    );
    let middleware = ToolMiddleware {
        name: "valid".into(),
        version: " ".into(),
        aliases: vec![],
        doc: Doc::default(),
        scope: ToolMiddlewareScope::Universal,
        skip_on_cache_hit: false,
        parameter_schema: SchemaGraph::empty(),
    };
    assert_eq!(
        validate_tool_middleware(&middleware).unwrap_err(),
        vec![ToolMiddlewareValidationError::EmptyVersion]
    );
}

#[test]
fn a_cache_ttl_needs_a_read_only_command_and_a_positive_duration() {
    let without_read_only = ToolValidationError::CacheTtlWithoutReadOnly {
        command: "report".into(),
    };
    let zero = ToolValidationError::ZeroCacheTtl {
        command: "report".into(),
    };
    for (read_only, cache_ttl_nanos, expected) in [
        (true, None, vec![]),
        (false, None, vec![]),
        (true, Some(1), vec![]),
        (false, Some(1), vec![without_read_only.clone()]),
        (true, Some(0), vec![zero.clone()]),
        (false, Some(0), vec![without_read_only, zero]),
    ] {
        let mut tool = tool("report");
        tool.commands.nodes[0].body = Some(CommandBody {
            annotations: Some(CommandAnnotations {
                read_only,
                destructive: false,
                idempotent: true,
                open_world: false,
                cache_ttl_nanos,
            }),
            positionals: Positionals::default(),
            options: vec![],
            flags: vec![],
            constraints: vec![],
            stdin: None,
            stdout: None,
            stderr: None,
            result: None,
            errors: vec![],
            prompt_hint: None,
            resource_read: None,
        });
        assert_eq!(validate_tool(&tool).err().unwrap_or_default(), expected);
    }
}

fn universal_middleware(parameter_schema: SchemaGraph) -> ToolMiddleware {
    ToolMiddleware {
        name: "valid".into(),
        version: "1".into(),
        aliases: vec![],
        doc: Doc::default(),
        scope: ToolMiddlewareScope::Universal,
        skip_on_cache_hit: false,
        parameter_schema,
    }
}

#[test]
fn accepts_static_record_and_variant_parameter_schema() {
    let schema = SchemaGraph::anonymous(SchemaType::Record {
        fields: vec![NamedFieldType {
            name: "mode".into(),
            body: SchemaType::Variant {
                cases: vec![VariantCaseType {
                    name: "named".into(),
                    payload: Some(SchemaType::string()),
                    metadata: Default::default(),
                }],
                metadata: Default::default(),
            },
            metadata: Default::default(),
        }],
        metadata: Default::default(),
    });
    assert!(validate_tool_middleware(&universal_middleware(schema)).is_ok());
}

#[test]
fn rejects_nested_and_definition_host_or_async_parameter_types() {
    let schema = SchemaGraph {
        defs: vec![SchemaTypeDef {
            id: TypeId::new("capability"),
            name: None,
            body: SchemaType::permission_card(Default::default()),
        }],
        root: SchemaType::tuple(vec![
            SchemaType::list(SchemaType::stream(Some(SchemaType::string()))),
            SchemaType::ref_to(TypeId::new("capability")),
        ]),
    };
    let errors = validate_tool_middleware(&universal_middleware(schema)).unwrap_err();
    assert!(
        errors.contains(&ToolMiddlewareValidationError::ForbiddenParameterType(
            "stream"
        ))
    );
    assert!(
        errors.contains(&ToolMiddlewareValidationError::ForbiddenParameterType(
            "permission-card"
        ))
    );
}

#[test]
fn rejects_malformed_parameter_graph() {
    let schema = SchemaGraph::anonymous(SchemaType::ref_to(TypeId::new("missing")));
    assert!(
        validate_tool_middleware(&universal_middleware(schema))
            .unwrap_err()
            .iter()
            .any(|error| matches!(
                error,
                ToolMiddlewareValidationError::InvalidParameterSchema(_)
            ))
    );
}

use super::*;
use crate::schema::graph::SchemaGraph;
use test_r::test;

fn tool(name: &str, version: &str) -> Tool {
    Tool {
        version: version.to_string(),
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
fn tool_wit_roundtrip_preserves_filesystem_requirement() {
    for requires_filesystem in [false, true] {
        let mut tool = tool("filesystem-test", "1");
        tool.requires_filesystem = requires_filesystem;
        let wire = wire::Tool::try_from(&tool).unwrap();
        assert_eq!(Tool::try_from(&wire).unwrap(), tool);
    }
}

#[test]
fn tool_metadata_roundtrip_preserves_prompt_environment_and_cache_annotations() {
    for (prompt_hint, cache_ttl_nanos) in [
        (None, Some(u64::MAX)),
        (Some("Use the current directory"), Some(1)),
        (Some(""), None),
    ] {
        let mut tool = tool("directory", "1");
        tool.commands.nodes[0].body = Some(CommandBody {
            positionals: Positionals {
                fixed: vec![],
                tail: None,
            },
            options: vec![OptionSpec {
                long: "directory".into(),
                short: None,
                aliases: vec![],
                doc: Doc::default(),
                value_name: None,
                shape: OptionShape::Scalar(SchemaType::string()),
                default: None,
                required: false,
                env_var: Some("PWD".into()),
            }],
            flags: vec![FlagSpec {
                long: "verbose".into(),
                short: None,
                aliases: vec![],
                doc: Doc::default(),
                shape: FlagShape::BoolFlag(BoolFlagShape {
                    default: false,
                    negatable: false,
                }),
                env_var: Some("VERBOSE".into()),
            }],
            constraints: vec![],
            stdin: None,
            stdout: None,
            stderr: None,
            result: None,
            errors: vec![],
            annotations: Some(CommandAnnotations {
                read_only: true,
                destructive: false,
                idempotent: false,
                open_world: true,
                cache_ttl_nanos,
            }),
            prompt_hint: prompt_hint.map(str::to_string),
            resource_read: None,
        });
        assert_eq!(validation::validate_tool(&tool), Ok(()));
        let wire = wire::Tool::try_from(&tool).unwrap();
        let body = wire.commands.nodes[0].body.as_ref().unwrap();
        assert_eq!(body.prompt_hint.as_deref(), prompt_hint);
        assert_eq!(
            body.annotations.as_ref().unwrap().cache_ttl_nanos,
            cache_ttl_nanos
        );
        assert_eq!(body.options[0].env_var.as_deref(), Some("PWD"));
        assert_eq!(body.flags[0].env_var.as_deref(), Some("VERBOSE"));
        assert_eq!(Tool::try_from(&wire).unwrap(), tool);

        #[cfg(feature = "full")]
        {
            use prost::Message;

            let encoded = crate::proto::golem::tool::Tool::from(tool.clone()).encode_to_vec();
            let decoded = crate::proto::golem::tool::Tool::decode(encoded.as_slice()).unwrap();
            assert_eq!(Tool::try_from(decoded).unwrap(), tool);
        }
    }
}

#[test]
fn tool_middleware_roundtrip_preserves_independent_versions() {
    let middleware = ToolMiddleware {
        name: "redactor".to_string(),
        version: "middleware-7".to_string(),
        aliases: vec!["scrubber".to_string()],
        doc: Doc::default(),
        scope: ToolMiddlewareScope::Monomorphic(Box::new(MonomorphicToolMiddlewareScope {
            presented: tool("public-tool", "presented-2"),
            expected: Some(tool("private-tool", "expected-9")),
        })),
        skip_on_cache_hit: false,
        parameter_schema: SchemaGraph::anonymous(SchemaType::String {
            metadata: Default::default(),
        }),
    };

    let decoded = tool_middleware_from_wit(tool_middleware_to_wit(&middleware).unwrap()).unwrap();
    assert_eq!(decoded, middleware);
}

#[test]
fn universal_middleware_roundtrip_preserves_its_version() {
    let middleware = ToolMiddleware {
        name: "audit".to_string(),
        version: "middleware-only-version".to_string(),
        aliases: vec![],
        doc: Doc::default(),
        scope: ToolMiddlewareScope::Universal,
        skip_on_cache_hit: true,
        parameter_schema: SchemaGraph::empty(),
    };

    let decoded = tool_middleware_from_wit(tool_middleware_to_wit(&middleware).unwrap()).unwrap();
    assert_eq!(decoded, middleware);
}

#[test]
fn malformed_embedded_tool_is_rejected() {
    let middleware = ToolMiddleware {
        name: "redactor".to_string(),
        version: "1".to_string(),
        aliases: vec![],
        doc: Doc::default(),
        scope: ToolMiddlewareScope::Monomorphic(Box::new(MonomorphicToolMiddlewareScope {
            presented: tool("public-tool", "1"),
            expected: None,
        })),
        skip_on_cache_hit: false,
        parameter_schema: SchemaGraph::empty(),
    };
    let mut wire = tool_middleware_to_wit(&middleware).unwrap();
    let wire::ToolMiddlewareScope::Monomorphic(scope) = &mut wire.scope else {
        unreachable!()
    };
    scope.presented.schema.type_nodes[0].body =
        crate::schema::wit::wire::SchemaTypeBody::RefType(i32::MAX);
    scope
        .presented
        .schema
        .defs
        .push(crate::schema::wit::wire::SchemaTypeDef {
            id: "broken".to_string(),
            name: None,
            body: 0,
        });

    assert!(tool_middleware_from_wit(wire).is_err());
}

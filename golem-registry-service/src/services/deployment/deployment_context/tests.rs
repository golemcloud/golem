use super::*;
use crate::repo::model::deployment::{CompiledMcpData, DeploymentCompiledMcpRecord};
use golem_common::model::account::{AccountEmail, AccountId, AccountSummary};
use golem_common::model::agent::{AgentFileContentHash, AgentMode, Snapshotting};
use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretPath, AgentSecretRevision, OAuthDefinition, OAuthSecretStatus,
    SecretSelector,
};
use golem_common::model::application::{ApplicationId, ApplicationName};
use golem_common::model::component::{
    AgentFilePath, AgentFilePermissions, ComponentId, ComponentName, ComponentRevision,
    InitialAgentFile,
};
use golem_common::model::component_metadata::{ComponentMetadata, KnownExports};
use golem_common::model::environment::{EnvironmentId, EnvironmentName, EnvironmentRevision};
use golem_common::model::json::NormalizedJsonValue;
use golem_common::model::mcp_deployment::{
    McpDeployment, McpDeploymentAgentOptions, McpDeploymentId, McpDeploymentRevision,
    McpDeploymentToolOptions,
};
use golem_common::model::tool::{
    RemoteToolDeployment, SecretKeyScope, ToolDeclarationConfig, ToolFilesystemAccess,
    ToolProvisionConfig,
};
use golem_common::model::tool_middleware::ToolMiddlewareMergeMode;
use golem_common::model::tool_release::{
    SystemToolAvailability, ToolRelease, ToolReleaseById, ToolReleaseId, ToolReleaseLifecycle,
    ToolReleaseOrigin, ToolReleaseReference,
};
use golem_common::schema::RegisteredAgentTypeSchema;
use golem_common::schema::agent::{
    AgentConfigDeclarationSchema, AgentConstructorSchema, InputSchema,
};
use golem_common::schema::graph::SchemaTypeDef;
use golem_common::schema::metadata::TypeId;
use golem_common::schema::schema_type::{QuotaTokenSpec, SchemaType, SecretSpec};
use golem_common::schema::schema_value::SchemaValue;
use golem_common::schema::tool::{
    CommandBody, CommandIndex, CommandNode, CommandTree, Doc, Globals, Positionals, Tool,
};
use golem_schema::Empty;
use golem_service_base::custom_api::{
    MountBehaviour, MountFileSource, MountTarget, RouteBehaviour,
};
use golem_service_base::mcp::CompiledMcp;
use golem_service_base::model::agent_secret::AgentSecretOAuth;
use golem_service_base::repo::Blob;
use serde_json::json;
use std::collections::BTreeSet;
use test_r::test;

fn test_environment() -> Environment {
    Environment {
        id: EnvironmentId::new(),
        revision: EnvironmentRevision::INITIAL,
        application_id: ApplicationId::new(),
        application_name: ApplicationName::try_from("app").unwrap(),
        name: EnvironmentName::try_from("dev").unwrap(),
        diff_model_version: 0,
        compatibility_check: false,
        tool_compatibility_mode: Default::default(),
        version_check: false,
        security_overrides: false,
        owner_account_id: AccountId::new(),
        owner_account_email: AccountEmail::new("owner@example.com"),
        current_deployment: None,
    }
}

#[test]
fn static_config_readiness_validates_agent_values_and_missing_values() {
    use golem_common::model::agent::TypedAgentConfigEntry;
    use golem_common::model::component::AgentTypeInitialPermissions;
    use golem_common::model::component_metadata::{AgentTypeProvisionConfig, ConfigBinding};
    use golem_common::schema::TypedSchemaValue;

    for (ty, default, value, nested, accepted) in [
        (SchemaType::u32(), None, None, false, false),
        (SchemaType::u32(), Some("23"), None, false, false),
        (
            SchemaType::u32(),
            Some("23"),
            Some((SchemaType::u32(), SchemaValue::U32(0))),
            false,
            true,
        ),
        (
            SchemaType::u32(),
            Some("23"),
            Some((
                SchemaType::option(SchemaType::u32()),
                SchemaValue::Option { inner: None },
            )),
            false,
            false,
        ),
        (
            SchemaType::option(SchemaType::string()),
            None,
            None,
            false,
            true,
        ),
        (
            SchemaType::option(SchemaType::string()),
            None,
            Some((
                SchemaType::option(SchemaType::u32()),
                SchemaValue::Option { inner: None },
            )),
            false,
            false,
        ),
        (
            SchemaType::option(SchemaType::string()),
            None,
            None,
            true,
            false,
        ),
    ] {
        let path = if nested {
            vec!["group".into(), "value".into()]
        } else {
            vec!["value".into()]
        };
        let declaration = AgentConfigDeclarationSchema {
            source: AgentConfigSource::Local,
            path,
            value_type: ty,
            default_value: default.map(|value| SchemaValue::U32(value.parse().unwrap())),
        };
        let entries = value
            .into_iter()
            .map(|(ty, value)| TypedAgentConfigEntry {
                path: declaration.path.clone(),
                value: TypedSchemaValue::new(SchemaGraph::anonymous(ty), value),
            })
            .collect::<Vec<_>>();
        let mut component = test_tool_component("owner", BTreeMap::new());
        let mut agent = agent_type_with_secret_config(
            AgentTypeName("Owner".into()),
            vec![],
            SchemaType::string(),
        );
        agent.config = vec![declaration.clone()];
        component.metadata = ComponentMetadata::from_parts(
            KnownExports::default(),
            vec![],
            vec![agent.clone()],
            BTreeMap::from([(
                agent.type_name,
                AgentTypeProvisionConfig {
                    initial_permissions: AgentTypeInitialPermissions::default()
                        .to_polymorphic_card(),
                    env: BTreeMap::new(),
                    config: entries.into_iter().map(ConfigBinding::from).collect(),
                    plugins: vec![],
                    files: vec![],
                },
            )]),
        );
        let context = DeploymentContext {
            environment: test_environment(),
            executable_revisions: test_executable_revisions(&[&component]),
            components: BTreeMap::from([(component.component_name.clone(), component)]),
            http_api_deployments: BTreeMap::new(),
            mcp_deployments: BTreeMap::new(),
            registered_agent_types: HashMap::new(),
        };
        let mut errors = vec![];
        context.validate_static_config(&mut errors);
        assert_eq!(errors.is_empty(), accepted, "{errors:?}");
        assert!(errors.iter().all(|error| matches!(error, DeployValidationError::InvalidStaticConfig { agent_type_name, .. } if agent_type_name.0 == "Owner")));
    }
}

fn test_security_scheme(name: SecuritySchemeName) -> SecuritySchemeDetails {
    SecuritySchemeDetails {
        id: golem_common::model::security_scheme::SecuritySchemeId::new(),
        revision: golem_common::model::security_scheme::SecuritySchemeRevision::INITIAL,
        name,
        provider_type: golem_common::model::security_scheme::Provider::Google(Default::default()),
        client_id: openidconnect::ClientId::new("test-client".into()),
        client_secret: openidconnect::ClientSecret::new("test-secret".into()),
        redirect_url: openidconnect::RedirectUrl::new(
            "https://example.com/auth/callback".to_string(),
        )
        .unwrap(),
        scopes: vec![],
        login: golem_common::model::security_scheme::SecuritySchemeLogin::Cookie(Default::default()),
    }
}

fn test_implementer() -> RegisteredAgentTypeImplementer {
    RegisteredAgentTypeImplementer {
        component_id: ComponentId::new(),
        component_revision: ComponentRevision::INITIAL,
        component_name: "component".to_string(),
        account_id: AccountId::new(),
        account_email: AccountEmail::new("owner@example.com"),
    }
}

fn http_context(agents: Vec<AgentTypeSchema>) -> DeploymentContext {
    use golem_common::model::http_api_deployment::{
        HttpApiDeploymentId, HttpApiDeploymentRevision,
    };
    let environment = test_environment();
    let domain = Domain("example.com".into());
    let deployment = HttpApiDeployment {
        tools: BTreeMap::new(),
        scheme: Default::default(),
        id: HttpApiDeploymentId::new(),
        revision: HttpApiDeploymentRevision::INITIAL,
        environment_id: environment.id,
        domain: domain.clone(),
        hash: diff::Hash::empty(),
        agents: agents
            .iter()
            .map(|agent| (agent.type_name.clone(), Default::default()))
            .collect(),
        webhooks_prefix: "/webhooks".into(),
        openapi_endpoint_prefix: "/".into(),
        created_at: jiff::Timestamp::now(),
    };
    DeploymentContext {
        environment,
        executable_revisions: BTreeMap::new(),
        components: BTreeMap::new(),
        http_api_deployments: BTreeMap::from([(domain, deployment)]),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types: agents
            .into_iter()
            .map(|agent| {
                (
                    agent.type_name.clone(),
                    InProgressDeployedRegisteredAgentType {
                        agent_type: agent,
                        implemented_by: test_implementer(),
                        webhook_domain_and_segments: None,
                    },
                )
            })
            .collect(),
    }
}

fn router_agent(name: &str, path: &str) -> AgentTypeSchema {
    use golem_common::model::agent::{CorsOptions, HttpMountDetails, PathSegment};
    use golem_schema::http::LiteralSegment;
    let mut agent = agent_type_with_secret_config(
        AgentTypeName(name.into()),
        vec!["key".into()],
        SchemaType::secret(SecretSpec {
            inner: Box::new(SchemaType::string()),
            category: None,
        }),
    );
    agent.kind = golem_common::schema::AgentTypeKind::HttpRouter;
    agent.mode = AgentMode::Ephemeral;
    agent.http_mount = Some(HttpMountDetails {
        path_prefix: path
            .split('/')
            .filter(|part| !part.is_empty())
            .map(|value| {
                PathSegment::Segment(golem_schema::http::PathSegment::Literal(LiteralSegment {
                    value: value.into(),
                }))
            })
            .collect(),
        auth_details: None,
        phantom_agent: false,
        agent_id_binding: None,
        create_route: None,
        cors_options: CorsOptions {
            allowed_patterns: vec![],
        },
        webhook_suffix: vec![],
        static_bindings: vec![],
        filesystem_bindings: vec![],
        file_response_headers: vec![],
        openapi_provider_method: None,
    });
    agent
}

fn selector_test_path(path: &str) -> Vec<golem_common::model::agent::PathSegment> {
    use golem_common::model::agent::PathSegment;
    use golem_schema::http::{LiteralSegment, PathVariable};
    path.split('/')
        .filter(|s| !s.is_empty())
        .map(|s| {
            if let Some(name) = s.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                if let Some(name) = name.strip_prefix('*') {
                    PathSegment::Segment(golem_schema::http::PathSegment::RemainingPathVariable(
                        PathVariable {
                            variable_name: name.into(),
                        },
                    ))
                } else {
                    PathSegment::Segment(golem_schema::http::PathSegment::PathVariable(
                        PathVariable {
                            variable_name: name.into(),
                        },
                    ))
                }
            } else {
                PathSegment::Segment(golem_schema::http::PathSegment::Literal(LiteralSegment {
                    value: s.into(),
                }))
            }
        })
        .collect()
}

fn selector_test_agent(path: &str) -> AgentTypeSchema {
    use golem_common::model::agent::{
        AgentIdBinding, AgentIdBindingDetails, CorsOptions, HttpEndpointDetails, HttpMethod,
    };
    let mut agent = router_agent("selected", "/unused");
    agent.kind = golem_common::schema::AgentTypeKind::Regular;
    agent.mode = AgentMode::Durable;
    let mount = agent.http_mount.as_mut().unwrap();
    mount.path_prefix = selector_test_path(path);
    mount.phantom_agent = false;
    mount.agent_id_binding = Some(AgentIdBinding::Path(AgentIdBindingDetails {
        name: "instance".into(),
    }));
    let mut method = provider_method("compare");
    method.http_endpoint = vec![HttpEndpointDetails {
        http_method: HttpMethod::Method(golem_schema::http::HttpMethod::Get(Empty {})),
        path_suffix: vec![],
        header_vars: vec![],
        query_vars: vec![],
        auth_details: None,
        cors_options: CorsOptions {
            allowed_patterns: vec![],
        },
        mode: None,
        durable_streams: None,
    }];
    agent.methods = vec![method];
    agent
}

#[test]
fn http_compilation_preserves_route_modes_and_rejects_unserved_redeployment() {
    use golem_common::schema::{NamedField, NamedFieldType, OutputSchema};
    use golem_schema::http::HttpRouteMode;
    use golem_service_base::custom_api::RouteBehaviour;

    for shape in 0..4 {
        let mut agent = selector_test_agent("/events/{instance}");
        let stream = SchemaType::stream(Some(SchemaType::string()));
        match shape {
            0 => {
                agent.methods[0].input_schema =
                    InputSchema::parameters([NamedField::user_supplied("events", stream)])
            }
            1 => agent.methods[0].output_schema = OutputSchema::Single(Box::new(stream)),
            2 => {
                agent.methods[0].output_schema =
                    OutputSchema::Single(Box::new(SchemaType::record(vec![NamedFieldType {
                        name: "events".into(),
                        body: stream,
                        metadata: Default::default(),
                    }])))
            }
            _ => {}
        }
        let mut context = http_context(vec![agent]);
        let mut errors = vec![];
        let routes = context.compile_http_api_routes(
            &BTreeMap::new(),
            &HashMap::new(),
            &mut errors,
            &mut vec![],
            &Default::default(),
        );
        assert!(errors.is_empty(), "{errors:?}");
        let calls: Vec<_> = routes
            .iter()
            .filter_map(|route| match &route.behaviour {
                RouteBehaviour::CallAgent(call) => Some(call),
                _ => None,
            })
            .collect();
        assert!(!calls.is_empty());
        let expected = if shape == 3 {
            HttpRouteMode::Plain
        } else {
            HttpRouteMode::DurableStreams
        };
        assert!(calls.iter().all(|call| call.route_mode == expected));

        let agent = &mut context
            .registered_agent_types
            .values_mut()
            .next()
            .unwrap()
            .agent_type;
        agent.methods[0].http_endpoint[0].mode = Some(if shape == 3 {
            HttpRouteMode::DurableStreams
        } else {
            HttpRouteMode::Plain
        });
        context.compile_http_api_routes(
            &BTreeMap::new(),
            &HashMap::new(),
            &mut errors,
            &mut vec![],
            &Default::default(),
        );
        assert!(!errors.is_empty());
        if shape != 3 {
            assert!(format!("{errors:?}").contains("mode not served yet"));
        }
    }
}

#[test]
fn id_mount_emits_only_the_selector_path_without_constructor_bindings() {
    use golem_service_base::custom_api::{AgentSelection, RouteBehaviour};
    {
        let mut agent = selector_test_agent("/decisions/{instance}/state");
        agent.constructor.input_schema =
            InputSchema::parameters([golem_common::schema::NamedField::user_supplied(
                "instance",
                SchemaType::string(),
            )]);
        let mut errors = vec![];
        let routes = http_context(vec![agent]).compile_http_api_routes(
            &BTreeMap::new(),
            &HashMap::new(),
            &mut errors,
            &mut vec![],
            &Default::default(),
        );
        assert!(errors.is_empty(), "{errors:?}");
        let calls: Vec<_> = routes
            .iter()
            .filter_map(|route| match &route.behaviour {
                RouteBehaviour::CallAgent(call) => Some((route, call)),
                _ => None,
            })
            .collect();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0.path.len(), 3);
        assert_eq!(
            calls[0].1.agent_selection,
            AgentSelection::Path { index: 0.into() }
        );
        assert!(calls[0].1.constructor_parameters.is_empty());
        assert_eq!(calls[0].1.constructor_input.input_schema.fields().len(), 1);
    }
}

#[test]
fn id_mount_validation_preserves_application_binding_ownership() {
    use golem_common::model::agent::{AgentIdBinding, AgentIdBindingDetails};
    use golem_common::schema::NamedField;
    use golem_schema::http::QueryVariable;
    let valid = selector_test_agent("/decisions/{instance}");
    let mut invalid = vec![];
    for path in ["/decisions", "/{instance}/{instance}", "/{*instance}"] {
        let mut agent = valid.clone();
        agent.http_mount.as_mut().unwrap().path_prefix = selector_test_path(path);
        invalid.push(agent);
    }
    let mut agent = valid.clone();
    agent.http_mount.as_mut().unwrap().path_prefix =
        selector_test_path("/decisions/{decision}/{instance}");
    agent.constructor.input_schema =
        InputSchema::parameters([NamedField::user_supplied("decision", SchemaType::string())]);
    invalid.push(agent);
    let mut agent = valid.clone();
    agent.methods[0].http_endpoint[0].path_suffix = selector_test_path("/{instance}");
    invalid.push(agent);
    let mut agent = valid.clone();
    agent.http_mount.as_mut().unwrap().agent_id_binding =
        Some(AgentIdBinding::Query(AgentIdBindingDetails {
            name: "instance".into(),
        }));
    agent.methods[0].http_endpoint[0].query_vars = vec![QueryVariable {
        query_param_name: "instance".into(),
        variable_name: "application_field".into(),
    }];
    invalid.push(agent);
    let mut agent = valid;
    agent.http_mount.as_mut().unwrap().phantom_agent = true;
    invalid.push(agent);
    for agent in invalid {
        let mut errors = vec![];
        http_context(vec![agent]).compile_http_api_routes(
            &BTreeMap::new(),
            &HashMap::new(),
            &mut errors,
            &mut vec![],
            &Default::default(),
        );
        assert!(!errors.is_empty());
    }
}

#[test]
fn id_mount_preserves_method_captures_and_stream_families() {
    use golem_common::schema::{NamedField, OutputSchema};
    use golem_service_base::custom_api::{AgentSelection, MethodParameter, RouteBehaviour};
    for streams in [false, true] {
        let mut agent = selector_test_agent("/decisions/{instance}/literal");
        agent.constructor.input_schema = InputSchema::parameters([
            NamedField::user_supplied("decision", SchemaType::string()),
            NamedField::user_supplied("tenant", SchemaType::string()),
        ]);
        agent.methods[0].input_schema = InputSchema::parameters([
            NamedField::user_supplied("left", SchemaType::u32()),
            NamedField::user_supplied("right", SchemaType::u32()),
        ]);
        agent.methods[0].http_endpoint[0].path_suffix =
            selector_test_path("/compare/{left}/middle/{right}");
        if streams {
            let mut fields = agent.methods[0].input_schema.fields().to_vec();
            fields.push(NamedField::user_supplied(
                "events",
                SchemaType::stream(Some(SchemaType::u32())),
            ));
            agent.methods[0].input_schema = InputSchema::parameters(fields);
            agent.methods[0].output_schema = OutputSchema::Unit;
        }
        let mut context = http_context(vec![agent]);
        context
            .registered_agent_types
            .values_mut()
            .next()
            .unwrap()
            .webhook_domain_and_segments = Some((
            Domain("example.com".into()),
            vec!["callbacks".into(), "selected".into()],
        ));
        let mut errors = vec![];
        let routes = context.compile_http_api_routes(
            &BTreeMap::new(),
            &HashMap::new(),
            &mut errors,
            &mut vec![],
            &Default::default(),
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(
            routes
                .iter()
                .filter(|r| matches!(r.behaviour, RouteBehaviour::WebhookCallback(_)))
                .count(),
            1
        );
        let mut count = 0;
        for route in &routes {
            let RouteBehaviour::CallAgent(call) = &route.behaviour else {
                continue;
            };
            assert_eq!(
                call.agent_selection,
                AgentSelection::Path { index: 0.into() }
            );
            count += 1;
            assert_eq!(call.base_path_variables, 3);
            assert!(call.constructor_parameters.is_empty());
            let methods: Vec<_> = call
                .method_parameters
                .iter()
                .filter_map(|p| match p {
                    MethodParameter::Path {
                        path_segment_index, ..
                    } => Some(u32::from(*path_segment_index)),
                    _ => None,
                })
                .collect();
            assert_eq!(methods, vec![1, 2]);
        }
        assert_eq!(count, if streams { 17 } else { 1 });
        let ids: HashSet<_> = routes.iter().map(|r| r.route_id).collect();
        assert_eq!(ids.len(), routes.len());
    }
}

#[test]
fn id_mount_keeps_existing_exact_route_precedence() {
    use golem_common::model::agent::HttpMethod;
    use golem_common::schema::NamedField;
    {
        let mut selected = selector_test_agent("/x/{instance}/tail");
        selected.methods[0].http_endpoint[0].path_suffix = selector_test_path("/{*rest}");
        selected.methods[0].input_schema =
            InputSchema::parameters([NamedField::user_supplied("rest", SchemaType::string())]);
        let mut errors = vec![];
        http_context(vec![selected]).compile_http_api_routes(
            &BTreeMap::new(),
            &HashMap::new(),
            &mut errors,
            &mut vec![],
            &Default::default(),
        );
        assert!(errors.is_empty(), "{errors:?}");
    }
    for same_method in [false, true] {
        let selected = selector_test_agent("/x/{instance}/tail");
        let mut literal = selector_test_agent("/x/tail");
        literal.type_name = AgentTypeName("literal".into());
        literal.http_mount.as_mut().unwrap().agent_id_binding = None;
        if !same_method {
            literal.methods[0].http_endpoint[0].http_method =
                HttpMethod::Method(golem_schema::http::HttpMethod::Post(Empty {}));
        }
        let mut errors = vec![];
        http_context(vec![selected, literal]).compile_http_api_routes(
            &BTreeMap::new(),
            &HashMap::new(),
            &mut errors,
            &mut vec![],
            &Default::default(),
        );
        assert!(errors.is_empty(), "{errors:?}");
    }
    let mut selected = selector_test_agent("/x/{instance}");
    selected.methods[0].http_endpoint[0].path_suffix = selector_test_path("/{value}");
    selected.methods[0].input_schema =
        InputSchema::parameters([NamedField::user_supplied("value", SchemaType::string())]);
    let mut errors = vec![];
    http_context(vec![selected]).compile_http_api_routes(
        &BTreeMap::new(),
        &HashMap::new(),
        &mut errors,
        &mut vec![],
        &Default::default(),
    );
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn query_id_mount_reserves_stream_controls() {
    use golem_common::model::agent::{AgentIdBinding, AgentIdBindingDetails};
    use golem_service_base::custom_api::{AgentSelection, RouteBehaviour};
    {
        for name in ["instance", "offset", "live", "cursor"] {
            for streams in [false, true] {
                let mut agent = selector_test_agent("/decisions");
                agent.http_mount.as_mut().unwrap().agent_id_binding =
                    Some(AgentIdBinding::Query(AgentIdBindingDetails {
                        name: name.into(),
                    }));
                if streams {
                    agent.methods[0].output_schema = golem_common::schema::OutputSchema::Single(
                        Box::new(SchemaType::stream(Some(SchemaType::u32()))),
                    );
                }
                let mut errors = vec![];
                let routes = http_context(vec![agent]).compile_http_api_routes(
                    &BTreeMap::new(),
                    &HashMap::new(),
                    &mut errors,
                    &mut vec![],
                    &Default::default(),
                );
                if streams && name != "instance" {
                    assert!(
                        errors
                            .iter()
                            .any(|e| e.to_string().contains("query control")),
                        "{errors:?}"
                    );
                    assert!(
                        !routes
                            .iter()
                            .any(|r| matches!(r.behaviour, RouteBehaviour::CallAgent(_)))
                    );
                } else {
                    assert!(errors.is_empty(), "{errors:?}");
                    for route in &routes {
                        if let RouteBehaviour::CallAgent(call) = &route.behaviour {
                            assert_eq!(
                                call.agent_selection,
                                AgentSelection::Query { name: name.into() }
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn id_file_and_create_routes_keep_constructor_schema_security_and_location() {
    use golem_common::model::agent::{AgentHttpAuthDetails, AgentIdBinding, AgentIdBindingDetails};
    use golem_common::model::http_api_deployment::{
        HttpApiDeploymentAgentSecurity, TestSessionHeaderAgentSecurity,
    };
    use golem_common::schema::NamedField;
    use golem_service_base::custom_api::{AgentSelection, PathSegment, RouteBehaviour, RouteMatch};
    for query in [false, true] {
        let mut agent = selector_test_agent(if query {
            "/decisions"
        } else {
            "/decisions/{instance}"
        });
        agent.constructor.input_schema =
            InputSchema::parameters([NamedField::user_supplied("decision", SchemaType::string())]);
        let mount = agent.http_mount.as_mut().unwrap();
        if query {
            mount.agent_id_binding = Some(AgentIdBinding::Query(AgentIdBindingDetails {
                name: "instance".into(),
            }));
        }
        mount.create_route = Some(selector_test_path("/decisions/create"));
        for variable in [
            golem_common::model::agent::SystemVariable::AgentVersion,
            golem_common::model::agent::SystemVariable::AgentType,
        ] {
            let segment = golem_common::model::agent::PathSegment::SystemVariable(
                golem_common::model::agent::SystemVariableSegment { value: variable },
            );
            mount.path_prefix.insert(0, segment.clone());
            mount.create_route.as_mut().unwrap().insert(0, segment);
        }
        mount.filesystem_bindings =
            vec![golem_schema::http::FileMapping::compile("/*", "/public/$1").unwrap()];
        mount.auth_details = Some(AgentHttpAuthDetails { required: true });
        mount.cors_options.allowed_patterns = vec!["https://client.example".into()];
        let mut context = http_context(vec![agent]);
        context.environment.security_overrides = true;
        context
            .http_api_deployments
            .values_mut()
            .next()
            .unwrap()
            .agents
            .values_mut()
            .next()
            .unwrap()
            .security = Some(HttpApiDeploymentAgentSecurity::TestSessionHeader(
            TestSessionHeaderAgentSecurity {
                header_name: "X-Session".into(),
            },
        ));
        let mut errors = vec![];
        let routes = context.compile_http_api_routes(
            &BTreeMap::new(),
            &HashMap::new(),
            &mut errors,
            &mut vec![],
            &Default::default(),
        );
        assert!(errors.is_empty(), "{errors:?}");
        let expected = if query {
            AgentSelection::Query {
                name: "instance".into(),
            }
        } else {
            AgentSelection::Path { index: 0.into() }
        };
        let create = routes
            .iter()
            .find(|route| matches!(route.behaviour, RouteBehaviour::CreateAgent(_)))
            .unwrap();
        assert!(matches!(
            &create.route_match,
            RouteMatch::Method {
                method: golem_common::model::agent::HttpMethod::Method(
                    golem_schema::http::HttpMethod::Post(_)
                ),
                trailing_slash: false
            }
        ));
        assert_eq!(
            create.path,
            vec![
                PathSegment::Literal {
                    value: "selected".into()
                },
                PathSegment::Literal { value: "0".into() },
                PathSegment::Literal {
                    value: "decisions".into()
                },
                PathSegment::Literal {
                    value: "create".into()
                }
            ]
        );
        let RouteBehaviour::CreateAgent(creation) = &create.behaviour else {
            unreachable!()
        };
        assert_eq!(creation.agent.agent_selection, expected);
        assert!(creation.agent.constructor_parameters.is_empty());
        assert_eq!(
            creation.agent.constructor_input.input_schema.fields().len(),
            1
        );
        let files = routes
            .iter()
            .find(|route| matches!(route.behaviour, RouteBehaviour::Mount(_)))
            .unwrap();
        let RouteBehaviour::Mount(files_mount) = &files.behaviour else {
            unreachable!()
        };
        assert_eq!(files_mount.files.agent().agent_selection, expected);
        assert!(files_mount.files.agent().constructor_parameters.is_empty());
        assert_eq!(creation.location, files.path);
        for route in [create, files] {
            assert!(
                matches!(&route.security, crate::model::api_definition::UnboundRouteSecurity::SessionFromHeader(header) if header.header_name == "X-Session")
            );
            assert_eq!(route.cors.allowed_patterns[0].0, "https://client.example");
        }
        let preflight = routes
            .iter()
            .find(|route| {
                route.path == create.path
                    && matches!(route.behaviour, RouteBehaviour::CorsPreflight(_))
            })
            .unwrap();
        let RouteBehaviour::CorsPreflight(preflight) = &preflight.behaviour else {
            unreachable!()
        };
        assert!(preflight.method_policies.iter().any(|policy| {
            policy.allowed_headers.contains("content-type")
                && policy.allowed_headers.contains("idempotency-key")
                && policy.allowed_headers.contains("x-session")
        }));
    }
}

#[test]
fn create_routes_reject_key_binding_capture_paths_and_duplicate_posts() {
    use golem_common::model::agent::HttpMethod;
    for invalid in 0..3 {
        let mut agent = selector_test_agent("/decisions/{instance}");
        let mount = agent.http_mount.as_mut().unwrap();
        mount.create_route = Some(selector_test_path("/decisions/create"));
        match invalid {
            0 => {
                mount.agent_id_binding = None;
                mount.path_prefix = selector_test_path("/decisions");
            }
            1 => mount.create_route = Some(selector_test_path("/decisions/{other}")),
            _ => {
                agent.methods[0].http_endpoint[0].http_method =
                    HttpMethod::Method(golem_schema::http::HttpMethod::Post(Empty {}));
                agent.http_mount.as_mut().unwrap().create_route =
                    Some(selector_test_path("/decisions"));
                agent.http_mount.as_mut().unwrap().path_prefix = selector_test_path("/decisions");
                agent.http_mount.as_mut().unwrap().agent_id_binding =
                    Some(golem_common::model::agent::AgentIdBinding::Query(
                        golem_common::model::agent::AgentIdBindingDetails {
                            name: "instance".into(),
                        },
                    ));
            }
        }
        let mut errors = vec![];
        http_context(vec![agent]).compile_http_api_routes(
            &BTreeMap::new(),
            &HashMap::new(),
            &mut errors,
            &mut vec![],
            &Default::default(),
        );
        assert!(!errors.is_empty(), "case {invalid}");
    }
    let mut first = selector_test_agent("/first/{instance}");
    let mut second = selector_test_agent("/second/{instance}");
    second.type_name = AgentTypeName("second".into());
    for agent in [&mut first, &mut second] {
        agent.http_mount.as_mut().unwrap().create_route = Some(selector_test_path("/create"));
    }
    let mut errors = vec![];
    http_context(vec![first, second]).compile_http_api_routes(
        &BTreeMap::new(),
        &HashMap::new(),
        &mut errors,
        &mut vec![],
        &Default::default(),
    );
    assert!(
        errors
            .iter()
            .any(|error| matches!(error, DeployValidationError::RouteIsAmbiguous { .. })),
        "{errors:?}"
    );
}

fn provider_method(name: &str) -> golem_common::schema::AgentMethodSchema {
    golem_common::schema::AgentMethodSchema {
        name: name.into(),
        description: String::new(),
        prompt_hint: None,
        input_schema: InputSchema::Parameters(vec![]),
        output_schema: golem_common::schema::OutputSchema::Single(Box::new(SchemaType::string())),
        http_endpoint: vec![],
        read_only: None,
    }
}

#[test]
fn tooling_corpus_keeps_router_provisioning_and_secret_config() {
    use golem_common::schema::schema_type::SecretSpec;
    use golem_schema::http::FileMapping;

    let corpus: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../golem-service-base/tests/fixtures/http-handlers/corpus.json"
    ))
    .unwrap();
    for id in ["tooling-router-provisioning", "tooling-router-config"] {
        let case = corpus["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["id"] == id)
            .unwrap();
        assert!(case["expect"]["included"].as_bool().unwrap(), "{id}");
    }

    let mut router = router_agent("site", "/");
    router.config[0].value_type = SchemaType::secret(SecretSpec {
        inner: Box::new(SchemaType::string()),
        category: None,
    });
    router.http_mount.as_mut().unwrap().static_bindings =
        vec![FileMapping::compile("/", "/index.html").unwrap()];
    let context = http_context(vec![router]);

    let mut route_errors = vec![];
    let routes = context.compile_http_api_routes(
        &BTreeMap::new(),
        &HashMap::new(),
        &mut route_errors,
        &mut Vec::new(),
        &Default::default(),
    );
    assert!(
        route_errors.is_empty(),
        "tooling-router-provisioning: {route_errors:?}"
    );
    assert!(
        routes.iter().any(|route| matches!(
            &route.behaviour,
            golem_service_base::custom_api::RouteBehaviour::Mount(mount)
                if matches!(mount.files, MountFileSource::Router { .. }) && mount.file_bindings.len() == 1
        )),
        "tooling-router-provisioning"
    );

    let mut secret_errors = vec![];
    let (creations, updates, replacements) = context.deployment_agent_secret_creations_and_updates(
        Vec::new(),
        Vec::new(),
        false,
        &mut secret_errors,
    );
    assert!(matches!(
        secret_errors.as_slice(),
        [DeployValidationError::AgentSecretReferenceNotFound { .. }]
    ));
    assert!(creations.is_empty(), "tooling-router-config");
    assert!(updates.is_empty(), "tooling-router-config");
    assert!(replacements.is_empty(), "tooling-router-config");
}

#[test]
fn http_mount_compilation_loads_metadata_corpus() {
    use golem_schema::http::FileMapping;
    use golem_service_base::custom_api::RouteBehaviour;
    let corpus: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../golem-service-base/tests/fixtures/http-handlers/corpus.json"
    ))
    .unwrap();
    let ids = [
        "metadata-static-only",
        "metadata-provider-only",
        "metadata-durable-router",
        "metadata-parameterized-router",
    ];
    for id in ids {
        let case = corpus["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["id"] == id)
            .unwrap();
        let input = &case["input"];
        let mut agent = router_agent("site", input["mounts"][0].as_str().unwrap());
        if input["mode"] == "durable" {
            agent.mode = AgentMode::Durable;
        }
        agent.constructor.input_schema = InputSchema::Parameters(
            input["constructor"]
                .as_array()
                .unwrap()
                .iter()
                .map(|field| {
                    golem_common::schema::NamedField::user_supplied(
                        field[0].as_str().unwrap(),
                        SchemaType::string(),
                    )
                })
                .collect(),
        );
        if let Some(mappings) = input["static_bindings"].as_array() {
            agent.http_mount.as_mut().unwrap().static_bindings = FileMapping::compile_list(
                mappings
                    .iter()
                    .map(|mapping| (mapping[0].as_str().unwrap(), mapping[1].as_str().unwrap())),
            )
            .unwrap();
        }
        if let Some(provider) = input["provider"].as_str() {
            agent.http_mount.as_mut().unwrap().openapi_provider_method = Some(provider.into());
            agent.methods = vec![provider_method(provider)];
        }
        let context = http_context(vec![agent]);
        let mut errors = vec![];
        let routes = context.compile_http_api_routes(
            &BTreeMap::new(),
            &HashMap::new(),
            &mut errors,
            &mut vec![],
            &Default::default(),
        );
        if let Some(expected_error) = case["expect"]["error"].as_str() {
            let expected_message = match expected_error {
                "router-mode" => "HTTP router agents must be ephemeral",
                "router-constructor" => "HTTP router constructors cannot have input parameters",
                other => panic!("{id}: unhandled validation category {other}"),
            };
            assert!(
                errors
                    .iter()
                    .any(|error| error.to_string().contains(expected_message)),
                "{id}: {errors:?}"
            );
        } else {
            assert!(errors.is_empty(), "{id}: {errors:?}");
            let RouteBehaviour::Mount(router) = &routes[0].behaviour else {
                panic!("{id}: expected router")
            };
            assert_eq!(
                router
                    .handler
                    .as_ref()
                    .map(|MountTarget::AgentMethod(target)| target.method.method_name.as_str()),
                case["expect"]["handler"].as_str(),
                "{id}"
            );
            assert_eq!(
                router
                    .openapi_provider
                    .as_ref()
                    .map(|MountTarget::AgentMethod(target)| target.method.method_name.as_str()),
                case["expect"]["provider"].as_str(),
                "{id}"
            );
            let bytes = desert_rust::serialize_to_byte_vec(&routes[0]).unwrap();
            let reloaded: UnboundCompiledRoute = desert_rust::deserialize(&bytes).unwrap();
            reloaded
                .route_match
                .validate(&reloaded.path, &reloaded.behaviour)
                .unwrap();
        }
    }
}

#[test]
async fn router_index_preparation_reuses_upload_hash_and_pins_policy() {
    use super::super::router_file_index::prepare_router_file_indexes;
    use golem_common::model::component::{AgentFilePermissions, InitialAgentFile};
    use golem_common::model::component_metadata::AgentTypeProvisionConfig;
    use golem_common::model::path::AgentFilePath;
    use golem_service_base::custom_api::RouteBehaviour;
    use golem_service_base::replayable_stream::ReplayableStream;
    use golem_service_base::service::initial_agent_files::InitialAgentFilesService;
    use golem_service_base::storage::blob::memory::InMemoryBlobStorage;
    use std::sync::Arc;
    let files = Arc::new(InitialAgentFilesService::new(Arc::new(
        InMemoryBlobStorage::new(),
    )));
    let mut context = http_context(vec![router_agent("selected", "/")]);
    let key = files
        .put_if_not_exists(
            context.environment.id,
            b"abc"
                .to_vec()
                .map_item(|item| item.map_err(anyhow::Error::from))
                .map_error(anyhow::Error::from),
        )
        .await
        .unwrap();
    let file = InitialAgentFile {
        path: AgentFilePath::from_abs_str("/public/a").unwrap(),
        content_hash: key,
        permissions: AgentFilePermissions::ReadOnly,
        size: 3,
    };
    let provision = |file| AgentTypeProvisionConfig {
        files: vec![file],
        env: BTreeMap::new(),
        config: Default::default(),
        plugins: vec![],
        initial_permissions: golem_common::model::card::PolymorphicCard {
            card_id: golem_common::model::card::CardId::new(),
            parent_ids: vec![],
            lower_positive: vec![],
            lower_negative: vec![],
            upper_positive: vec![],
            upper_negative: vec![],
            created_at: jiff::Timestamp::now(),
            expires_at: None,
            system_card: false,
        },
    };
    let mut component = test_tool_component("component", BTreeMap::new());
    component.environment_id = context.environment.id;
    let implementer = &mut context
        .registered_agent_types
        .get_mut(&AgentTypeName("selected".into()))
        .unwrap()
        .implemented_by;
    implementer.component_id = component.id;
    implementer.component_revision = component.revision;
    let mut other_file = file.clone();
    other_file.path = AgentFilePath::from_abs_str("/private/other").unwrap();
    component.metadata = ComponentMetadata::default().with_provision_configs(BTreeMap::from([
        (AgentTypeName("selected".into()), provision(file)),
        (AgentTypeName("other".into()), provision(other_file)),
    ]));
    context
        .executable_revisions
        .insert(component.id, component.revision);
    context
        .components
        .insert(component.component_name.clone(), component.clone());
    let mut errors = vec![];
    let mut routes = context.compile_http_api_routes(
        &BTreeMap::new(),
        &HashMap::new(),
        &mut errors,
        &mut vec![],
        &Default::default(),
    );
    assert!(errors.is_empty(), "{errors:?}");
    drop(files);
    prepare_router_file_indexes(&context, &mut routes).unwrap();
    let RouteBehaviour::Mount(MountBehaviour {
        files: MountFileSource::Router { agent, file_index },
        ..
    }) = &routes[0].behaviour
    else {
        unreachable!()
    };
    assert_eq!(
        file_index
            .iter()
            .map(|file| file.path.as_str())
            .collect::<Vec<_>>(),
        vec!["/public/a"]
    );
    assert_eq!(agent.component_revision, component.revision);
    assert_eq!(file_index[0].size, 3);
    assert_eq!(
        file_index[0].blob_key.0.as_blake3_hash().to_hex().as_str(),
        "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
    );

    let bytes = desert_rust::serialize_to_byte_vec(&routes).unwrap();
    let reloaded: Vec<UnboundCompiledRoute> = desert_rust::deserialize(&bytes).unwrap();
    let RouteBehaviour::Mount(MountBehaviour {
        files: MountFileSource::Router { file_index, .. },
        ..
    }) = &reloaded[0].behaviour
    else {
        unreachable!()
    };
    assert_eq!(file_index[0].blob_key, key);
    assert_eq!(file_index[0].size, 3);
    context
        .components
        .get_mut(&component.component_name)
        .unwrap()
        .revision = ComponentRevision::try_from(99u64).unwrap();
    context
        .executable_revisions
        .insert(component.id, ComponentRevision::try_from(99u64).unwrap());
    assert!(prepare_router_file_indexes(&context, &mut routes).is_err());
    let mut provisions = component.metadata.agent_type_provision_configs().clone();
    provisions
        .get_mut(&AgentTypeName("selected".into()))
        .unwrap()
        .files[0]
        .path = AgentFilePath::from_abs_str("/public/bad\\name").unwrap();
    component.metadata = component.metadata.with_provision_configs(provisions);
    context
        .executable_revisions
        .insert(component.id, component.revision);
    context
        .components
        .insert(component.component_name.clone(), component);
    assert!(matches!(
        prepare_router_file_indexes(&context, &mut routes),
        Err(DeploymentWriteError::DeploymentValidationFailed(_))
    ));
}

#[test]
fn http_mount_compilation_provider_limit_and_order() {
    let agents = (0..65)
        .map(|index| {
            let mut agent = router_agent(
                &format!("site{index:02}"),
                &format!("/mount{:02}", 64 - index),
            );
            agent.http_mount.as_mut().unwrap().openapi_provider_method = Some("describe".into());
            agent.methods.push(provider_method("describe"));
            agent
        })
        .collect::<Vec<_>>();
    for count in [64, 65] {
        let context = http_context(agents[..count].to_vec());
        let mut errors = vec![];
        let routes = context.compile_http_api_routes(
            &BTreeMap::new(),
            &HashMap::new(),
            &mut errors,
            &mut vec![],
            &Default::default(),
        );
        assert_eq!(errors.is_empty(), count == 64, "{errors:?}");
        if count == 64 {
            assert!(
                routes
                    .windows(2)
                    .all(|routes| routes[0].route_id < routes[1].route_id)
            );
            assert_eq!(routes[0].path[0].literal_value(), Some("mount01"));
            assert_eq!(routes[63].path[0].literal_value(), Some("mount64"));
        }
    }
    let context = http_context(vec![router_agent("a", "/a/b"), router_agent("z", "/a-")]);
    let mut errors = vec![];
    let routes = context.compile_http_api_routes(
        &BTreeMap::new(),
        &HashMap::new(),
        &mut errors,
        &mut vec![],
        &Default::default(),
    );
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(routes[0].path[0].literal_value(), Some("a-"));
    assert!(routes[0].route_id < routes[1].route_id);
}

#[test]
fn http_mount_compilation_rejects_equal_not_nested_or_literal_parameter_overlap() {
    use golem_common::model::agent::PathSegment;
    use golem_schema::http::{FileMapping, PathVariable};
    let live = |name: &str| {
        let mut agent = router_agent(name, "/site");
        agent.kind = golem_common::schema::AgentTypeKind::Regular;
        agent.mode = AgentMode::Durable;
        let mount = agent.http_mount.as_mut().unwrap();
        mount.path_prefix.push(PathSegment::Segment(
            golem_schema::http::PathSegment::PathVariable(PathVariable {
                variable_name: "id".into(),
            }),
        ));
        mount.filesystem_bindings = vec![FileMapping::compile("/*", "/public/$1").unwrap()];
        agent.constructor.input_schema =
            InputSchema::Parameters(vec![golem_common::schema::NamedField::user_supplied(
                "id",
                SchemaType::string(),
            )]);
        agent
    };
    for (agents, accepted) in [
        (
            vec![router_agent("a", "/site"), router_agent("b", "/site")],
            false,
        ),
        (vec![live("a"), live("b")], false),
        (
            vec![router_agent("a", "/site"), router_agent("b", "/site/child")],
            true,
        ),
        (vec![live("a"), router_agent("b", "/site/fixed")], true),
    ] {
        let context = http_context(agents);
        let mut errors = vec![];
        context.compile_http_api_routes(
            &BTreeMap::new(),
            &HashMap::new(),
            &mut errors,
            &mut vec![],
            &Default::default(),
        );
        assert_eq!(errors.is_empty(), accepted, "{errors:?}");
    }
}

#[test]
fn http_mount_compilation_typed_filesystem_overlap_and_reserved_bindings() {
    use golem_common::model::agent::{CorsOptions, HttpEndpointDetails, HttpMethod};
    use golem_schema::http::FileMapping;
    use golem_service_base::custom_api::{PathSegment, RouteBehaviour};
    let mut agent = router_agent("site", "/site");
    agent.kind = golem_common::schema::AgentTypeKind::Regular;
    agent.mode = AgentMode::Durable;
    agent.http_mount.as_mut().unwrap().filesystem_bindings =
        vec![FileMapping::compile("/*", "/public/$1").unwrap()];
    let mut method = provider_method("typed");
    method.http_endpoint = vec![HttpEndpointDetails {
        http_method: HttpMethod::Method(golem_schema::http::HttpMethod::Get(Empty {})),
        path_suffix: vec![],
        header_vars: vec![],
        query_vars: vec![],
        auth_details: None,
        cors_options: CorsOptions {
            allowed_patterns: vec![],
        },
        mode: None,
        durable_streams: None,
    }];
    agent.methods = vec![method];
    let context = http_context(vec![agent]);
    let mut errors = vec![];
    let routes = context.compile_http_api_routes(
        &BTreeMap::new(),
        &HashMap::new(),
        &mut errors,
        &mut vec![],
        &Default::default(),
    );
    assert!(errors.is_empty(), "{errors:?}");
    assert!(
        routes
            .iter()
            .any(|route| matches!(&route.behaviour, RouteBehaviour::Mount(mount) if matches!(mount.files, MountFileSource::Live { .. })))
    );
    assert!(
        routes
            .iter()
            .any(|route| matches!(route.behaviour, RouteBehaviour::CallAgent(_)))
    );
    let encoded = desert_rust::serialize_to_byte_vec(&routes).unwrap();
    let typed = routes
        .iter()
        .find(|route| matches!(route.behaviour, RouteBehaviour::CallAgent(_)))
        .unwrap();
    let typed_bytes = desert_rust::serialize_to_byte_vec(typed).unwrap();
    let mut with_slash: UnboundCompiledRoute = desert_rust::deserialize(&typed_bytes).unwrap();
    if let golem_service_base::custom_api::RouteMatch::Method { trailing_slash, .. } =
        &mut with_slash.route_match
    {
        *trailing_slash = true;
    }
    let mut distinct: Vec<UnboundCompiledRoute> = desert_rust::deserialize(&encoded).unwrap();
    distinct.push(with_slash);
    validate_final_http_api_router(&typed.domain, &distinct, &HashMap::new(), &mut errors);
    assert!(errors.is_empty(), "{errors:?}");
    for (path, method, accepted) in [
        (
            vec![PathSegment::Literal {
                value: "openapi.json".into(),
            }],
            HttpMethod::Method(golem_schema::http::HttpMethod::Get(Empty {})),
            false,
        ),
        (
            vec![PathSegment::Literal {
                value: "openapi.json".into(),
            }],
            HttpMethod::Method(golem_schema::http::HttpMethod::Post(Empty {})),
            true,
        ),
        (
            vec![PathSegment::Variable {
                display_name: "other".into(),
            }],
            HttpMethod::Method(golem_schema::http::HttpMethod::Get(Empty {})),
            true,
        ),
    ] {
        let mut routes: Vec<UnboundCompiledRoute> = desert_rust::deserialize(&encoded).unwrap();
        let typed = routes
            .iter_mut()
            .find(|route| matches!(route.behaviour, RouteBehaviour::CallAgent(_)))
            .unwrap();
        typed.path = path;
        typed.route_match = method.into();
        let mut errors = vec![];
        validate_final_http_api_router(
            &Domain("example.com".into()),
            &routes,
            &HashMap::new(),
            &mut errors,
        );
        assert_eq!(errors.is_empty(), accepted, "{errors:?}");
    }
    for (last, accepted) in [
        (
            PathSegment::Literal {
                value: "specific".into(),
            },
            false,
        ),
        (
            PathSegment::CatchAll {
                display_name: "rest".into(),
            },
            true,
        ),
    ] {
        let mut routes: Vec<UnboundCompiledRoute> = desert_rust::deserialize(&encoded).unwrap();
        let typed = routes
            .iter_mut()
            .find(|route| matches!(route.behaviour, RouteBehaviour::CallAgent(_)))
            .unwrap();
        typed.path = vec![
            PathSegment::Literal {
                value: "hooks".into(),
            },
            last,
        ];
        typed.route_match =
            HttpMethod::Method(golem_schema::http::HttpMethod::Post(Empty {})).into();
        routes.push(UnboundCompiledRoute {
            domain: Domain("example.com".into()),
            route_id: 99,
            route_match: HttpMethod::Method(golem_schema::http::HttpMethod::Post(Empty {})).into(),
            path: vec![
                PathSegment::Literal {
                    value: "hooks".into(),
                },
                PathSegment::Variable {
                    display_name: "promise-id".into(),
                },
            ],
            behaviour: RouteBehaviour::WebhookCallback(
                golem_service_base::custom_api::WebhookCallbackBehaviour {
                    component_id: ComponentId::new(),
                },
            ),
            security: crate::model::api_definition::UnboundRouteSecurity::None,
            cors: golem_service_base::custom_api::CorsOptions {
                allowed_patterns: vec![],
            },
        });
        let mut errors = vec![];
        validate_final_http_api_router(
            &Domain("example.com".into()),
            &routes,
            &HashMap::new(),
            &mut errors,
        );
        assert_eq!(errors.is_empty(), accepted, "{errors:?}");
    }
    for (callback, post, accepted) in [
        ("/auth/%63allback", false, false),
        ("/auth/%63allback/", false, true),
        ("/auth/callback", true, true),
    ] {
        let name = SecuritySchemeName("login".into());
        let scheme = SecuritySchemeDetails {
            id: golem_common::model::security_scheme::SecuritySchemeId::new(),
            revision: golem_common::model::security_scheme::SecuritySchemeRevision::INITIAL,
            name: name.clone(),
            provider_type: golem_common::model::security_scheme::Provider::Google(
                Default::default(),
            ),
            client_id: openidconnect::ClientId::new("test-client".into()),
            client_secret: openidconnect::ClientSecret::new("test-secret".into()),
            redirect_url: openidconnect::RedirectUrl::new(format!("https://example.com{callback}"))
                .unwrap(),
            scopes: vec![],
            login: golem_common::model::security_scheme::SecuritySchemeLogin::Cookie(
                Default::default(),
            ),
        };
        let mut routes: Vec<UnboundCompiledRoute> = desert_rust::deserialize(&encoded).unwrap();
        let typed = routes
            .iter_mut()
            .find(|route| matches!(route.behaviour, RouteBehaviour::CallAgent(_)))
            .unwrap();
        typed.path = vec![
            PathSegment::Literal {
                value: "auth".into(),
            },
            PathSegment::Literal {
                value: "callback".into(),
            },
        ];
        typed.route_match = if post {
            HttpMethod::Method(golem_schema::http::HttpMethod::Post(Empty {}))
        } else {
            HttpMethod::Method(golem_schema::http::HttpMethod::Get(Empty {}))
        }
        .into();
        typed.security = crate::model::api_definition::UnboundRouteSecurity::SecurityScheme(
            crate::model::api_definition::UnboundSecuritySchemeRouteSecurity {
                security_scheme: name.clone(),
            },
        );
        let mut errors = vec![];
        validate_final_http_api_router(
            &Domain("example.com".into()),
            &routes,
            &HashMap::from([(name.clone(), scheme.clone())]),
            &mut errors,
        );
        assert_eq!(errors.is_empty(), accepted, "{callback}: {errors:?}");

        if callback == "/auth/callback" && post {
            let assert_origin = |callback_url: &str, public_origin: &str, accepted: bool| {
                let mut candidate = scheme.clone();
                candidate.redirect_url =
                    openidconnect::RedirectUrl::new(callback_url.to_string()).unwrap();
                let mut origin_errors = vec![];
                validate_final_http_api_router_for_origin(
                    &Domain("example.com".into()),
                    public_origin,
                    &routes,
                    &HashMap::from([(name.clone(), candidate)]),
                    &mut origin_errors,
                );
                assert_eq!(
                    origin_errors.is_empty(),
                    accepted,
                    "callback={callback_url}, public_origin={public_origin}: {origin_errors:?}"
                );
            };
            assert_origin(
                "https://example.com/auth/callback",
                "https://example.com:443",
                true,
            );
            assert_origin(
                "http://localhost/auth/callback",
                "http://localhost:80",
                true,
            );
            assert_origin(
                "https://example.com/auth/callback",
                "http://example.com",
                false,
            );
            assert_origin(
                "https://example.com/auth/callback",
                "https://example.com:8443",
                false,
            );
        }

        let mut wrong_origin = scheme;
        wrong_origin.redirect_url =
            openidconnect::RedirectUrl::new("https://other.example/auth/callback".to_string())
                .unwrap();
        let mut origin_errors = vec![];
        validate_final_http_api_router_for_origin(
            &Domain("example.com".into()),
            "https://example.com",
            &routes,
            &HashMap::from([(name, wrong_origin)]),
            &mut origin_errors,
        );
        assert!(
            origin_errors
                .iter()
                .any(|error| format!("{error:?}").contains("callback origin")),
            "{origin_errors:?}"
        );
    }

    {
        let first_name = SecuritySchemeName("first-login".into());
        let second_name = SecuritySchemeName("second-login".into());
        let mut routes: Vec<UnboundCompiledRoute> = desert_rust::deserialize(&encoded).unwrap();
        let typed = routes
            .iter_mut()
            .find(|route| matches!(route.behaviour, RouteBehaviour::CallAgent(_)))
            .unwrap();
        typed.security = crate::model::api_definition::UnboundRouteSecurity::SecurityScheme(
            crate::model::api_definition::UnboundSecuritySchemeRouteSecurity {
                security_scheme: first_name.clone(),
            },
        );
        let typed_bytes = desert_rust::serialize_to_byte_vec(&*typed).unwrap();
        let mut second: UnboundCompiledRoute = desert_rust::deserialize(&typed_bytes).unwrap();
        second.route_id = 100;
        second.path = vec![PathSegment::Literal {
            value: "second".into(),
        }];
        second.security = crate::model::api_definition::UnboundRouteSecurity::SecurityScheme(
            crate::model::api_definition::UnboundSecuritySchemeRouteSecurity {
                security_scheme: second_name.clone(),
            },
        );
        routes.push(second);
        let mut errors = vec![];
        validate_final_http_api_router(
            &Domain("example.com".into()),
            &routes,
            &HashMap::from([
                (first_name.clone(), test_security_scheme(first_name)),
                (second_name.clone(), test_security_scheme(second_name)),
            ]),
            &mut errors,
        );
        assert!(
            errors
                .iter()
                .any(|error| format!("{error:?}").contains("Security endpoint collides")),
            "{errors:?}"
        );
    }

    {
        let name = SecuritySchemeName("pkce-login".into());
        let mut scheme = test_security_scheme(name.clone());
        scheme.login =
            golem_common::model::security_scheme::SecuritySchemeLogin::AuthorizationCodePkce(
                golem_common::model::security_scheme::AuthorizationCodePkceConfig {
                    redirect_uris: vec!["https://frontend.example/callback".into()],
                    origins: vec!["https://frontend.example".into()],
                },
            );
        let endpoint = golem_schema::http::HttpRequestTarget::parse(
            &golem_service_base::custom_api::pkce_authorization_path(&scheme.id),
        )
        .unwrap();
        let mut routes: Vec<UnboundCompiledRoute> = desert_rust::deserialize(&encoded).unwrap();
        let typed = routes
            .iter_mut()
            .find(|route| matches!(route.behaviour, RouteBehaviour::CallAgent(_)))
            .unwrap();
        typed.path = endpoint
            .segments()
            .iter()
            .map(|value| PathSegment::Literal {
                value: value.clone(),
            })
            .collect();
        typed.route_match =
            HttpMethod::Method(golem_schema::http::HttpMethod::Get(Empty {})).into();
        typed.security = crate::model::api_definition::UnboundRouteSecurity::SecurityScheme(
            crate::model::api_definition::UnboundSecuritySchemeRouteSecurity {
                security_scheme: name.clone(),
            },
        );
        let mut errors = vec![];
        validate_final_http_api_router(
            &Domain("example.com".into()),
            &routes,
            &HashMap::from([(name, scheme)]),
            &mut errors,
        );
        assert!(
            errors.iter().any(|error| {
                format!("{error:?}").contains("Typed endpoint collides with a reserved")
            }),
            "{errors:?}"
        );
    }
}

#[test]
fn http_mounts_compile_only_when_selected_for_deployment() {
    use golem_common::model::agent::{CorsOptions, HttpMountDetails};
    use golem_common::model::http_api_deployment::{
        HttpApiDeploymentId, HttpApiDeploymentRevision,
    };
    use golem_common::schema::AgentTypeKind;
    use golem_schema::http::FileMapping;

    for (kind, static_files, live_files) in [
        (AgentTypeKind::HttpRouter, false, false),
        (AgentTypeKind::HttpRouter, true, false),
        (AgentTypeKind::Regular, false, true),
        (AgentTypeKind::Regular, false, false),
    ] {
        let environment = test_environment();
        let mut agent = agent_type_with_secret_config(
            AgentTypeName("site".into()),
            vec!["key".into()],
            SchemaType::secret(SecretSpec {
                inner: Box::new(SchemaType::string()),
                category: None,
            }),
        );
        agent.kind = kind;
        if kind == AgentTypeKind::HttpRouter {
            agent.mode = AgentMode::Ephemeral;
        }
        let mapping = FileMapping::compile("/", "/index.html").unwrap();
        agent.http_mount = Some(HttpMountDetails {
            path_prefix: vec![],
            auth_details: None,
            phantom_agent: false,
            agent_id_binding: None,
            create_route: None,
            cors_options: CorsOptions {
                allowed_patterns: vec![],
            },
            webhook_suffix: vec![],
            static_bindings: if static_files {
                vec![mapping.clone()]
            } else {
                vec![]
            },
            filesystem_bindings: if live_files { vec![mapping] } else { vec![] },
            file_response_headers: vec![],
            openapi_provider_method: None,
        });
        agent.validate().unwrap();
        let name = agent.type_name.clone();
        let mut context = DeploymentContext {
            environment: environment.clone(),
            executable_revisions: BTreeMap::new(),
            components: BTreeMap::new(),
            http_api_deployments: BTreeMap::new(),
            mcp_deployments: BTreeMap::new(),
            registered_agent_types: HashMap::from([(
                name.clone(),
                InProgressDeployedRegisteredAgentType {
                    agent_type: agent,
                    implemented_by: test_implementer(),
                    webhook_domain_and_segments: None,
                },
            )]),
        };
        let mut errors = vec![];
        let mut warnings = vec![];
        assert!(
            context
                .compile_http_api_routes(
                    &BTreeMap::new(),
                    &HashMap::new(),
                    &mut errors,
                    &mut warnings,
                    &Default::default()
                )
                .is_empty()
        );
        assert!(errors.is_empty());
        let domain = Domain("example.com".into());
        context.http_api_deployments.insert(
            domain.clone(),
            HttpApiDeployment {
                tools: BTreeMap::new(),
                scheme: Default::default(),
                id: HttpApiDeploymentId::new(),
                revision: HttpApiDeploymentRevision::INITIAL,
                environment_id: environment.id,
                domain,
                hash: diff::Hash::empty(),
                agents: BTreeMap::from([(name, Default::default())]),
                webhooks_prefix: "/webhooks".into(),
                openapi_endpoint_prefix: "/".into(),
                created_at: jiff::Timestamp::now(),
            },
        );
        let routes = context.compile_http_api_routes(
            &BTreeMap::new(),
            &HashMap::new(),
            &mut errors,
            &mut warnings,
            &Default::default(),
        );
        assert!(errors.is_empty(), "{errors:?}");
        if kind == AgentTypeKind::HttpRouter || live_files {
            assert_eq!(routes.len(), 3);
            assert!(matches!(
                routes[0].route_match,
                golem_service_base::custom_api::RouteMatch::MountPrefix
            ));
            match &routes[0].behaviour {
                golem_service_base::custom_api::RouteBehaviour::Mount(router)
                    if kind == AgentTypeKind::HttpRouter =>
                {
                    assert!(router.handler.is_none());
                    assert!(matches!(router.files, MountFileSource::Router { .. }));
                    assert_eq!(router.file_bindings.len(), usize::from(static_files));
                }
                golem_service_base::custom_api::RouteBehaviour::Mount(filesystem) => {
                    assert!(matches!(filesystem.files, MountFileSource::Live { .. }));
                    assert_eq!(filesystem.file_bindings.len(), 1)
                }
                _ => panic!("expected fallback descriptor"),
            }
        } else {
            assert_eq!(routes.len(), 2);
        }
    }
}

fn agent_type_with_secret_config(
    agent_type_name: AgentTypeName,
    path: Vec<String>,
    value_type: SchemaType,
) -> AgentTypeSchema {
    AgentTypeSchema {
        type_name: agent_type_name,
        kind: golem_common::schema::AgentTypeKind::Regular,
        description: String::new(),
        source_language: String::new(),
        schema: SchemaGraph::empty(),
        constructor: AgentConstructorSchema {
            name: None,
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::parameters([]),
        },
        methods: Vec::new(),
        dependencies: Vec::new(),
        mode: AgentMode::Durable,
        serial: true,
        http_mount: None,
        snapshotting: Snapshotting::Disabled(Default::default()),
        config: vec![AgentConfigDeclarationSchema {
            source: AgentConfigSource::Secret,
            default_value: None,
            path,
            value_type,
        }],
        a2a: None,
    }
}

fn stored_agent_secret(
    path: &[String],
    secret_type: SchemaGraph,
    secret_value: Option<SchemaValue>,
) -> AgentSecret {
    AgentSecret {
        id: AgentSecretId::new(),
        owner: golem_common::model::agent_secret::AgentSecretOwner::Environment,
        destinations: vec![],
        environment_id: EnvironmentId::new(),
        path: CanonicalAgentSecretPath::from_segments(path),
        revision: AgentSecretRevision::INITIAL,
        secret_type,
        secret_value,
        oauth: None,
    }
}

fn test_tool(name: &str) -> Tool {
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
                body: None,
            }],
        },
        schema: SchemaGraph::empty(),
    }
}

#[test]
fn compile_http_tools_uses_effective_declarations_and_exact_route_selection() {
    use golem_common::model::http_api_deployment::HttpApiDeploymentToolOptions;
    use golem_common::schema::tool::{CommandHttp, ToolHttpEndpoint, ToolHttpMount};
    use golem_schema::http::{HttpMethod, HttpRouteMode, LiteralSegment, PathSegment};

    let mut definition = executable_test_tool("root", "run");
    definition.http_mount = Some(ToolHttpMount {
        path_prefix: vec![PathSegment::Literal(LiteralSegment {
            value: "tools".into(),
        })],
    });
    definition.commands.nodes[1].aliases = vec!["alias".into()];
    definition.commands.nodes[1].http = Some(CommandHttp::Endpoint(ToolHttpEndpoint {
        route_id: Some("execute".into()),
        http_method: HttpMethod::Post(Empty {}),
        path_suffix: vec![PathSegment::Literal(LiteralSegment {
            value: "execute".into(),
        })],
        query_vars: vec![],
        header_vars: vec![],
        response_headers: vec![],
        mode: Some(HttpRouteMode::Plain),
        durable_streams: None,
    }));
    let name = ToolName::try_from("declared-name").unwrap();
    let component = native_tool_component("owner", name.as_str(), definition);
    let mut context = http_context(vec![]);
    context.executable_revisions = test_executable_revisions(&[&component]);
    context
        .components
        .insert(component.component_name.clone(), component);
    let mut errors = vec![];
    let tools = context.compile_tools(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &mut errors,
        &mut vec![],
    );
    let mut chains = test_mcp_declaration_chains(&context, &tools);
    // The HTTP compiler must consume the effective declaration, not component metadata.
    let effective = &mut chains.get_mut(&name).unwrap().effective_definition;
    effective.commands.nodes[1].body.as_mut().unwrap().result =
        Some(golem_common::schema::tool::ResultSpec {
            type_: SchemaType::u32(),
            doc: Doc::default(),
            formatters: vec![],
            default_formatter: String::new(),
        });
    let Some(CommandHttp::Endpoint(endpoint)) = &mut effective.commands.nodes[1].http else {
        unreachable!()
    };
    endpoint.path_suffix = vec![PathSegment::Literal(LiteralSegment {
        value: "effective".into(),
    })];
    endpoint.response_headers = vec![golem_schema::http::FileResponseHeader {
        name: "x-tool".into(),
        value: "effective".into(),
    }];
    for (include, exclude, policy_id, expected_routes, expected_error) in [
        (None, None, None, 1, None),
        (Some(vec![]), None, Some("execute"), 0, None),
        (Some(vec!["execute"]), Some(vec!["execute"]), None, 0, None),
        (
            Some(vec!["unknown"]),
            Some(vec!["unknown"]),
            None,
            0,
            Some("unknown route ID"),
        ),
        (None, None, Some("unknown"), 1, Some("unknown route ID")),
    ] {
        errors.clear();
        context
            .http_api_deployments
            .values_mut()
            .next()
            .unwrap()
            .tools = BTreeMap::from([(
            name.clone(),
            HttpApiDeploymentToolOptions {
                include: include.map(|ids| ids.into_iter().map(String::from).collect()),
                exclude: exclude.map(|ids| ids.into_iter().map(String::from).collect()),
                routes: policy_id.map(|id| BTreeMap::from([(id.into(), Default::default())])),
                security_scheme: None,
            },
        )]);
        let routes = context.compile_http_api_routes(
            &chains,
            &HashMap::new(),
            &mut errors,
            &mut vec![],
            &Default::default(),
        );
        let calls = routes
            .iter()
            .filter_map(|route| match &route.behaviour {
                RouteBehaviour::CallTool(call) => Some((route, call)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(calls.len(), expected_routes);
        if let Some(message) = expected_error {
            assert!(
                errors
                    .iter()
                    .any(|error| format!("{error:?}").contains(message)),
                "{errors:?}"
            );
        } else {
            assert!(errors.is_empty(), "{errors:?}");
        }
        if let Some((route, call)) = calls.first() {
            assert_eq!(call.tool_name, name);
            assert_eq!(call.command_path, vec!["run"]);
            assert_eq!(
                route
                    .path
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>(),
                vec!["tools", "effective"]
            );
            let restored = golem_service_base::custom_api::RouteBehaviour::try_from(
                golem_api_grpc::proto::golem::customapi::RouteBehaviour::from(
                    RouteBehaviour::CallTool((*call).clone()),
                ),
            )
            .unwrap();
            let RouteBehaviour::CallTool(restored) = restored else {
                panic!("expected tool route")
            };
            assert_eq!(restored.command_path, call.command_path);
            assert_eq!(restored.input.graph, call.input.graph);
            assert_eq!(restored.tool_name, call.tool_name);
            assert_eq!(restored.result.unwrap().graph.root, SchemaType::u32());
            assert_eq!(
                restored.response_headers,
                vec![golem_schema::http::FileResponseHeader {
                    name: "x-tool".into(),
                    value: "effective".into()
                }]
            );
        }
    }

    *context
        .http_api_deployments
        .values_mut()
        .next()
        .unwrap()
        .tools
        .get_mut(&name)
        .unwrap() = HttpApiDeploymentToolOptions::default();
    let original = chains[&name].effective_definition.clone();
    for (method, rejected) in [
        (HttpMethod::Trace(Empty {}), true),
        (HttpMethod::Connect(Empty {}), true),
        (
            HttpMethod::Custom(golem_schema::http::CustomHttpMethod {
                value: "TRACE".into(),
            }),
            true,
        ),
        (
            HttpMethod::Custom(golem_schema::http::CustomHttpMethod {
                value: "CONNECT".into(),
            }),
            true,
        ),
        (HttpMethod::Get(Empty {}), false),
        (HttpMethod::Head(Empty {}), false),
        (HttpMethod::Delete(Empty {}), false),
        (HttpMethod::Options(Empty {}), false),
        (
            HttpMethod::Custom(golem_schema::http::CustomHttpMethod {
                value: "POST".into(),
            }),
            false,
        ),
    ] {
        let definition = &mut chains.get_mut(&name).unwrap().effective_definition;
        *definition = original.clone();
        let Some(CommandHttp::Endpoint(endpoint)) = &mut definition.commands.nodes[1].http else {
            unreachable!()
        };
        endpoint.http_method = method;
        errors.clear();
        let routes = context.compile_http_api_routes(
            &chains,
            &HashMap::new(),
            &mut errors,
            &mut vec![],
            &Default::default(),
        );
        if rejected {
            assert!(errors.iter().any(|error| matches!(error,
                DeployValidationError::HttpApiDeploymentInvalidTool { tool_name, error, .. }
                    if tool_name == &name && error.contains("execute") && error.contains("not supported by the gateway")
            )), "{errors:?}");
        } else {
            assert!(errors.is_empty(), "{errors:?}");
        }
        assert_eq!(
            routes
                .iter()
                .filter(|route| matches!(route.behaviour, RouteBehaviour::CallTool(_)))
                .count(),
            usize::from(!rejected)
        );
    }
    for unsupported in [
        "path",
        "query",
        "header",
        "stdin",
        "stdout",
        "mode",
        "stderr-default",
        "implicit-query",
        "GET",
        "HEAD",
        "DELETE",
        "typed-stream",
        "input-stream",
        "error-stream",
    ] {
        let definition = &mut chains.get_mut(&name).unwrap().effective_definition;
        *definition = original.clone();
        let Some(CommandHttp::Endpoint(endpoint)) = &mut definition.commands.nodes[1].http else {
            unreachable!()
        };
        let stream = golem_common::schema::tool::StreamSpec {
            doc: Doc::default(),
            mime: vec![],
            required: false,
        };
        match unsupported {
            "path" => {
                definition
                    .http_mount
                    .as_mut()
                    .unwrap()
                    .path_prefix
                    .push(PathSegment::PathVariable(
                        golem_schema::http::PathVariable {
                            variable_name: "key".into(),
                        },
                    ))
            }
            "query" => endpoint.query_vars.push(golem_schema::http::QueryVariable {
                query_param_name: "q".into(),
                variable_name: "key".into(),
            }),
            "header" => endpoint
                .header_vars
                .push(golem_schema::http::HeaderVariable {
                    header_name: "x-key".into(),
                    variable_name: "key".into(),
                }),
            "mode" => endpoint.mode = Some(HttpRouteMode::DurableStreams),
            "stdin" => definition.commands.nodes[1].body.as_mut().unwrap().stdin = Some(stream),
            "stdout" => definition.commands.nodes[1].body.as_mut().unwrap().stdout = Some(stream),
            "stderr-default" => {
                endpoint.mode = None;
                definition.commands.nodes[1].body.as_mut().unwrap().stderr = Some(stream);
            }
            "implicit-query" | "GET" | "HEAD" | "DELETE" => {
                endpoint.http_method = if unsupported == "implicit-query" {
                    HttpMethod::Get(Empty {})
                } else {
                    HttpMethod::Custom(golem_schema::http::CustomHttpMethod {
                        value: unsupported.into(),
                    })
                };
                definition.commands.nodes[1]
                    .body
                    .as_mut()
                    .unwrap()
                    .positionals
                    .fixed
                    .push(golem_common::schema::tool::Positional {
                        name: "originalName".into(),
                        doc: Doc::default(),
                        value_name: None,
                        type_: SchemaType::u32(),
                        default: None,
                        required: true,
                        accepts_stdio: false,
                    });
            }
            "typed-stream" => {
                definition.commands.nodes[1]
                    .body
                    .as_mut()
                    .unwrap()
                    .result
                    .as_mut()
                    .unwrap()
                    .type_ = SchemaType::stream(Some(SchemaType::u8()))
            }
            "input-stream" => definition.commands.nodes[1]
                .body
                .as_mut()
                .unwrap()
                .positionals
                .fixed
                .push(golem_common::schema::tool::Positional {
                    name: "events".into(),
                    doc: Doc::default(),
                    value_name: None,
                    type_: SchemaType::stream(Some(SchemaType::u8())),
                    default: None,
                    required: true,
                    accepts_stdio: false,
                }),
            "error-stream" => definition.commands.nodes[1]
                .body
                .as_mut()
                .unwrap()
                .errors
                .push(golem_common::schema::tool::ErrorCase {
                    name: "failed".into(),
                    doc: Doc::default(),
                    kind: golem_common::schema::tool::ErrorKind::RuntimeError,
                    exit_code: 1,
                    payload: Some(SchemaType::stream(Some(SchemaType::u8()))),
                }),
            _ => unreachable!(),
        }
        context
            .http_api_deployments
            .values_mut()
            .next()
            .unwrap()
            .tools
            .get_mut(&name)
            .unwrap()
            .routes = None;
        errors.clear();
        context.compile_http_api_routes(
            &chains,
            &HashMap::new(),
            &mut errors,
            &mut vec![],
            &Default::default(),
        );
        assert!(errors.iter().any(|error| matches!(error, DeployValidationError::HttpApiDeploymentInvalidTool { tool_name, error, .. } if tool_name == &name && error.contains("execute") && error.contains("not yet supported"))), "{unsupported}: {errors:?}");
    }

    chains.get_mut(&name).unwrap().effective_definition = original;
    chains
        .get_mut(&name)
        .unwrap()
        .effective_definition
        .commands
        .nodes[1]
        .body
        .as_mut()
        .unwrap()
        .stderr = Some(golem_common::schema::tool::StreamSpec {
        doc: Doc::default(),
        mime: vec![],
        required: false,
    });
    errors.clear();
    let routes = context.compile_http_api_routes(
        &chains,
        &HashMap::new(),
        &mut errors,
        &mut vec![],
        &Default::default(),
    );
    assert!(errors.is_empty(), "explicit Plain stderr: {errors:?}");
    assert!(
        routes
            .iter()
            .any(|route| matches!(&route.behaviour, RouteBehaviour::CallTool(call) if call.stderr))
    );
    let second_name = ToolName::try_from("second-declaration").unwrap();
    chains.insert(second_name.clone(), chains[&name].clone());
    let deployment = context.http_api_deployments.values_mut().next().unwrap();
    deployment
        .tools
        .insert(second_name.clone(), Default::default());
    errors.clear();
    context.compile_http_api_routes(
        &chains,
        &HashMap::new(),
        &mut errors,
        &mut vec![],
        &Default::default(),
    );
    assert!(
        !errors.is_empty(),
        "two tools cannot publish the same method and path"
    );
    let Some(CommandHttp::Endpoint(endpoint)) = &mut chains
        .get_mut(&second_name)
        .unwrap()
        .effective_definition
        .commands
        .nodes[1]
        .http
    else {
        unreachable!()
    };
    endpoint.path_suffix = vec![PathSegment::Literal(LiteralSegment {
        value: "other".into(),
    })];
    errors.clear();
    let routes = context.compile_http_api_routes(
        &chains,
        &HashMap::new(),
        &mut errors,
        &mut vec![],
        &Default::default(),
    );
    assert!(errors.is_empty(), "{errors:?}");
    let names = routes
        .iter()
        .filter_map(|route| match &route.behaviour {
            RouteBehaviour::CallTool(call) => Some(call.tool_name.clone()),
            _ => None,
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(names, BTreeSet::from([name.clone(), second_name.clone()]));
    assert!(
        !routes
            .iter()
            .any(|route| matches!(route.behaviour, RouteBehaviour::Mount(_)))
    );

    chains.remove(&second_name);
    errors.clear();
    let routes = context.compile_http_api_routes(
        &chains,
        &HashMap::new(),
        &mut errors,
        &mut vec![],
        &Default::default(),
    );
    assert!(
        matches!(errors.as_slice(), [DeployValidationError::HttpApiDeploymentInvalidTool { tool_name, .. }] if tool_name == &second_name),
        "{errors:?}"
    );
    let names = routes
        .iter()
        .filter_map(|route| match &route.behaviour {
            RouteBehaviour::CallTool(call) => Some(call.tool_name.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(names, vec![name.clone()]);

    let definition = &mut chains.get_mut(&name).unwrap().effective_definition;
    let mut close = definition.commands.nodes[1].clone();
    close.name = "close".into();
    close.aliases.clear();
    let Some(CommandHttp::Endpoint(endpoint)) = &mut close.http else {
        unreachable!()
    };
    endpoint.route_id = Some("close".into());
    endpoint.path_suffix = vec![PathSegment::Literal(LiteralSegment {
        value: "close".into(),
    })];
    definition.commands.nodes.push(close);
    definition.commands.nodes[0]
        .subcommands
        .push(CommandIndex(2));
    let scheme_name = SecuritySchemeName("login".into());
    let deployment = context.http_api_deployments.values_mut().next().unwrap();
    deployment.tools.remove(&second_name);
    deployment.tools.get_mut(&name).unwrap().security_scheme = Some(scheme_name.clone());
    let schemes = HashMap::from([(
        scheme_name.clone(),
        test_security_scheme(scheme_name.clone()),
    )]);
    errors.clear();
    let routes = context.compile_http_api_routes(
        &chains,
        &schemes,
        &mut errors,
        &mut vec![],
        &Default::default(),
    );
    assert!(errors.is_empty(), "{errors:?}");
    let calls = routes
        .iter()
        .filter(|route| matches!(route.behaviour, RouteBehaviour::CallTool(_)))
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|route| matches!(
        &route.security,
        crate::model::api_definition::UnboundRouteSecurity::SecurityScheme(scheme)
            if scheme.security_scheme == scheme_name
    )));

    let mut agent = selector_test_agent("/tools/effective");
    agent.mode = AgentMode::Ephemeral;
    let mount = agent.http_mount.as_mut().unwrap();
    mount.agent_id_binding = None;
    mount.phantom_agent = true;
    agent.methods[0].http_endpoint[0].http_method =
        golem_common::model::agent::HttpMethod::Method(HttpMethod::Post(Empty {}));
    let agent_context = http_context(vec![agent]);
    context.registered_agent_types = agent_context.registered_agent_types;
    context
        .http_api_deployments
        .values_mut()
        .next()
        .unwrap()
        .agents = agent_context
        .http_api_deployments
        .into_values()
        .next()
        .unwrap()
        .agents;
    errors.clear();
    context.compile_http_api_routes(
        &chains,
        &schemes,
        &mut errors,
        &mut vec![],
        &Default::default(),
    );
    assert!(
        errors
            .iter()
            .any(|error| matches!(error, DeployValidationError::RouteIsAmbiguous { .. })),
        "tool and agent routes must share conflict checks: {errors:?}"
    );
}

fn executable_test_tool(root: &str, command: &str) -> Tool {
    let node = |name: &str, subcommands, body| CommandNode {
        name: name.to_string(),
        aliases: Vec::new(),
        doc: Doc::default(),
        http: None,
        globals: Globals::default(),
        subcommands,
        body,
    };
    let body = CommandBody {
        prompt_hint: None,
        positionals: Positionals::default(),
        options: Vec::new(),
        flags: Vec::new(),
        constraints: Vec::new(),
        stdin: None,
        stdout: None,
        stderr: None,
        result: None,
        errors: Vec::new(),
        annotations: None,
    };
    Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree {
            nodes: vec![
                node(root, vec![CommandIndex(1)], None),
                node(command, Vec::new(), Some(body)),
            ],
        },
        schema: SchemaGraph::empty(),
    }
}

fn native_tool_component(name: &str, tool_name: &str, definition: Tool) -> Component {
    test_tool_component(
        name,
        BTreeMap::from([(
            ToolName::try_from(tool_name).unwrap(),
            ToolDeploymentMetadata {
                definition,
                configuration: test_tool_configuration(ToolBindingInput::default()),
                components: BTreeSet::from([ComponentName(name.to_string())]),
                agents: BTreeSet::new(),
            },
        )]),
    )
}

fn mcp_deployment(
    environment_id: EnvironmentId,
    domain: &str,
    agents: BTreeMap<AgentTypeName, McpDeploymentAgentOptions>,
    tools: BTreeMap<ToolName, McpDeploymentToolOptions>,
) -> McpDeployment {
    McpDeployment {
        id: McpDeploymentId::new(),
        revision: McpDeploymentRevision::INITIAL,
        environment_id,
        domain: Domain(domain.to_string()),
        hash: diff::Hash::empty(),
        agents,
        tools,
        created_at: jiff::Timestamp::now(),
    }
}

fn test_executable_revisions(
    components: &[&Component],
) -> BTreeMap<ComponentId, ComponentRevision> {
    components
        .iter()
        .map(|component| (component.id, component.revision))
        .collect()
}

fn test_mcp_declaration_chains(
    context: &DeploymentContext,
    tools: &CompiledTools,
) -> BTreeMap<ToolName, golem_common::model::tool_middleware::CompiledToolDeclarationMiddlewareChain>
{
    let compiled = golem_common::model::tool_middleware::compile::compile_tool_middleware_chains(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &tools.registered_tools,
        &tools.agent_tool_bindings,
        &[],
        &[],
        &BTreeMap::new(),
        &BTreeMap::new(),
        &context
            .components
            .values()
            .map(|component| (component.id, component.component_name.clone()))
            .collect(),
        &BTreeMap::new(),
        context.environment.tool_compatibility_mode,
    );
    assert!(compiled.errors.is_empty(), "{:?}", compiled.errors);
    assert_eq!(
        compiled.declaration_chains.len(),
        tools.registered_tools.len()
    );
    compiled.declaration_chains
}

fn test_tool_component(name: &str, tools: BTreeMap<ToolName, ToolDeploymentMetadata>) -> Component {
    Component {
        id: ComponentId::new(),
        revision: ComponentRevision::INITIAL,
        environment_id: EnvironmentId::new(),
        component_name: ComponentName(name.to_string()),
        hash: diff::Hash::empty(),
        application_id: ApplicationId::new(),
        account_id: AccountId::new(),
        account_email: AccountEmail::new("owner@example.com"),
        application_name: ApplicationName::try_from("app").unwrap(),
        environment_name: EnvironmentName::try_from("dev").unwrap(),
        component_size: 0,
        metadata: ComponentMetadata::from_parts_with_tools(
            KnownExports {
                tool_guest_interface: Some("golem:tool/guest@0.1.0".to_string()),
                ..KnownExports::default()
            },
            Vec::new(),
            Vec::new(),
            BTreeMap::new(),
            tools,
        ),
        created_at: jiff::Timestamp::now(),
        wasm_hash: diff::Hash::empty(),
        package_metadata: None,
        object_store_key: String::new(),
    }
}

fn test_remote_tool(
    name: &str,
    binding: ToolBindingInput,
    agents: BTreeSet<AgentTypeName>,
) -> (RemoteToolDeployment, Option<ResolvedGrantedToolRelease>) {
    let name = ToolName::try_from(name).unwrap();
    let owner_account_id = AccountId::new();
    let owner_email = AccountEmail::new("publisher@example.com");
    let release_id = ToolReleaseId::new();
    let definition = test_tool(name.as_str());
    let release = ToolRelease {
        id: release_id,
        owner_account_id,
        name: name.clone(),
        version: definition.version.clone(),
        source: ToolSource::Component {
            component_id: ComponentId::new(),
            component_revision: ComponentRevision::INITIAL,
            component_name: ComponentName("publisher-tools".to_string()),
        },
        definition: definition.clone(),
        metadata_version: TOOL_METADATA_WIT_VERSION.to_string(),
        metadata_digest: golem_common::model::tool_release::tool_metadata_digest(
            TOOL_METADATA_WIT_VERSION,
            &definition,
        )
        .unwrap(),
        immutable: true,
        lifecycle: ToolReleaseLifecycle::Published,
        origin: ToolReleaseOrigin::Ordinary,
        system_availability: None,
        created_at: jiff::Timestamp::now(),
        created_by: owner_account_id,
        state_changed_at: jiff::Timestamp::now(),
        state_changed_by: owner_account_id,
    };
    (
        RemoteToolDeployment {
            name,
            release: ToolReleaseReference::ById(ToolReleaseById { release_id }),
            configuration: ToolDeclarationConfig {
                tools: Default::default(),
                provision: ToolProvisionConfig {
                    config: NormalizedJsonValue::new(json!({ "consumer": true })),
                    ..ToolProvisionConfig::default()
                },
                ..test_tool_configuration(binding)
            },
            components: BTreeSet::new(),
            agents,
        },
        Some(ResolvedGrantedToolRelease {
            release,
            owner: AccountSummary {
                id: owner_account_id,
                name: "Publisher".to_string(),
                email: owner_email,
            },
        }),
    )
}

fn test_tool_configuration(binding: ToolBindingInput) -> ToolDeclarationConfig {
    ToolDeclarationConfig {
        tools: Default::default(),
        provision: ToolProvisionConfig::default(),
        binding,
        initial_permissions: Default::default(),
    }
}

fn invalid_declaration_binding() -> ToolBindingInput {
    ToolBindingInput {
        version: Some("2.0.0".to_string()),
        account: Some(AccountEmail::new("other@example.com")),
        parameters: NormalizedJsonValue::new(json!(["not", "an", "object"])),
        ..ToolBindingInput::default()
    }
}

fn assert_declaration_binding_errors(errors: &[DeployValidationError]) {
    assert_eq!(errors.len(), 3);
    assert!(errors.iter().any(|error| matches!(
        error,
        DeployValidationError::ToolBindingVersionMismatch {
            agent_type: None,
            ..
        }
    )));
    assert!(errors.iter().any(|error| matches!(
        error,
        DeployValidationError::ToolBindingAccountMismatch {
            agent_type: None,
            ..
        }
    )));
    assert!(errors.iter().any(|error| matches!(
        error,
        DeployValidationError::ToolBindingParametersMustBeObject {
            agent_type: None,
            ..
        }
    )));
}

fn test_registered_agent_type(
    agent_type_name: &str,
) -> (AgentTypeName, InProgressDeployedRegisteredAgentType) {
    let agent_type_name = AgentTypeName(agent_type_name.to_string());
    let agent_type = agent_type_with_secret_config(
        agent_type_name.clone(),
        vec!["apiKey".to_string()],
        SchemaType::secret(SecretSpec {
            inner: Box::new(SchemaType::string()),
            category: None,
        }),
    );
    (
        agent_type_name,
        InProgressDeployedRegisteredAgentType {
            agent_type,
            implemented_by: test_implementer(),
            webhook_domain_and_segments: None,
        },
    )
}

fn compile_test_mcp() -> (CompiledMcp, Vec<RegisteredAgentTypeSchema>) {
    let environment = test_environment();
    let domain = Domain("mcp.example.com".to_string());
    let (agent_a_name, agent_a) = test_registered_agent_type("AgentA");
    let (agent_b_name, agent_b) = test_registered_agent_type("AgentB");
    let (agent_c_name, agent_c) = test_registered_agent_type("AgentC");
    let expected = vec![
        RegisteredAgentTypeSchema {
            agent_type: agent_a.agent_type.clone(),
            implemented_by: agent_a.implemented_by.clone(),
        },
        RegisteredAgentTypeSchema {
            agent_type: agent_b.agent_type.clone(),
            implemented_by: agent_b.implemented_by.clone(),
        },
    ];
    let mcp_deployment = McpDeployment {
        id: McpDeploymentId::new(),
        revision: McpDeploymentRevision::INITIAL,
        environment_id: environment.id,
        domain: domain.clone(),
        hash: diff::Hash::empty(),
        agents: BTreeMap::from([
            (agent_b_name.clone(), McpDeploymentAgentOptions::default()),
            (agent_a_name.clone(), McpDeploymentAgentOptions::default()),
        ]),
        tools: BTreeMap::new(),
        created_at: jiff::Timestamp::now(),
    };
    let context = DeploymentContext {
        environment,
        executable_revisions: BTreeMap::new(),
        components: BTreeMap::new(),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::from([(domain, mcp_deployment)]),
        registered_agent_types: HashMap::from([
            (agent_a_name, agent_a),
            (agent_b_name, agent_b),
            (agent_c_name, agent_c),
        ]),
    };
    let mut errors = Vec::new();
    let mut compiled = context.compile_mcp_deployments(
        AccountId::new(),
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &HashMap::new(),
        &CompiledTools {
            registered_tools: Vec::new(),
            agent_tool_bindings: Vec::new(),
        },
        &BTreeMap::new(),
        &mut errors,
    );

    assert!(errors.is_empty());
    assert_eq!(compiled.len(), 1);

    (compiled.pop().unwrap(), expected)
}

#[test]
fn compile_mcp_rejects_a_domain_that_also_has_an_http_api_deployment() {
    let environment = test_environment();
    let shared = Domain("shared.example.com".to_string());
    let mcp_only = Domain("mcp.example.com".to_string());
    let (agent_name, agent) = test_registered_agent_type("AgentA");
    let agents = BTreeMap::from([(agent_name.clone(), McpDeploymentAgentOptions::default())]);
    let context = DeploymentContext {
        http_api_deployments: BTreeMap::from([(
            shared.clone(),
            HttpApiDeployment {
                tools: BTreeMap::new(),
                scheme: Default::default(),
                id: golem_common::model::http_api_deployment::HttpApiDeploymentId::new(),
                revision:
                    golem_common::model::http_api_deployment::HttpApiDeploymentRevision::INITIAL,
                environment_id: environment.id,
                domain: shared.clone(),
                hash: diff::Hash::empty(),
                agents: BTreeMap::new(),
                webhooks_prefix: "/webhooks".into(),
                openapi_endpoint_prefix: "/".into(),
                created_at: jiff::Timestamp::now(),
            },
        )]),
        mcp_deployments: BTreeMap::from([
            (
                shared.clone(),
                mcp_deployment(environment.id, &shared.0, agents.clone(), BTreeMap::new()),
            ),
            (
                mcp_only.clone(),
                mcp_deployment(environment.id, &mcp_only.0, agents, BTreeMap::new()),
            ),
        ]),
        environment,
        executable_revisions: BTreeMap::new(),
        components: BTreeMap::new(),
        registered_agent_types: HashMap::from([(agent_name, agent)]),
    };
    let mut errors = Vec::new();
    let compiled = context.compile_mcp_deployments(
        AccountId::new(),
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &HashMap::new(),
        &CompiledTools {
            registered_tools: Vec::new(),
            agent_tool_bindings: Vec::new(),
        },
        &BTreeMap::new(),
        &mut errors,
    );

    assert_eq!(
        errors,
        vec![DeployValidationError::DomainHasHttpApiAndMcpDeployments { domain: shared }]
    );
    assert_eq!(
        compiled
            .iter()
            .map(|compiled| compiled.domain.clone())
            .collect::<Vec<_>>(),
        vec![mcp_only]
    );
}

#[test]
fn compile_mcp_deployments_includes_selected_registered_agent_types() {
    let (compiled, expected) = compile_test_mcp();

    assert_eq!(compiled.registered_agent_types, expected);
}

#[test]
fn compiled_mcp_blob_round_trip_preserves_registered_agent_types() {
    let (compiled, expected) = compile_test_mcp();
    let record = DeploymentCompiledMcpRecord::from_model(compiled);
    let serialized = record.mcp_data.serialize().unwrap().clone();
    let mcp_data: Blob<CompiledMcpData> = Blob::deserialze(serialized).unwrap();
    let restored = CompiledMcp::try_from(DeploymentCompiledMcpRecord {
        account_id: record.account_id,
        account_email: record.account_email,
        environment_id: record.environment_id,
        deployment_revision_id: record.deployment_revision_id,
        domain: record.domain,
        mcp_data,
    })
    .unwrap();

    assert_eq!(restored.registered_agent_types, expected);
}

#[test]
fn routers_do_not_contribute_mcp_capabilities_or_security_schemes() {
    let environment = test_environment();
    let router = router_agent("router", "/");
    let router_name = router.type_name.clone();
    let router = InProgressDeployedRegisteredAgentType {
        agent_type: router,
        implemented_by: test_implementer(),
        webhook_domain_and_segments: None,
    };
    let component = native_tool_component("owner", "tool", executable_test_tool("tool", "run"));
    let router_scheme = SecuritySchemeName("router-scheme".to_string());
    let tool_scheme = SecuritySchemeName("tool-scheme".to_string());
    let router_options = McpDeploymentAgentOptions {
        security_scheme: Some(router_scheme.clone()),
    };
    let router_only = mcp_deployment(
        environment.id,
        "router-only.example.com",
        BTreeMap::from([(router_name.clone(), router_options.clone())]),
        BTreeMap::new(),
    );
    let mixed = mcp_deployment(
        environment.id,
        "mixed.example.com",
        BTreeMap::from([(router_name.clone(), router_options)]),
        BTreeMap::from([(
            ToolName::try_from("tool").unwrap(),
            McpDeploymentToolOptions {
                security_scheme: Some(tool_scheme.clone()),
                include: None,
                exclude: None,
            },
        )]),
    );
    let context = DeploymentContext {
        environment,
        executable_revisions: test_executable_revisions(&[&component]),
        components: BTreeMap::from([(component.component_name.clone(), component)]),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::from([
            (router_only.domain.clone(), router_only),
            (mixed.domain.clone(), mixed),
        ]),
        registered_agent_types: HashMap::from([(router_name, router)]),
    };
    let mut errors = Vec::new();
    let tools = context.compile_tools(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &mut errors,
        &mut Vec::new(),
    );
    let compiled = context.compile_mcp_deployments(
        AccountId::new(),
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &HashMap::from([
            (router_scheme.clone(), test_security_scheme(router_scheme)),
            (
                tool_scheme.clone(),
                test_security_scheme(tool_scheme.clone()),
            ),
        ]),
        &tools,
        &test_mcp_declaration_chains(&context, &tools),
        &mut errors,
    );

    assert_eq!(compiled.len(), 1);
    assert_eq!(compiled[0].domain.0, "mixed.example.com");
    assert!(compiled[0].registered_agent_types.is_empty());
    assert_eq!(compiled[0].tools.len(), 1);
    assert_eq!(compiled[0].security_scheme_name, Some(tool_scheme));
    assert!(
        errors.iter().any(|error| matches!(
            error,
            DeployValidationError::McpDeploymentEmpty { mcp_deployment_domain }
                if mcp_deployment_domain.0 == "router-only.example.com"
        )),
        "{errors:?}"
    );
    assert!(!errors.iter().any(|error| matches!(
        error,
        DeployValidationError::McpDeploymentConflictingSecuritySchemes { .. }
    )));
}

#[test]
fn compile_mcp_mixes_agents_and_native_tools_and_persists_pinned_definition() {
    let environment = test_environment();
    let (agent_name, agent) = test_registered_agent_type("AgentA");
    let expected_agent = RegisteredAgentTypeSchema {
        agent_type: agent.agent_type.clone(),
        implemented_by: agent.implemented_by.clone(),
    };
    let definition = executable_test_tool("foo", "bar");
    let component = test_tool_component(
        "owner",
        BTreeMap::from([(
            ToolName::try_from("renamed").unwrap(),
            ToolDeploymentMetadata {
                definition: definition.clone(),
                configuration: test_tool_configuration(ToolBindingInput::default()),
                components: BTreeSet::new(),
                agents: BTreeSet::new(),
            },
        )]),
    );
    let deployment = mcp_deployment(
        environment.id,
        "mixed.example.com",
        BTreeMap::from([(agent_name.clone(), McpDeploymentAgentOptions::default())]),
        BTreeMap::from([(
            ToolName::try_from("renamed").unwrap(),
            McpDeploymentToolOptions {
                security_scheme: None,
                include: None,
                exclude: None,
            },
        )]),
    );
    let mut context = DeploymentContext {
        environment,
        executable_revisions: test_executable_revisions(&[&component]),
        components: BTreeMap::from([(component.component_name.clone(), component.clone())]),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::from([(deployment.domain.clone(), deployment)]),
        registered_agent_types: HashMap::from([(agent_name, agent)]),
    };
    let mut errors = Vec::new();
    let tools = context.compile_tools(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &mut errors,
        &mut Vec::new(),
    );
    assert!(tools.agent_tool_bindings.is_empty());
    let chains = test_mcp_declaration_chains(&context, &tools);
    let compiled = context.compile_mcp_deployments(
        AccountId::new(),
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &HashMap::new(),
        &tools,
        &chains,
        &mut errors,
    );

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(compiled.len(), 1);
    assert_eq!(compiled[0].registered_agent_types.len(), 1);
    assert_eq!(compiled[0].tools.len(), 1);
    assert_eq!(compiled[0].tools[0].mcp_name, "renamed_bar");
    assert_eq!(compiled[0].tools[0].tool_name.as_str(), "renamed");
    assert_eq!(compiled[0].tools[0].definition, definition);

    let record = DeploymentCompiledMcpRecord::from_model(compiled.into_iter().next().unwrap());
    let bytes = record.mcp_data.serialize().unwrap().clone();
    let restored = CompiledMcp::try_from(DeploymentCompiledMcpRecord {
        mcp_data: Blob::deserialze(bytes).unwrap(),
        ..record
    })
    .unwrap();
    assert_eq!(restored.registered_agent_types, vec![expected_agent]);
    assert_eq!(restored.tools.len(), 1);
    assert_eq!(restored.tools[0].mcp_name, "renamed_bar");
    assert_eq!(restored.tools[0].tool_name.as_str(), "renamed");
    assert_eq!(restored.tools[0].definition, definition);

    let presented = executable_test_tool("foo", "wrapped");
    let chain = golem_common::model::tool_middleware::CompiledToolDeclarationMiddlewareChain {
        deployment_revision: golem_common::model::deployment::DeploymentRevision::INITIAL,
        tool_name: ToolName::try_from("renamed").unwrap(),
        effective_definition: presented.clone(),
        occurrences: Vec::new(),
    };
    let other_declaration =
        golem_common::model::tool_middleware::CompiledToolDeclarationMiddlewareChain {
            tool_name: ToolName::try_from("foo").unwrap(),
            effective_definition: executable_test_tool("foo", "wrong-declaration"),
            ..chain.clone()
        };
    let compiled = context.compile_mcp_deployments(
        AccountId::new(),
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &HashMap::new(),
        &tools,
        &BTreeMap::from([
            (other_declaration.tool_name.clone(), other_declaration),
            (chain.tool_name.clone(), chain),
        ]),
        &mut errors,
    );
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(compiled[0].tools[0].mcp_name, "renamed_wrapped");
    assert_eq!(compiled[0].tools[0].definition, presented);

    let mut missing_chain_errors = Vec::new();
    let compiled = context.compile_mcp_deployments(
        AccountId::new(),
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &HashMap::new(),
        &tools,
        &BTreeMap::new(),
        &mut missing_chain_errors,
    );
    assert!(compiled[0].tools.is_empty());
    assert!(
        missing_chain_errors.iter().any(|error| matches!(error,
            DeployValidationError::McpDeploymentInvalidTool { tool_name, .. }
                if tool_name.as_str() == "renamed"
        )),
        "{missing_chain_errors:?}"
    );

    let deployment = context.mcp_deployments.values_mut().next().unwrap();
    let options = deployment
        .tools
        .remove(&ToolName::try_from("renamed").unwrap())
        .unwrap();
    deployment
        .tools
        .insert(ToolName::try_from("foo").unwrap(), options);
    let compiled = context.compile_mcp_deployments(
        AccountId::new(),
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &HashMap::new(),
        &tools,
        &chains,
        &mut errors,
    );
    assert!(compiled[0].tools.is_empty());
    assert!(
        errors.iter().any(|error| matches!(error,
            DeployValidationError::McpDeploymentInvalidTool { tool_name, error, .. }
                if tool_name.as_str() == "foo" && error.contains("declaration is missing")
        )),
        "{errors:?}"
    );
}

#[test]
fn compile_mcp_rejects_empty_missing_declaration_and_include_exclude_but_exports_unbound() {
    let environment = test_environment();
    let definition = executable_test_tool("foo", "bar");
    let unbound = test_tool_component(
        "unbound",
        BTreeMap::from([(
            ToolName::try_from("foo").unwrap(),
            ToolDeploymentMetadata {
                definition,
                configuration: test_tool_configuration(ToolBindingInput::default()),
                components: BTreeSet::new(),
                agents: BTreeSet::new(),
            },
        )]),
    );
    let options = |both: bool| McpDeploymentToolOptions {
        security_scheme: None,
        include: both.then(|| vec!["bar".to_string()]),
        exclude: both.then(|| vec!["bar".to_string()]),
    };
    let deployments = [
        mcp_deployment(
            environment.id,
            "empty.example.com",
            BTreeMap::new(),
            BTreeMap::new(),
        ),
        mcp_deployment(
            environment.id,
            "missing.example.com",
            BTreeMap::new(),
            BTreeMap::from([(ToolName::try_from("missing").unwrap(), options(false))]),
        ),
        mcp_deployment(
            environment.id,
            "unbound.example.com",
            BTreeMap::new(),
            BTreeMap::from([(ToolName::try_from("foo").unwrap(), options(false))]),
        ),
        mcp_deployment(
            environment.id,
            "filters.example.com",
            BTreeMap::new(),
            BTreeMap::from([(ToolName::try_from("foo").unwrap(), options(true))]),
        ),
    ];
    let context = DeploymentContext {
        environment,
        executable_revisions: test_executable_revisions(&[&unbound]),
        components: BTreeMap::from([(unbound.component_name.clone(), unbound)]),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: deployments
            .into_iter()
            .map(|d| (d.domain.clone(), d))
            .collect(),
        registered_agent_types: HashMap::new(),
    };
    let mut errors = Vec::new();
    let tools = context.compile_tools(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &mut errors,
        &mut Vec::new(),
    );
    assert!(tools.agent_tool_bindings.is_empty());
    assert!(errors.is_empty(), "{errors:?}");
    let compiled = context.compile_mcp_deployments(
        AccountId::new(),
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &HashMap::new(),
        &tools,
        &test_mcp_declaration_chains(&context, &tools),
        &mut errors,
    );

    assert!(
        errors
            .iter()
            .any(|e| matches!(e, DeployValidationError::McpDeploymentEmpty { .. }))
    );
    assert_eq!(compiled.len(), 1);
    assert_eq!(
        compiled[0].domain,
        Domain("unbound.example.com".to_string())
    );
    assert_eq!(compiled[0].tools.len(), 1);
    assert_eq!(compiled[0].tools[0].mcp_name, "foo_bar");
    for message in ["declaration is missing", "mutually exclusive"] {
        assert!(errors.iter().any(|e| matches!(e, DeployValidationError::McpDeploymentInvalidTool { error, .. } if error.contains(message))), "missing {message}: {errors:?}");
    }
}

#[test]
fn compile_mcp_rejects_cross_tool_normalized_name_collision_and_auth_conflict() {
    let environment = test_environment();
    let first = native_tool_component("first", "foo-bar", executable_test_tool("foo-bar", "baz"));
    let second = native_tool_component("second", "foo", executable_test_tool("foo", "bar-baz"));
    let scheme_a = SecuritySchemeName("scheme-a".to_string());
    let scheme_b = SecuritySchemeName("scheme-b".to_string());
    let tool_options = |security_scheme| McpDeploymentToolOptions {
        security_scheme,
        include: None,
        exclude: None,
    };
    let deployment = mcp_deployment(
        environment.id,
        "collision.example.com",
        BTreeMap::new(),
        BTreeMap::from([
            (
                ToolName::try_from("foo-bar").unwrap(),
                tool_options(Some(scheme_a)),
            ),
            (
                ToolName::try_from("foo").unwrap(),
                tool_options(Some(scheme_b)),
            ),
        ]),
    );
    let context = DeploymentContext {
        environment,
        executable_revisions: test_executable_revisions(&[&first, &second]),
        components: BTreeMap::from([
            (first.component_name.clone(), first),
            (second.component_name.clone(), second),
        ]),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::from([(deployment.domain.clone(), deployment)]),
        registered_agent_types: HashMap::new(),
    };
    let mut errors = Vec::new();
    let tools = context.compile_tools(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &mut errors,
        &mut Vec::new(),
    );
    context.compile_mcp_deployments(
        AccountId::new(),
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &HashMap::new(),
        &tools,
        &test_mcp_declaration_chains(&context, &tools),
        &mut errors,
    );

    assert!(errors.iter().any(|e| matches!(e, DeployValidationError::McpDeploymentToolNameCollision { name, first, second, .. } if name == "foo_bar_baz" && first == "tool command `foo bar-baz`" && second == "tool command `foo-bar baz`")), "{errors:?}");
    assert!(
        errors.iter().any(|e| matches!(
            e,
            DeployValidationError::McpDeploymentConflictingSecuritySchemes { .. }
        )),
        "{errors:?}"
    );
}

#[test]
fn compile_mcp_names_the_alias_in_a_cross_tool_name_collision() {
    let environment = test_environment();
    let mut aliased = executable_test_tool("foo", "run");
    aliased.commands.nodes[1].aliases = vec!["bar-baz".to_string()];
    let first = native_tool_component("first", "foo", aliased);
    let second = native_tool_component("second", "foo-bar", executable_test_tool("foo-bar", "baz"));
    let tool_options = || McpDeploymentToolOptions {
        security_scheme: None,
        include: None,
        exclude: None,
    };
    let deployment = mcp_deployment(
        environment.id,
        "alias-collision.example.com",
        BTreeMap::new(),
        BTreeMap::from([
            (ToolName::try_from("foo").unwrap(), tool_options()),
            (ToolName::try_from("foo-bar").unwrap(), tool_options()),
        ]),
    );
    let context = DeploymentContext {
        environment,
        executable_revisions: test_executable_revisions(&[&first, &second]),
        components: BTreeMap::from([
            (first.component_name.clone(), first),
            (second.component_name.clone(), second),
        ]),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::from([(deployment.domain.clone(), deployment)]),
        registered_agent_types: HashMap::new(),
    };
    let mut errors = Vec::new();
    let tools = context.compile_tools(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &mut errors,
        &mut Vec::new(),
    );
    context.compile_mcp_deployments(
        AccountId::new(),
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &HashMap::new(),
        &tools,
        &test_mcp_declaration_chains(&context, &tools),
        &mut errors,
    );

    assert_eq!(
        errors,
        vec![DeployValidationError::McpDeploymentToolNameCollision {
            mcp_deployment_domain: Domain("alias-collision.example.com".to_string()),
            name: "foo_bar_baz".to_string(),
            first: "tool command `foo bar-baz`".to_string(),
            second: "tool command `foo-bar baz`".to_string(),
        }]
    );
}

#[test]
fn compile_mcp_names_the_owning_tool_of_a_root_alias_in_a_cross_tool_name_collision() {
    let environment = test_environment();
    let mut aliased = executable_test_tool("grep", "run");
    aliased.commands.nodes[0].aliases = vec!["search".to_string()];
    let first = native_tool_component("first", "grep", aliased);
    let second = native_tool_component("second", "search", executable_test_tool("search", "run"));
    let tool_options = || McpDeploymentToolOptions {
        security_scheme: None,
        include: None,
        exclude: None,
    };
    let deployment = mcp_deployment(
        environment.id,
        "root-alias-collision.example.com",
        BTreeMap::new(),
        BTreeMap::from([
            (ToolName::try_from("grep").unwrap(), tool_options()),
            (ToolName::try_from("search").unwrap(), tool_options()),
        ]),
    );
    let context = DeploymentContext {
        environment,
        executable_revisions: test_executable_revisions(&[&first, &second]),
        components: BTreeMap::from([
            (first.component_name.clone(), first),
            (second.component_name.clone(), second),
        ]),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::from([(deployment.domain.clone(), deployment)]),
        registered_agent_types: HashMap::new(),
    };
    let mut errors = Vec::new();
    let tools = context.compile_tools(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &mut errors,
        &mut Vec::new(),
    );
    context.compile_mcp_deployments(
        AccountId::new(),
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &HashMap::new(),
        &tools,
        &test_mcp_declaration_chains(&context, &tools),
        &mut errors,
    );

    assert_eq!(
        errors,
        vec![DeployValidationError::McpDeploymentToolNameCollision {
            mcp_deployment_domain: Domain("root-alias-collision.example.com".to_string()),
            name: "search_run".to_string(),
            first: "tool command `search run` of tool `grep`".to_string(),
            second: "tool command `search run`".to_string(),
        }]
    );
}

#[test]
fn compile_tools_pins_executable_revision_without_reusing_old_declaration_metadata() {
    use golem_common::model::tool_middleware::ToolMiddlewareDeploymentMetadata;
    use golem_common::schema::tool::{ToolMiddleware, ToolMiddlewareScope};

    let (agent_a_name, agent_a) = test_registered_agent_type("AgentA");
    let (agent_b_name, agent_b) = test_registered_agent_type("AgentB");
    let tool_name = ToolName::try_from("grep").unwrap();
    let middleware_name = ToolMiddlewareName::try_from("audit").unwrap();
    let old_consumer = test_tool_component("old-consumer", BTreeMap::new());
    let current_consumer = test_tool_component("current-consumer", BTreeMap::new());
    let mut provider = test_tool_component("tools", BTreeMap::new());
    let executable_revision = provider.revision;
    let metadata =
        |root: &str, agent: &AgentTypeName, consumer: &Component| ToolDeploymentMetadata {
            definition: test_tool("grep"),
            configuration: test_tool_configuration(ToolBindingInput {
                parameters: NormalizedJsonValue::new(json!({"root": root})),
                ..ToolBindingInput::default()
            }),
            components: BTreeSet::from([consumer.component_name.clone()]),
            agents: BTreeSet::from([agent.clone()]),
        };
    let middleware = |level: &str| ToolMiddlewareDeploymentMetadata {
        definition: ToolMiddleware {
            name: "audit".to_string(),
            version: "1.0.0".to_string(),
            aliases: Vec::new(),
            doc: Doc::default(),
            skip_on_cache_hit: false,
            parameter_schema: SchemaGraph::empty(),
            scope: ToolMiddlewareScope::Universal,
        },
        provision: ToolProvisionConfig {
            config: NormalizedJsonValue::new(json!({"level": level})),
            ..ToolProvisionConfig::default()
        },
    };
    provider.metadata = ComponentMetadata::from_parts_with_tools_and_middlewares(
        KnownExports {
            tool_guest_interface: Some("golem:tool/guest@0.1.0".to_string()),
            tool_middleware_guest_interface: Some(
                "golem:tool/tool-middleware-guest@0.1.0".to_string(),
            ),
            ..KnownExports::default()
        },
        Vec::new(),
        Vec::new(),
        BTreeMap::new(),
        BTreeMap::from([(
            tool_name.clone(),
            metadata("/old", &agent_a_name, &old_consumer),
        )]),
        BTreeMap::from([(middleware_name.clone(), middleware("info"))]),
    );
    let mut context = DeploymentContext {
        environment: test_environment(),
        executable_revisions: test_executable_revisions(&[
            &provider,
            &old_consumer,
            &current_consumer,
        ]),
        components: BTreeMap::from([
            (provider.component_name.clone(), provider.clone()),
            (old_consumer.component_name.clone(), old_consumer.clone()),
            (
                current_consumer.component_name.clone(),
                current_consumer.clone(),
            ),
        ]),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types: HashMap::from([
            (agent_a_name.clone(), agent_a),
            (agent_b_name.clone(), agent_b),
        ]),
    };
    let mut errors = Vec::new();
    let original = context.compile_tools(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &mut errors,
        &mut Vec::new(),
    );
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(original.registered_tools.len(), 1);

    let mut current_metadata = metadata("/current", &agent_b_name, &current_consumer);
    current_metadata.configuration.provision.config =
        NormalizedJsonValue::new(json!({"updated": true}));
    provider.revision = ComponentRevision::try_from(7u64).unwrap();
    provider.metadata = provider
        .metadata
        .with_tools(BTreeMap::from([(
            tool_name.clone(),
            current_metadata.clone(),
        )]))
        .with_tool_middlewares(BTreeMap::from([(middleware_name, middleware("debug"))]));
    context
        .components
        .insert(provider.component_name.clone(), provider.clone());
    assert_ne!(provider.revision, executable_revision);
    assert_eq!(
        context.executable_revisions[&provider.id],
        executable_revision
    );

    let compiled = context.compile_tools(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &mut errors,
        &mut Vec::new(),
    );
    let middlewares = context.collect_tool_middleware_registrations(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &[],
        &mut errors,
    );
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(compiled.registered_tools.len(), 1);
    let registration = &compiled.registered_tools[0];
    assert_eq!(registration.source, original.registered_tools[0].source);
    assert_eq!(
        registration.source,
        ToolSource::Component {
            component_id: provider.id,
            component_revision: executable_revision,
            component_name: provider.component_name.clone(),
        }
    );
    assert_eq!(registration.configuration, current_metadata.configuration);
    assert_ne!(
        registration.configuration,
        original.registered_tools[0].configuration
    );
    assert_eq!(compiled.agent_tool_bindings.len(), 2);
    let owners = compiled
        .agent_tool_bindings
        .iter()
        .map(|binding| {
            assert_eq!(binding.source, registration.source);
            assert_eq!(
                binding.parameters,
                current_metadata.configuration.binding.parameters
            );
            assert_eq!(binding.tool_name, tool_name);
            binding.owner.clone()
        })
        .collect::<Vec<_>>();
    assert!(owners.contains(&ToolBindingOwner::AgentType {
        agent_type_name: agent_b_name
    }));
    assert!(owners.contains(&ToolBindingOwner::ComponentBaseline {
        component_id: current_consumer.id
    }));
    assert!(!owners.contains(&ToolBindingOwner::AgentType {
        agent_type_name: agent_a_name
    }));
    assert!(!owners.contains(&ToolBindingOwner::ComponentBaseline {
        component_id: old_consumer.id
    }));
    assert_eq!(middlewares.len(), 1);
    assert_eq!(
        middlewares[0].source,
        ToolMiddlewareSource::Component {
            component_id: provider.id,
            component_revision: executable_revision,
            component_name: provider.component_name,
        }
    );
    assert_eq!(middlewares[0].provision, middleware("debug").provision);
}

#[test]
fn compile_tools_registers_unbound_tool_without_agent_bindings() {
    let tool_name = ToolName::try_from("grep").unwrap();
    let configuration = test_tool_configuration(ToolBindingInput {
        parameters: NormalizedJsonValue::new(json!({ "scope": "declaration" })),
        ..ToolBindingInput::default()
    });
    let component = test_tool_component(
        "tools",
        BTreeMap::from([(
            tool_name.clone(),
            ToolDeploymentMetadata {
                definition: test_tool(tool_name.as_str()),
                configuration: configuration.clone(),
                components: BTreeSet::new(),
                agents: BTreeSet::new(),
            },
        )]),
    );
    let context = DeploymentContext {
        environment: test_environment(),
        executable_revisions: test_executable_revisions(&[&component]),
        components: BTreeMap::from([(component.component_name.clone(), component)]),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types: HashMap::new(),
    };
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    let compiled = context.compile_tools(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &mut errors,
        &mut warnings,
    );

    assert!(errors.is_empty());
    assert!(warnings.is_empty());
    assert_eq!(compiled.registered_tools.len(), 1);
    assert_eq!(compiled.registered_tools[0].definition.name(), Some("grep"));
    assert_eq!(compiled.registered_tools[0].configuration, configuration);
    assert!(compiled.agent_tool_bindings.is_empty());
}

#[test]
fn compile_tools_rejects_uuid_names_for_every_source() {
    for (name, rejected) in [
        ("abcdef01-2345-6789-abcd-ef0123456789", true),
        ("abcdef0123456789abcdef0123456789", true),
        ("abcdef01-2345-6789-abcd-ef012345678", false),
    ] {
        for source in ["component", "remote", "host"] {
            let tool_name: ToolName = name.parse().unwrap();
            let component = test_tool_component(
                "tools",
                BTreeMap::from([(
                    tool_name.clone(),
                    ToolDeploymentMetadata {
                        definition: test_tool(name),
                        configuration: test_tool_configuration(ToolBindingInput::default()),
                        components: BTreeSet::new(),
                        agents: BTreeSet::new(),
                    },
                )]),
            );
            let remote_tools = if source == "component" {
                Vec::new()
            } else {
                let mut remote =
                    test_remote_tool(name, ToolBindingInput::default(), BTreeSet::new());
                if source == "host" {
                    remote.1.as_mut().unwrap().release.source = ToolSource::Host {
                        host_tool_id: golem_common::model::tool::HostToolId::try_from(
                            "host-tool".to_string(),
                        )
                        .unwrap(),
                        implementation_version: "1.0.0".to_string(),
                    };
                }
                vec![remote]
            };
            let context = DeploymentContext {
                environment: test_environment(),
                executable_revisions: if source == "component" {
                    test_executable_revisions(&[&component])
                } else {
                    BTreeMap::new()
                },
                components: if source == "component" {
                    BTreeMap::from([(component.component_name.clone(), component)])
                } else {
                    BTreeMap::new()
                },
                http_api_deployments: BTreeMap::new(),
                mcp_deployments: BTreeMap::new(),
                registered_agent_types: HashMap::new(),
            };
            let mut errors = Vec::new();
            let compiled = context.compile_tools_with_remote(
                golem_common::model::deployment::DeploymentRevision::INITIAL,
                &remote_tools,
                &mut errors,
                &mut Vec::new(),
            );
            if rejected {
                assert_eq!(
                    errors,
                    vec![DeployValidationError::UuidToolName { tool_name }],
                    "{source}: {name}"
                );
                assert!(compiled.registered_tools.is_empty());
            } else {
                assert!(errors.is_empty(), "{source}: {name}: {errors:?}");
                assert_eq!(compiled.registered_tools.len(), 1);
                assert_eq!(compiled.registered_tools[0].definition.name(), Some(name));
            }
        }
    }
}

#[test]
fn compile_tools_validates_unreachable_local_declaration() {
    let tool_name = ToolName::try_from("grep").unwrap();
    let component = test_tool_component(
        "tools",
        BTreeMap::from([(
            tool_name.clone(),
            ToolDeploymentMetadata {
                definition: test_tool(tool_name.as_str()),
                configuration: test_tool_configuration(invalid_declaration_binding()),
                components: BTreeSet::new(),
                agents: BTreeSet::new(),
            },
        )]),
    );
    let context = DeploymentContext {
        environment: test_environment(),
        executable_revisions: test_executable_revisions(&[&component]),
        components: BTreeMap::from([(component.component_name.clone(), component)]),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types: HashMap::new(),
    };
    let mut errors = Vec::new();

    let compiled = context.compile_tools(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &mut errors,
        &mut Vec::new(),
    );

    assert_declaration_binding_errors(&errors);
    assert!(compiled.registered_tools.is_empty());
    assert!(compiled.agent_tool_bindings.is_empty());
}

#[test]
fn compile_tools_registers_remote_source_with_consumer_provision_and_bindings() {
    let (agent_a_name, agent_a) = test_registered_agent_type("AgentA");
    let (agent_b_name, agent_b) = test_registered_agent_type("AgentB");
    let mut remote = test_remote_tool(
        "grep",
        ToolBindingInput {
            parameters: NormalizedJsonValue::new(json!({ "scope": "declaration" })),
            ..ToolBindingInput::default()
        },
        BTreeSet::from([agent_a_name.clone(), agent_b_name.clone()]),
    );
    let baseline_component = test_tool_component("baseline", BTreeMap::new());
    remote
        .0
        .components
        .insert(baseline_component.component_name.clone());
    remote.0.name = ToolName::try_from("search").unwrap();
    let context = DeploymentContext {
        environment: test_environment(),
        executable_revisions: test_executable_revisions(&[&baseline_component]),
        components: BTreeMap::from([(
            baseline_component.component_name.clone(),
            baseline_component.clone(),
        )]),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types: HashMap::from([
            (agent_a_name.clone(), agent_a),
            (agent_b_name.clone(), agent_b),
        ]),
    };
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    let compiled = context.compile_tools_with_remote(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        std::slice::from_ref(&remote),
        &mut errors,
        &mut warnings,
    );

    assert!(errors.is_empty());
    assert!(warnings.is_empty());
    assert_eq!(compiled.registered_tools.len(), 1);
    let registered = &compiled.registered_tools[0];
    assert_eq!(
        registered.release_id,
        Some(remote.1.as_ref().unwrap().release.id)
    );
    assert_eq!(registered.source, remote.1.as_ref().unwrap().release.source);
    assert_eq!(registered.configuration, remote.0.configuration);
    assert_eq!(registered.name, remote.0.name);
    assert_eq!(registered.definition.name(), Some("grep"));
    assert_eq!(
        registered.owner_account_email.as_str(),
        "publisher@example.com"
    );
    assert_eq!(compiled.agent_tool_bindings.len(), 3);
    let bindings = compiled
        .agent_tool_bindings
        .iter()
        .filter_map(|binding| match &binding.owner {
            ToolBindingOwner::AgentType { agent_type_name } => {
                Some((agent_type_name.clone(), binding.parameters.0.clone()))
            }
            ToolBindingOwner::ComponentBaseline { .. } | ToolBindingOwner::Declaration => None,
        })
        .collect::<BTreeMap<_, _>>();
    assert_eq!(bindings[&agent_a_name], json!({ "scope": "declaration" }));
    assert_eq!(bindings[&agent_b_name], bindings[&agent_a_name]);
    let baseline = compiled
        .agent_tool_bindings
        .iter()
        .find(|binding| {
            binding.owner
                == ToolBindingOwner::ComponentBaseline {
                    component_id: baseline_component.id,
                }
        })
        .unwrap();
    assert_eq!(baseline.parameters.0, bindings[&agent_a_name]);
    assert!(
        compiled
            .agent_tool_bindings
            .iter()
            .all(|binding| binding.tool_name == remote.0.name)
    );

    let unbound = test_remote_tool("git", ToolBindingInput::default(), BTreeSet::new());
    let compiled = context.compile_tools_with_remote(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &[unbound],
        &mut Vec::new(),
        &mut Vec::new(),
    );
    assert_eq!(compiled.registered_tools.len(), 1);
    assert!(compiled.agent_tool_bindings.is_empty());
}

#[test]
fn compile_tools_marks_only_the_builtin_bash_release_as_the_shell() {
    let (agent_name, agent) = test_registered_agent_type("AgentA");
    let context = DeploymentContext {
        environment: test_environment(),
        executable_revisions: BTreeMap::new(),
        components: BTreeMap::new(),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types: HashMap::from([(agent_name.clone(), agent)]),
    };
    let release = |name: &str, origin: ToolReleaseOrigin| {
        let mut remote = test_remote_tool(
            name,
            ToolBindingInput::default(),
            BTreeSet::from([agent_name.clone()]),
        );
        let resolved = remote.1.as_mut().unwrap();
        resolved.release.origin = origin;
        if origin == ToolReleaseOrigin::ProtectedSystem {
            resolved.release.system_availability = Some(SystemToolAvailability::Grantable);
        }
        remote
    };
    let shell_of = |remote: (RemoteToolDeployment, Option<ResolvedGrantedToolRelease>)| {
        let mut errors = Vec::new();
        let compiled = context.compile_tools_with_remote(
            golem_common::model::deployment::DeploymentRevision::INITIAL,
            &[remote],
            &mut errors,
            &mut Vec::new(),
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(compiled.agent_tool_bindings.len(), 1);
        compiled.agent_tool_bindings[0].shell
    };

    assert!(shell_of(release(
        "bash",
        ToolReleaseOrigin::ProtectedSystem
    )));
    // A user's release that is also called `bash` is an ordinary tool.
    assert!(!shell_of(release("bash", ToolReleaseOrigin::Ordinary)));
    // Another built-in tool is not the shell.
    assert!(!shell_of(release(
        "python",
        ToolReleaseOrigin::ProtectedSystem
    )));
}

#[test]
fn compile_tools_validates_unreachable_remote_declaration() {
    let remote = test_remote_tool("grep", invalid_declaration_binding(), BTreeSet::new());
    let context = DeploymentContext {
        environment: test_environment(),
        executable_revisions: BTreeMap::new(),
        components: BTreeMap::new(),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types: HashMap::new(),
    };
    let mut errors = Vec::new();

    let compiled = context.compile_tools_with_remote(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &[remote],
        &mut errors,
        &mut Vec::new(),
    );

    assert_declaration_binding_errors(&errors);
    assert!(compiled.registered_tools.is_empty());
    assert!(compiled.agent_tool_bindings.is_empty());
}

#[test]
fn compile_tools_checks_original_release_integrity_for_aliases() {
    let mut original = test_remote_tool("grep", ToolBindingInput::default(), BTreeSet::new());
    original.0.name = ToolName::try_from("search").unwrap();
    let context = DeploymentContext {
        environment: test_environment(),
        executable_revisions: BTreeMap::new(),
        components: BTreeMap::new(),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types: HashMap::new(),
    };
    for corruption in ["none", "name", "version", "metadata-version", "digest"] {
        let mut remote = original.clone();
        let release = &mut remote.1.as_mut().unwrap().release;
        match corruption {
            "none" => {}
            "name" => release.name = ToolName::try_from("git").unwrap(),
            "version" => release.version = "2.0.0".to_string(),
            "metadata-version" => release.metadata_version = "unsupported".to_string(),
            "digest" => release.metadata_digest = diff::Hash::empty(),
            _ => unreachable!(),
        }
        let mut errors = Vec::new();
        let compiled = context.compile_tools_with_remote(
            golem_common::model::deployment::DeploymentRevision::INITIAL,
            &[remote],
            &mut errors,
            &mut Vec::new(),
        );
        if corruption == "none" {
            assert!(errors.is_empty(), "{errors:?}");
            assert_eq!(compiled.registered_tools.len(), 1);
            let registration = &compiled.registered_tools[0];
            let release = &original.1.as_ref().unwrap().release;
            assert_eq!(registration.name, original.0.name);
            assert_eq!(registration.definition, release.definition);
            assert_eq!(registration.metadata_digest, release.metadata_digest);
            assert_eq!(registration.source, release.source);
            assert!(compiled.agent_tool_bindings.is_empty());
        } else {
            assert!(compiled.registered_tools.is_empty(), "{corruption}");
            assert!(
                errors.iter().any(|error| match corruption {
                    "name" => matches!(
                        error,
                        DeployValidationError::RemoteToolDefinitionNameMismatch { .. }
                    ),
                    "version" => matches!(
                        error,
                        DeployValidationError::RemoteToolVersionMismatch { .. }
                    ),
                    "metadata-version" => matches!(
                        error,
                        DeployValidationError::RemoteToolUnsupportedMetadataVersion { .. }
                    ),
                    "digest" => matches!(
                        error,
                        DeployValidationError::RemoteToolMetadataDigestMismatch { .. }
                    ),
                    _ => false,
                }),
                "{corruption}: {errors:?}"
            );
        }
    }
}

#[test]
fn an_agent_and_a_tool_cannot_have_initial_files_in_their_reserved_directories() {
    use golem_common::model::component_metadata::AgentTypeProvisionConfig;

    let files = |paths: &[&str]| {
        paths
            .iter()
            .map(|path| InitialAgentFile {
                content_hash: AgentFileContentHash(diff::Hash::empty()),
                path: AgentFilePath::from_abs_str(path).unwrap(),
                permissions: AgentFilePermissions::ReadOnly,
                size: 0,
            })
            .collect::<Vec<_>>()
    };
    let (agent_name, agent) = test_registered_agent_type("AgentA");
    let tool_name = ToolName::try_from("grep").unwrap();
    let mut component = test_tool_component(
        "component",
        BTreeMap::from([(
            tool_name.clone(),
            ToolDeploymentMetadata {
                definition: test_tool(tool_name.as_str()),
                configuration: ToolDeclarationConfig {
                    provision: ToolProvisionConfig {
                        files: files(&[
                            "/etc/grep/a",
                            "/tmp/grep/a",
                            "/mnt/grep",
                            "/tmp",
                            "/etc",
                            "/mnt",
                            "/etc/grepx/a",
                            "/tmp/grepx/a",
                            "/tmp/a",
                            "/etc/AgentA/a",
                            "/grep/a",
                        ]),
                        ..ToolProvisionConfig::default()
                    },
                    ..test_tool_configuration(ToolBindingInput::default())
                },
                components: BTreeSet::new(),
                agents: BTreeSet::from([agent_name.clone()]),
            },
        )]),
    );
    component.metadata = component.metadata.with_provision_configs(BTreeMap::from([(
        agent_name.clone(),
        AgentTypeProvisionConfig {
            files: files(&[
                "/etc/AgentA",
                "/etc/AgentAB/b",
                "/etc/grep/b",
                "/etc/b",
                "/tmp",
                "/tmp/AgentA/b",
                "/mnt/AgentA/b",
                "/tmp/grep/b",
            ]),
            env: BTreeMap::new(),
            config: Default::default(),
            plugins: vec![],
            initial_permissions: golem_common::model::card::PolymorphicCard {
                card_id: golem_common::model::card::CardId::new(),
                parent_ids: vec![],
                lower_positive: vec![],
                lower_negative: vec![],
                upper_positive: vec![],
                upper_negative: vec![],
                created_at: jiff::Timestamp::now(),
                expires_at: None,
                system_card: false,
            },
        },
    )]));
    let context = DeploymentContext {
        environment: test_environment(),
        executable_revisions: test_executable_revisions(&[&component]),
        components: BTreeMap::from([(component.component_name.clone(), component)]),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types: HashMap::from([(agent_name, agent)]),
    };
    let mut errors = Vec::new();
    context.validate_agent_initial_files(&mut errors);
    context.compile_tools(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &mut errors,
        &mut Vec::new(),
    );
    let refused = errors
        .iter()
        .map(|error| match error {
            DeployValidationError::ReservedInitialFilePath { owner, path } => {
                (owner.as_str(), path.as_abs_str())
            }
            other => panic!("unexpected error: {other:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        refused,
        [
            ("AgentA", "/etc/AgentA"),
            ("grep", "/etc/grep/a"),
            ("grep", "/tmp/grep/a"),
            ("grep", "/mnt/grep"),
            ("grep", "/tmp"),
            ("grep", "/etc"),
            ("grep", "/mnt"),
        ]
    );
}

#[test]
fn compile_tools_enforces_filesystem_requirements_for_every_source_and_owner() {
    #[derive(Clone, Copy, Debug)]
    enum Source {
        Local,
        Remote,
    }

    #[derive(Clone, Copy, Debug)]
    enum Owner {
        Agent,
        ComponentBaseline,
    }

    let file = || InitialAgentFile {
        content_hash: AgentFileContentHash(diff::Hash::empty()),
        path: AgentFilePath::from_rel_str("fixture.txt").unwrap(),
        permissions: AgentFilePermissions::ReadOnly,
        size: 0,
    };
    let cases = [
        ("allowed", ToolFilesystemAccess::Allowed, false, true, false),
        (
            "unset-with-files",
            ToolFilesystemAccess::Unset,
            true,
            true,
            false,
        ),
        (
            "fileless-unset",
            ToolFilesystemAccess::Unset,
            false,
            false,
            false,
        ),
        (
            "required-fileless-unset",
            ToolFilesystemAccess::Unset,
            false,
            true,
            true,
        ),
        (
            "denied-fileless",
            ToolFilesystemAccess::Denied,
            false,
            true,
            true,
        ),
        (
            "denied-with-files",
            ToolFilesystemAccess::Denied,
            true,
            true,
            true,
        ),
    ];

    for source in [Source::Local, Source::Remote] {
        for owner in [Owner::Agent, Owner::ComponentBaseline] {
            for (case, access, with_files, requires_filesystem, rejected) in cases {
                let (agent_name, agent) = test_registered_agent_type("AgentA");
                let consumer = test_tool_component("consumer", BTreeMap::new());
                let binding = ToolBindingInput {
                    filesystem_access: access,
                    ..ToolBindingInput::default()
                };
                let (agents, components) = match owner {
                    Owner::Agent => (BTreeSet::from([agent_name.clone()]), BTreeSet::new()),
                    Owner::ComponentBaseline => (
                        BTreeSet::new(),
                        BTreeSet::from([consumer.component_name.clone()]),
                    ),
                };
                let context = DeploymentContext {
                    environment: test_environment(),
                    executable_revisions: test_executable_revisions(&[&consumer]),
                    components: BTreeMap::from([(consumer.component_name.clone(), consumer)]),
                    http_api_deployments: BTreeMap::new(),
                    mcp_deployments: BTreeMap::new(),
                    registered_agent_types: HashMap::from([(agent_name, agent)]),
                };
                let mut errors = Vec::new();

                match source {
                    Source::Local => {
                        let tool_name = ToolName::try_from("grep").unwrap();
                        let mut definition = test_tool(tool_name.as_str());
                        definition.requires_filesystem = requires_filesystem;
                        let provider = test_tool_component(
                            "provider",
                            BTreeMap::from([(
                                tool_name,
                                ToolDeploymentMetadata {
                                    definition,
                                    configuration: ToolDeclarationConfig {
                                        tools: Default::default(),
                                        provision: ToolProvisionConfig {
                                            files: with_files.then(file).into_iter().collect(),
                                            ..ToolProvisionConfig::default()
                                        },
                                        ..test_tool_configuration(binding)
                                    },
                                    components,
                                    agents,
                                },
                            )]),
                        );
                        let mut context = context;
                        context
                            .executable_revisions
                            .insert(provider.id, provider.revision);
                        context
                            .components
                            .insert(provider.component_name.clone(), provider);
                        context.compile_tools(
                            golem_common::model::deployment::DeploymentRevision::INITIAL,
                            &mut errors,
                            &mut Vec::new(),
                        );
                    }
                    Source::Remote => {
                        let mut remote = test_remote_tool("grep", binding, agents);
                        remote.0.components = components;
                        remote.0.configuration.provision.files =
                            with_files.then(file).into_iter().collect();
                        let release = &mut remote.1.as_mut().unwrap().release;
                        release.definition.requires_filesystem = requires_filesystem;
                        release.metadata_digest =
                            golem_common::model::tool_release::tool_metadata_digest(
                                &release.metadata_version,
                                &release.definition,
                            )
                            .unwrap();
                        context.compile_tools_with_remote(
                            golem_common::model::deployment::DeploymentRevision::INITIAL,
                            &[remote],
                            &mut errors,
                            &mut Vec::new(),
                        );
                    }
                }

                let filesystem_errors = errors
                    .iter()
                    .filter(|error| {
                        matches!(
                            error,
                            DeployValidationError::ToolFilesystemRequirement { .. }
                        )
                    })
                    .count();
                assert_eq!(
                    filesystem_errors,
                    usize::from(rejected),
                    "source={source:?}, owner={owner:?}, case={case}, errors={errors:?}"
                );
            }
        }
    }
}

#[test]
fn zero_agent_remote_declaration_hash_uses_shared_configuration_and_matches_cli() {
    let component = test_tool_component("consumer", BTreeMap::new());
    let context = DeploymentContext {
        environment: test_environment(),
        executable_revisions: test_executable_revisions(&[&component]),
        components: BTreeMap::from([(component.component_name.clone(), component.clone())]),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types: HashMap::new(),
    };
    let source = test_remote_tool("grep", ToolBindingInput::default(), BTreeSet::new());
    let hash = |parameters, readable: SecretKeyScope| {
        let binding = ToolBindingInput {
            parameters: NormalizedJsonValue::new(parameters),
            secret_keys_revealable: readable.clone(),
            secret_keys_readable: readable,
            ..ToolBindingInput::default()
        };
        let mut remote = source.clone();
        remote.0.configuration.binding = binding.clone();
        remote.0.components.insert(component.component_name.clone());
        let mut errors = Vec::new();
        let compiled = context.compile_tools_with_remote(
            golem_common::model::deployment::DeploymentRevision::INITIAL,
            std::slice::from_ref(&remote),
            &mut errors,
            &mut Vec::new(),
        );
        assert!(errors.is_empty());
        assert!(context.registered_agent_types.is_empty());

        let server_hash = context
            .hash_with_tools(
                &compiled,
                &[],
                &[],
                &[],
                &[],
                &[],
                Default::default(),
                &BTreeMap::from([(ToolName::try_from("grep").unwrap(), binding.clone())]),
                &BTreeMap::new(),
                &BTreeMap::new(),
                &BTreeMap::new(),
            )
            .unwrap();
        let release = &remote.1.as_ref().unwrap().release;
        let cli_hash = diff::Deployment {
            components: BTreeMap::from([(
                component.component_name.0.clone(),
                HashOf::from_hash(component.hash),
            )]),
            remote_tools: BTreeMap::from([(
                "grep".to_string(),
                diff::RemoteToolDeployment {
                    tool: release.name.clone(),
                    release_id: release.id,
                    version: release.version.clone(),
                    source_digest: golem_common::model::tool_release::tool_source_digest(
                        &release.source,
                    ),
                    owner_account_id: release.owner_account_id,
                    owner_account_email: remote.1.as_ref().unwrap().owner.email.clone(),
                    metadata_version: release.metadata_version.clone(),
                    metadata_digest: release.metadata_digest,
                    provision: (&remote.0.configuration.provision).into(),
                    initial_permissions: remote.0.configuration.initial_permissions.clone(),
                    binding,
                    components: remote.0.components.clone(),
                    agents: BTreeSet::new(),
                }
                .into(),
            )]),
            ..diff::Deployment::default()
        }
        .hash()
        .unwrap();
        assert_eq!(cli_hash, server_hash);
        server_hash
    };

    let baseline = hash(json!({ "environment": 1 }), SecretKeyScope::All);
    assert_ne!(
        baseline,
        hash(json!({ "environment": 2 }), SecretKeyScope::All)
    );
    assert_ne!(
        baseline,
        hash(
            json!({ "environment": 1 }),
            SecretKeyScope::Keys(BTreeSet::new())
        )
    );
}

#[test]
fn compile_tools_accumulates_remote_collisions_and_unavailable_references() {
    let grep = ToolName::try_from("grep").unwrap();
    let local = test_tool_component(
        "local-tools",
        BTreeMap::from([(
            grep.clone(),
            ToolDeploymentMetadata {
                definition: test_tool(grep.as_str()),
                configuration: test_tool_configuration(ToolBindingInput::default()),
                components: BTreeSet::new(),
                agents: BTreeSet::new(),
            },
        )]),
    );
    let mut unavailable_a =
        test_remote_tool("missing-a", ToolBindingInput::default(), BTreeSet::new());
    unavailable_a.1 = None;
    let mut unavailable_b =
        test_remote_tool("missing-b", ToolBindingInput::default(), BTreeSet::new());
    unavailable_b.1 = None;
    let remote_tools = vec![
        test_remote_tool("grep", ToolBindingInput::default(), BTreeSet::new()),
        test_remote_tool("git", ToolBindingInput::default(), BTreeSet::new()),
        test_remote_tool("git", ToolBindingInput::default(), BTreeSet::new()),
        unavailable_a,
        unavailable_b,
    ];
    let context = DeploymentContext {
        environment: test_environment(),
        executable_revisions: test_executable_revisions(&[&local]),
        components: BTreeMap::from([(local.component_name.clone(), local)]),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types: HashMap::new(),
    };
    let mut errors = Vec::new();

    let compiled = context.compile_tools_with_remote(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &remote_tools,
        &mut errors,
        &mut Vec::new(),
    );

    assert!(compiled.registered_tools.is_empty());
    assert_eq!(
        errors
            .iter()
            .filter(|error| matches!(error, DeployValidationError::ToolSourceCollision { .. }))
            .count(),
        2
    );
    assert_eq!(
        errors
            .iter()
            .filter(|error| matches!(error, DeployValidationError::RemoteToolUnavailable { .. }))
            .count(),
        2
    );
}

#[test]
fn compile_tools_projects_only_explicit_reachability() {
    let grep = ToolName::try_from("grep").unwrap();
    let git = ToolName::try_from("git").unwrap();
    let (agent_a_name, agent_a) = test_registered_agent_type("AgentA");
    let (agent_b_name, agent_b) = test_registered_agent_type("AgentB");
    let component = test_tool_component(
        "tools",
        BTreeMap::from([
            (
                grep.clone(),
                ToolDeploymentMetadata {
                    definition: test_tool(grep.as_str()),
                    configuration: test_tool_configuration(ToolBindingInput::default()),
                    components: BTreeSet::new(),
                    agents: BTreeSet::from([agent_a_name.clone()]),
                },
            ),
            (
                git.clone(),
                ToolDeploymentMetadata {
                    definition: test_tool(git.as_str()),
                    configuration: test_tool_configuration(ToolBindingInput::default()),
                    components: BTreeSet::new(),
                    agents: BTreeSet::from([agent_a_name.clone()]),
                },
            ),
        ]),
    );
    let context = DeploymentContext {
        environment: test_environment(),
        executable_revisions: test_executable_revisions(&[&component]),
        components: BTreeMap::from([(component.component_name.clone(), component)]),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types: HashMap::from([
            (agent_a_name.clone(), agent_a),
            (agent_b_name, agent_b),
        ]),
    };
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    let compiled = context.compile_tools(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &mut errors,
        &mut warnings,
    );
    let bindings = compiled
        .agent_tool_bindings
        .iter()
        .filter_map(|binding| match &binding.owner {
            ToolBindingOwner::AgentType { agent_type_name } => {
                Some((agent_type_name.clone(), binding.tool_name.clone()))
            }
            ToolBindingOwner::ComponentBaseline { .. } | ToolBindingOwner::Declaration => None,
        })
        .collect::<BTreeSet<_>>();

    assert!(errors.is_empty());
    assert!(warnings.is_empty());
    assert_eq!(compiled.registered_tools.len(), 2);
    assert_eq!(
        bindings,
        BTreeSet::from([(agent_a_name.clone(), grep), (agent_a_name, git),])
    );
}

#[test]
fn compile_tools_accepts_prepend_on_local_declaration() {
    let tool_name = ToolName::try_from("grep").unwrap();
    let (agent_name, agent_type) = test_registered_agent_type("AgentA");
    let component = test_tool_component(
        "tools",
        BTreeMap::from([(
            tool_name.clone(),
            ToolDeploymentMetadata {
                definition: test_tool(tool_name.as_str()),
                configuration: test_tool_configuration(ToolBindingInput {
                    middleware_merge_mode: Some(ToolMiddlewareMergeMode::Prepend),
                    ..ToolBindingInput::default()
                }),
                components: BTreeSet::new(),
                agents: BTreeSet::from([agent_name.clone()]),
            },
        )]),
    );
    let context = DeploymentContext {
        environment: test_environment(),
        executable_revisions: test_executable_revisions(&[&component]),
        components: BTreeMap::from([(component.component_name.clone(), component)]),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types: HashMap::from([(agent_name.clone(), agent_type)]),
    };
    let mut errors = Vec::new();

    let compiled = context.compile_tools(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &mut errors,
        &mut Vec::new(),
    );

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(compiled.registered_tools.len(), 1);
    assert_eq!(compiled.agent_tool_bindings.len(), 1);
    assert_eq!(
        compiled.agent_tool_bindings[0].owner,
        ToolBindingOwner::AgentType {
            agent_type_name: agent_name
        }
    );
    assert_eq!(compiled.agent_tool_bindings[0].tool_name, tool_name);
}

#[test]
fn compile_tools_accepts_prepend_on_remote_declaration() {
    let tool_name = ToolName::try_from("grep").unwrap();
    let (agent_name, agent_type) = test_registered_agent_type("AgentA");
    let remote = test_remote_tool(
        tool_name.as_str(),
        ToolBindingInput {
            middleware_merge_mode: Some(ToolMiddlewareMergeMode::Prepend),
            ..ToolBindingInput::default()
        },
        BTreeSet::from([agent_name.clone()]),
    );
    let context = DeploymentContext {
        environment: test_environment(),
        executable_revisions: BTreeMap::new(),
        components: BTreeMap::new(),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types: HashMap::from([(agent_name.clone(), agent_type)]),
    };
    let mut errors = Vec::new();

    let compiled = context.compile_tools_with_remote(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &[remote],
        &mut errors,
        &mut Vec::new(),
    );

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(compiled.registered_tools.len(), 1);
    assert_eq!(compiled.agent_tool_bindings.len(), 1);
    assert_eq!(
        compiled.agent_tool_bindings[0].owner,
        ToolBindingOwner::AgentType {
            agent_type_name: agent_name
        }
    );
    assert_eq!(compiled.agent_tool_bindings[0].tool_name, tool_name);
}

#[test]
fn compile_tools_validates_shared_policy_once() {
    let tool_name = ToolName::try_from("grep").unwrap();
    let (agent_name, agent_type) = test_registered_agent_type("AgentA");
    let invalid_binding = ToolBindingInput {
        version: Some("2.0.0".to_string()),
        parameters: NormalizedJsonValue::new(json!(["not", "an", "object"])),
        account: Some(AccountEmail::new("other@example.com")),
        config_keys_readable: Default::default(),
        secret_keys_readable: SecretKeyScope::All,
        secret_keys_revealable: SecretKeyScope::All,
        ..ToolBindingInput::default()
    };
    let component = test_tool_component(
        "tools",
        BTreeMap::from([(
            tool_name.clone(),
            ToolDeploymentMetadata {
                definition: test_tool(tool_name.as_str()),
                configuration: test_tool_configuration(invalid_binding),
                components: BTreeSet::from([ComponentName("tools".to_string())]),
                agents: BTreeSet::from([agent_name.clone()]),
            },
        )]),
    );
    let context = DeploymentContext {
        environment: test_environment(),
        executable_revisions: test_executable_revisions(&[&component]),
        components: BTreeMap::from([(component.component_name.clone(), component)]),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types: HashMap::from([(agent_name, agent_type)]),
    };
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    let compiled = context.compile_tools(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &mut errors,
        &mut warnings,
    );

    assert!(compiled.registered_tools.is_empty());
    assert!(compiled.agent_tool_bindings.is_empty());
    assert!(warnings.is_empty());
    assert_eq!(
        errors
            .iter()
            .filter(|error| matches!(
                error,
                DeployValidationError::ToolBindingVersionMismatch { .. }
            ))
            .count(),
        1
    );
    assert_eq!(
        errors
            .iter()
            .filter(|error| matches!(
                error,
                DeployValidationError::ToolBindingAccountMismatch { .. }
            ))
            .count(),
        1
    );
    assert_eq!(
        errors
            .iter()
            .filter(|error| matches!(
                error,
                DeployValidationError::ToolBindingParametersMustBeObject { .. }
            ))
            .count(),
        1
    );
}

#[test]
fn compile_tools_accumulates_binding_errors_for_unknown_agent() {
    let tool_name = ToolName::try_from("grep").unwrap();
    let unknown_agent = AgentTypeName("MissingAgent".to_string());
    let invalid_binding = ToolBindingInput {
        version: Some("2.0.0".to_string()),
        parameters: NormalizedJsonValue::new(json!(["not", "an", "object"])),
        account: Some(AccountEmail::new("other@example.com")),
        config_keys_readable: Default::default(),
        secret_keys_readable: SecretKeyScope::All,
        secret_keys_revealable: SecretKeyScope::All,
        ..ToolBindingInput::default()
    };
    let component = test_tool_component(
        "tools",
        BTreeMap::from([(
            tool_name,
            ToolDeploymentMetadata {
                definition: test_tool("grep"),
                configuration: test_tool_configuration(invalid_binding),
                components: BTreeSet::new(),
                agents: BTreeSet::from([unknown_agent]),
            },
        )]),
    );
    let context = DeploymentContext {
        environment: test_environment(),
        executable_revisions: test_executable_revisions(&[&component]),
        components: BTreeMap::from([(component.component_name.clone(), component)]),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types: HashMap::new(),
    };
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    context.compile_tools(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &mut errors,
        &mut warnings,
    );

    assert!(
        errors
            .iter()
            .any(|error| matches!(error, DeployValidationError::ToolBindingUnknownAgent { .. }))
    );
    assert!(errors.iter().any(|error| matches!(
        error,
        DeployValidationError::ToolBindingVersionMismatch { .. }
    )));
    assert!(errors.iter().any(|error| matches!(
        error,
        DeployValidationError::ToolBindingAccountMismatch { .. }
    )));
    assert!(errors.iter().any(|error| matches!(
        error,
        DeployValidationError::ToolBindingParametersMustBeObject { .. }
    )));
}

#[test]
fn compile_tools_rejects_duplicate_implementations() {
    let tool_name = ToolName::try_from("grep").unwrap();
    let metadata = ToolDeploymentMetadata {
        definition: test_tool(tool_name.as_str()),
        configuration: test_tool_configuration(ToolBindingInput::default()),
        components: BTreeSet::new(),
        agents: BTreeSet::new(),
    };
    let first = test_tool_component(
        "tools-a",
        BTreeMap::from([(tool_name.clone(), metadata.clone())]),
    );
    let second = test_tool_component("tools-b", BTreeMap::from([(tool_name.clone(), metadata)]));
    let context = DeploymentContext {
        environment: test_environment(),
        executable_revisions: test_executable_revisions(&[&first, &second]),
        components: BTreeMap::from([
            (first.component_name.clone(), first),
            (second.component_name.clone(), second),
        ]),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types: HashMap::new(),
    };
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    let compiled = context.compile_tools(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &mut errors,
        &mut warnings,
    );

    assert!(compiled.registered_tools.is_empty());
    assert!(compiled.agent_tool_bindings.is_empty());
    assert!(warnings.is_empty());
    assert!(matches!(
        errors.as_slice(),
        [DeployValidationError::DuplicateToolImplementation {
            tool_name: duplicate,
            components,
        }] if duplicate == &tool_name && components.len() == 2
    ));
}

#[test]
fn compile_tools_accumulates_binding_errors_for_duplicate_implementations() {
    let tool_name = ToolName::try_from("grep").unwrap();
    let metadata = ToolDeploymentMetadata {
        definition: test_tool("grep"),
        configuration: test_tool_configuration(invalid_declaration_binding()),
        components: BTreeSet::new(),
        agents: BTreeSet::from([AgentTypeName("MissingAgent".to_string())]),
    };
    let first = test_tool_component(
        "tools-a",
        BTreeMap::from([(tool_name.clone(), metadata.clone())]),
    );
    let second = test_tool_component("tools-b", BTreeMap::from([(tool_name, metadata)]));
    let context = DeploymentContext {
        environment: test_environment(),
        executable_revisions: test_executable_revisions(&[&first, &second]),
        components: BTreeMap::from([
            (first.component_name.clone(), first),
            (second.component_name.clone(), second),
        ]),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types: HashMap::new(),
    };
    let mut errors = Vec::new();
    let compiled = context.compile_tools(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &mut errors,
        &mut Vec::new(),
    );
    assert!(compiled.registered_tools.is_empty());
    assert!(compiled.agent_tool_bindings.is_empty());
    assert!(errors.iter().any(|error| matches!(
        error,
        DeployValidationError::DuplicateToolImplementation { .. }
    )));
    assert!(
        errors
            .iter()
            .any(|error| matches!(error, DeployValidationError::ToolBindingUnknownAgent { .. }))
    );
    assert!(errors.iter().any(|error| matches!(
        error,
        DeployValidationError::ToolBindingVersionMismatch { .. }
    )));
    assert!(errors.iter().any(|error| matches!(
        error,
        DeployValidationError::ToolBindingAccountMismatch { .. }
    )));
    assert!(errors.iter().any(|error| matches!(
        error,
        DeployValidationError::ToolBindingParametersMustBeObject { .. }
    )));
}

#[test]
fn compile_tools_keeps_distinct_declarations_of_one_local_source() {
    let (agent_name, agent) = test_registered_agent_type("AgentA");
    let first_name = ToolName::try_from("search-a").unwrap();
    let second_name = ToolName::try_from("search-b").unwrap();
    let definition = test_tool("grep");
    let mut first = test_tool_configuration(ToolBindingInput {
        parameters: NormalizedJsonValue::new(json!({"root": "/a"})),
        ..ToolBindingInput::default()
    });
    first.provision.config = NormalizedJsonValue::new(json!({"level": "info"}));
    first.initial_permissions = serde_json::from_value(json!({
        "lowerBound": {"positive": ["filesystem(?agent) @ * : read : /a/**"], "negative": []},
        "upperBound": {"positive": [], "negative": []}
    }))
    .unwrap();
    let mut second = test_tool_configuration(ToolBindingInput {
        parameters: NormalizedJsonValue::new(json!({"root": "/b"})),
        ..ToolBindingInput::default()
    });
    second.provision.config = NormalizedJsonValue::new(json!({"level": "debug"}));
    let metadata = |configuration| ToolDeploymentMetadata {
        definition: definition.clone(),
        configuration,
        components: BTreeSet::new(),
        agents: BTreeSet::from([agent_name.clone()]),
    };
    let component = test_tool_component(
        "tools",
        BTreeMap::from([
            (
                first_name.clone(),
                ToolDeploymentMetadata {
                    components: BTreeSet::from([ComponentName("tools".to_string())]),
                    ..metadata(first.clone())
                },
            ),
            (second_name.clone(), metadata(second.clone())),
        ]),
    );
    let context = DeploymentContext {
        environment: test_environment(),
        executable_revisions: test_executable_revisions(&[&component]),
        components: BTreeMap::from([(component.component_name.clone(), component)]),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types: HashMap::from([(agent_name, agent)]),
    };
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    let compiled = context.compile_tools(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &mut errors,
        &mut warnings,
    );

    assert!(errors.is_empty(), "{errors:?}");
    assert!(warnings.is_empty());
    let registrations = compiled
        .registered_tools
        .iter()
        .map(|tool| (tool.name.clone(), tool))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(registrations.len(), 2);
    first.tools = BTreeSet::from([first_name.clone()]);
    second.tools = BTreeSet::from([first_name.clone()]);
    assert_eq!(registrations[&first_name].configuration, first);
    assert_eq!(registrations[&second_name].configuration, second);
    assert_eq!(
        registrations[&first_name].source,
        registrations[&second_name].source
    );
    assert_eq!(
        registrations[&first_name].metadata_digest,
        registrations[&second_name].metadata_digest
    );
    assert_eq!(registrations[&first_name].definition, definition);
    assert_eq!(registrations[&second_name].definition, definition);
    let bindings = compiled
        .agent_tool_bindings
        .iter()
        .map(|binding| (binding.tool_name.clone(), binding.parameters.clone()))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(bindings[&first_name], first.binding.parameters);
    assert_eq!(bindings[&second_name], second.binding.parameters);
}

#[test]
fn compile_tools_preserves_local_alias_identity_and_original_definition() {
    let tool_name = ToolName::try_from("grep").unwrap();
    let component = test_tool_component(
        "tools",
        BTreeMap::from([(
            tool_name.clone(),
            ToolDeploymentMetadata {
                definition: test_tool("git"),
                configuration: test_tool_configuration(ToolBindingInput::default()),
                components: BTreeSet::from([ComponentName("tools".to_string())]),
                agents: BTreeSet::new(),
            },
        )]),
    );
    let context = DeploymentContext {
        environment: test_environment(),
        executable_revisions: test_executable_revisions(&[&component]),
        components: BTreeMap::from([(component.component_name.clone(), component)]),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types: HashMap::new(),
    };
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    let compiled = context.compile_tools(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &mut errors,
        &mut warnings,
    );

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(compiled.registered_tools.len(), 1);
    assert_eq!(compiled.registered_tools[0].name, tool_name);
    assert_eq!(compiled.registered_tools[0].definition, test_tool("git"));
    assert_eq!(compiled.agent_tool_bindings.len(), 1);
    assert_eq!(compiled.agent_tool_bindings[0].tool_name, tool_name);
}

#[test]
fn compile_tools_normalizes_shared_revealable_scope_before_owner_projection() {
    let readable_path = CanonicalAgentSecretPath(vec!["readable".to_string()]);
    let dropped_path = CanonicalAgentSecretPath(vec!["dropped".to_string()]);
    let input = ToolBindingInput {
        version: None,
        parameters: NormalizedJsonValue::new(json!({
            "nested": { "declaration": true }
        })),
        account: None,
        config_keys_readable: Default::default(),
        secret_keys_readable: SecretKeyScope::Keys(BTreeSet::from([readable_path.clone()])),
        secret_keys_revealable: SecretKeyScope::Keys(BTreeSet::from([
            readable_path.clone(),
            dropped_path,
        ])),
        ..ToolBindingInput::default()
    };
    let (agent_a_name, agent_a) = test_registered_agent_type("AgentA");
    let (agent_b_name, agent_b) = test_registered_agent_type("AgentB");
    let component = test_tool_component(
        "tools",
        BTreeMap::from([(
            ToolName::try_from("grep").unwrap(),
            ToolDeploymentMetadata {
                definition: test_tool("grep"),
                configuration: test_tool_configuration(input.clone()),
                components: BTreeSet::from([ComponentName("tools".to_string())]),
                agents: BTreeSet::from([agent_a_name.clone(), agent_b_name.clone()]),
            },
        )]),
    );
    let context = DeploymentContext {
        environment: test_environment(),
        executable_revisions: test_executable_revisions(&[&component]),
        components: BTreeMap::from([(component.component_name.clone(), component)]),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types: HashMap::from([(agent_a_name, agent_a), (agent_b_name, agent_b)]),
    };
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    let compiled = context.compile_tools(
        golem_common::model::deployment::DeploymentRevision::INITIAL,
        &mut errors,
        &mut warnings,
    );

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(compiled.registered_tools.len(), 1);
    let normalized = &compiled.registered_tools[0].configuration.binding;
    assert_eq!(normalized.parameters, input.parameters);
    assert_eq!(
        normalized.secret_keys_readable,
        SecretKeyScope::Keys(BTreeSet::from([readable_path.clone()]))
    );
    assert_eq!(
        normalized.secret_keys_revealable,
        SecretKeyScope::Keys(BTreeSet::from([readable_path]))
    );
    assert_eq!(compiled.agent_tool_bindings.len(), 3);
    for binding in compiled.agent_tool_bindings {
        assert_eq!(binding.parameters, normalized.parameters);
        assert_eq!(
            binding.secret_keys_readable,
            normalized.secret_keys_readable
        );
        assert_eq!(
            binding.secret_keys_revealable,
            normalized.secret_keys_revealable
        );
        assert_eq!(
            binding.config_keys_readable,
            normalized.config_keys_readable
        );
        assert_eq!(binding.filesystem_access, normalized.filesystem_access);
    }
}

#[test]
fn secret_default_plaintext_value_is_parsed_against_secret_inner_type() {
    let path = CanonicalAgentSecretPath(vec!["apiKey".to_string()]);
    let default = DeploymentAgentSecretDefault {
        path: AgentSecretPath(vec!["apiKey".to_string()]),
        secret_value: json!("s3cr3t"),
    };
    let schema = SchemaGraph::anonymous(SchemaType::secret(SecretSpec {
        inner: Box::new(SchemaType::string()),
        category: None,
    }));
    let schema = stored_agent_secret_schema(&path, &schema, &schema.root)
        .expect("secret<T> config declarations should be accepted");

    let parsed = parse_default_secret_value(&path, Some(&&default), &schema)
        .expect("plaintext defaults for secret<T> should be parsed as T");

    assert_eq!(parsed, Some(SchemaValue::String("s3cr3t".to_string())));
}

#[test]
fn optional_secret_default_plaintext_value_is_parsed_against_secret_inner_type() {
    let path = CanonicalAgentSecretPath(vec!["apiKey".to_string()]);
    let default = DeploymentAgentSecretDefault {
        path: AgentSecretPath(vec!["apiKey".to_string()]),
        secret_value: json!("s3cr3t"),
    };
    let schema = SchemaGraph::anonymous(SchemaType::option(SchemaType::secret(SecretSpec {
        inner: Box::new(SchemaType::string()),
        category: None,
    })));
    let schema = stored_agent_secret_schema(&path, &schema, &schema.root)
        .expect("option<secret<T>> config declarations should be accepted");

    let parsed = parse_default_secret_value(&path, Some(&&default), &schema)
        .expect("plaintext defaults for option<secret<T>> should be parsed as T");

    assert_eq!(parsed, Some(SchemaValue::String("s3cr3t".to_string())));
}

#[test]
fn non_secret_config_declaration_is_rejected() {
    let agent_type_name = AgentTypeName("vault".to_string());
    let config_path = vec!["apiKey".to_string()];
    let agent_type = agent_type_with_secret_config(
        agent_type_name.clone(),
        config_path.clone(),
        SchemaType::string(),
    );
    let mut registered_agent_types = HashMap::new();
    registered_agent_types.insert(
        agent_type_name,
        InProgressDeployedRegisteredAgentType {
            agent_type,
            implemented_by: test_implementer(),
            webhook_domain_and_segments: None,
        },
    );
    let context = DeploymentContext {
        environment: test_environment(),
        executable_revisions: BTreeMap::new(),
        components: BTreeMap::new(),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types,
    };
    let mut errors = Vec::new();

    let (creations, updates, replacements) = context.deployment_agent_secret_creations_and_updates(
        Vec::new(),
        Vec::new(),
        false,
        &mut errors,
    );

    assert!(creations.is_empty());
    assert!(updates.is_empty());
    assert!(replacements.is_empty());
    assert_eq!(
        errors,
        vec![DeployValidationError::AgentSecretInvalidConfigType {
            path: CanonicalAgentSecretPath::from_segments(&config_path),
        }]
    );
}

#[test]
fn nested_secret_payload_config_declaration_is_rejected() {
    let path = CanonicalAgentSecretPath(vec!["apiKey".to_string()]);
    let schema = SchemaGraph::anonymous(SchemaType::secret(SecretSpec {
        inner: Box::new(SchemaType::secret(SecretSpec {
            inner: Box::new(SchemaType::string()),
            category: None,
        })),
        category: None,
    }));

    let result = stored_agent_secret_schema(&path, &schema, &schema.root);

    assert_eq!(
        result,
        Err(DeployValidationError::AgentSecretInvalidConfigType { path })
    );
}

#[test]
fn nested_quota_token_payload_config_declaration_is_rejected() {
    let path = CanonicalAgentSecretPath(vec!["quota".to_string()]);
    let schema = SchemaGraph::anonymous(SchemaType::option(SchemaType::secret(SecretSpec {
        inner: Box::new(SchemaType::quota_token(QuotaTokenSpec {
            resource_name: Some("credits".to_string()),
        })),
        category: None,
    })));

    let result = stored_agent_secret_schema(&path, &schema, &schema.root);

    assert_eq!(
        result,
        Err(DeployValidationError::AgentSecretInvalidConfigType { path })
    );
}

#[test]
fn referenced_secret_declaration_projects_away_outer_secret_def() {
    let path = CanonicalAgentSecretPath(vec!["apiKey".to_string()]);
    let outer_id = TypeId::new("api-key-secret");
    let inner_id = TypeId::new("api-key-inner");
    let schema = SchemaGraph {
        defs: vec![
            SchemaTypeDef {
                id: outer_id.clone(),
                name: None,
                body: SchemaType::secret(SecretSpec {
                    inner: Box::new(SchemaType::ref_to(inner_id.clone())),
                    category: None,
                }),
            },
            SchemaTypeDef {
                id: inner_id.clone(),
                name: None,
                body: SchemaType::string(),
            },
        ],
        root: SchemaType::string(),
    };

    let stored_schema = stored_agent_secret_schema(&path, &schema, &SchemaType::ref_to(outer_id))
        .expect("ref to secret<T> should be accepted and stored as plaintext T");

    assert!(matches!(stored_schema.root, SchemaType::Ref { .. }));
    assert_eq!(stored_schema.defs.len(), 1);
    assert_eq!(stored_schema.defs[0].id, inner_id);
    assert!(matches!(
        stored_schema.defs[0].body,
        SchemaType::String { .. }
    ));
}

#[test]
fn missing_secret_is_rejected_if_any_declaration_requires_it() {
    let name = AgentTypeName("vault".into());
    let path = vec!["api_key".into()];
    let required = SchemaType::secret(SecretSpec {
        inner: Box::new(SchemaType::string()),
        category: None,
    });
    let optional = SchemaType::option(required.clone());
    for types in [
        vec![optional.clone()],
        vec![optional.clone(), required.clone()],
        vec![required.clone(), optional.clone()],
    ] {
        let must_exist = types.len() > 1;
        let mut agent_type =
            agent_type_with_secret_config(name.clone(), path.clone(), optional.clone());
        let declaration = agent_type.config[0].clone();
        agent_type.config = types
            .into_iter()
            .map(|value_type| {
                let mut declaration = declaration.clone();
                declaration.value_type = value_type;
                declaration
            })
            .collect();
        let context = DeploymentContext {
            environment: test_environment(),
            executable_revisions: BTreeMap::new(),
            components: BTreeMap::new(),
            http_api_deployments: BTreeMap::new(),
            mcp_deployments: BTreeMap::new(),
            registered_agent_types: HashMap::from([(
                name.clone(),
                InProgressDeployedRegisteredAgentType {
                    agent_type,
                    implemented_by: test_implementer(),
                    webhook_domain_and_segments: None,
                },
            )]),
        };
        let mut errors = Vec::new();
        let (creations, updates, replacements) = context
            .deployment_agent_secret_creations_and_updates(
                Vec::new(),
                Vec::new(),
                false,
                &mut errors,
            );
        assert!(creations.is_empty() && updates.is_empty() && replacements.is_empty());
        if must_exist {
            assert_eq!(
                errors,
                vec![DeployValidationError::AgentSecretReferenceNotFound {
                    path: CanonicalAgentSecretPath(path.clone())
                }]
            );
        } else {
            assert!(errors.is_empty());
        }
    }
}

#[test]
fn optional_secret_default_creation_stores_plaintext_inner_schema_not_option_schema() {
    let agent_type_name = AgentTypeName("vault".to_string());
    let config_path = vec!["apiKey".to_string()];
    let agent_type = agent_type_with_secret_config(
        agent_type_name.clone(),
        config_path.clone(),
        SchemaType::option(SchemaType::secret(SecretSpec {
            inner: Box::new(SchemaType::string()),
            category: None,
        })),
    );
    let mut registered_agent_types = HashMap::new();
    registered_agent_types.insert(
        agent_type_name,
        InProgressDeployedRegisteredAgentType {
            agent_type,
            implemented_by: test_implementer(),
            webhook_domain_and_segments: None,
        },
    );
    let context = DeploymentContext {
        environment: test_environment(),
        executable_revisions: BTreeMap::new(),
        components: BTreeMap::new(),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types,
    };
    let default = DeploymentAgentSecretDefault {
        path: AgentSecretPath(config_path),
        secret_value: json!("s3cr3t"),
    };
    let mut errors = Vec::new();

    let (creations, updates, replacements) = context.deployment_agent_secret_creations_and_updates(
        Vec::new(),
        vec![default],
        false,
        &mut errors,
    );

    assert!(
        errors.is_empty(),
        "unexpected validation errors: {errors:?}"
    );
    assert_eq!(updates.len(), 0);
    assert_eq!(replacements.len(), 0);
    assert_eq!(creations.len(), 1);
    assert_eq!(
        creations[0].secret_value,
        Some(SchemaValue::String("s3cr3t".to_string()))
    );
    match creations[0]
        .secret_type
        .resolve_ref(&creations[0].secret_type.root)
        .unwrap()
    {
        SchemaType::String { .. } => {}
        other => {
            panic!("deployment-created agent secrets must be stored as plaintext T, not {other:?}")
        }
    }
}

#[test]
fn optional_secret_declaration_accepts_existing_stored_plaintext_schema() {
    let agent_type_name = AgentTypeName("vault".to_string());
    let config_path = vec!["apiKey".to_string()];
    let agent_type = agent_type_with_secret_config(
        agent_type_name.clone(),
        config_path.clone(),
        SchemaType::option(SchemaType::secret(SecretSpec {
            inner: Box::new(SchemaType::string()),
            category: None,
        })),
    );
    let mut registered_agent_types = HashMap::new();
    registered_agent_types.insert(
        agent_type_name,
        InProgressDeployedRegisteredAgentType {
            agent_type,
            implemented_by: test_implementer(),
            webhook_domain_and_segments: None,
        },
    );
    let context = DeploymentContext {
        environment: test_environment(),
        executable_revisions: BTreeMap::new(),
        components: BTreeMap::new(),
        http_api_deployments: BTreeMap::new(),
        mcp_deployments: BTreeMap::new(),
        registered_agent_types,
    };
    let existing_secret = stored_agent_secret(
        &config_path,
        SchemaGraph::anonymous(SchemaType::string()),
        Some(SchemaValue::String("already-set".to_string())),
    );
    let mut errors = Vec::new();

    let (creations, updates, replacements) = context.deployment_agent_secret_creations_and_updates(
        vec![existing_secret],
        Vec::new(),
        false,
        &mut errors,
    );

    assert!(
        errors.is_empty(),
        "option<secret<T>> declarations should accept existing stored plaintext T; got {errors:?}"
    );
    assert_eq!(creations.len(), 0);
    assert_eq!(updates.len(), 0);
    assert_eq!(replacements.len(), 0);
}

#[test]
fn oauth_secrets_are_never_filled_or_replaced_and_need_their_client_secret() {
    let string = || SchemaGraph::anonymous(SchemaType::string());
    let oauth_secret = |path: &str, client_secret: Option<&str>| AgentSecret {
        oauth: Some(AgentSecretOAuth {
            definition: OAuthDefinition {
                authorization_server: "https://login.example.com".into(),
                client_id: "client".into(),
                client_secret: client_secret.map(|path| SecretSelector { path: path.into() }),
                scopes: vec![],
                resource: "https://api.example.com".into(),
            },
            status: OAuthSecretStatus::PendingConsent,
            grant_generation: uuid::Uuid::new_v4(),
            access_expires_at: None,
            refusal: None,
        }),
        ..stored_agent_secret(&[path.to_string()], string(), None)
    };
    let plain_secret = |path: &str| stored_agent_secret(&[path.to_string()], string(), None);
    let default = |path: &str, value: serde_json::Value| DeploymentAgentSecretDefault {
        path: AgentSecretPath(vec![path.to_string()]),
        secret_value: value,
    };
    // Validates agents that use the given secrets, with replacement of incompatible ones on.
    let validate = |used: &[(&str, SchemaType)], stored, defaults| {
        let name = AgentTypeName("vault".into());
        let mut agent_type =
            agent_type_with_secret_config(name.clone(), vec![], SchemaType::string());
        let declaration = agent_type.config[0].clone();
        agent_type.config = used
            .iter()
            .map(|(path, inner)| AgentConfigDeclarationSchema {
                path: vec![path.to_string()],
                value_type: SchemaType::secret(SecretSpec {
                    inner: Box::new(inner.clone()),
                    category: None,
                }),
                ..declaration.clone()
            })
            .collect();
        let context = DeploymentContext {
            environment: test_environment(),
            executable_revisions: BTreeMap::new(),
            components: BTreeMap::new(),
            http_api_deployments: BTreeMap::new(),
            mcp_deployments: BTreeMap::new(),
            registered_agent_types: HashMap::from([(
                name,
                InProgressDeployedRegisteredAgentType {
                    agent_type,
                    implemented_by: test_implementer(),
                    webhook_domain_and_segments: None,
                },
            )]),
        };
        let mut errors = Vec::new();
        let (creations, updates, replacements) = context
            .deployment_agent_secret_creations_and_updates(stored, defaults, true, &mut errors);
        assert!(updates.is_empty());
        assert!(replacements.is_empty());
        (creations.len(), errors)
    };
    let missing =
        |path: &str, client_secret: &str| DeployValidationError::OAuthClientSecretNotFound {
            path: CanonicalAgentSecretPath(vec![path.to_string()]),
            client_secret: CanonicalAgentSecretPath(vec![client_secret.to_string()]),
        };
    let github = ("github", SchemaType::string());
    let only_github = [github.clone()];

    // A pending secret is accepted, and a default never becomes its value.
    let result = validate(
        &only_github,
        vec![oauth_secret("github", None)],
        vec![default("github", json!("s3cr3t"))],
    );
    assert_eq!(result, (0, vec![]));

    let (_, errors) = validate(
        &[("github", SchemaType::bool())],
        vec![oauth_secret("github", None)],
        vec![default("github", json!(true))],
    );
    assert!(matches!(
        &errors[..],
        [DeployValidationError::OAuthSecretNotCompatible { .. }]
    ));

    let github_with_client = || oauth_secret("github", Some("client"));
    let result = validate(&only_github, vec![github_with_client()], vec![]);
    assert_eq!(result, (0, vec![missing("github", "client")]));
    let stored = vec![github_with_client(), plain_secret("client")];
    assert_eq!(validate(&only_github, stored, vec![]), (0, vec![]));
    let chain = vec![github_with_client(), oauth_secret("client", Some("root"))];
    assert_eq!(
        validate(&only_github, chain.clone(), vec![]),
        (0, vec![missing("client", "root")])
    );
    // Both used secrets lead to the same missing client secret, which is reported once.
    let both = [github.clone(), ("client", SchemaType::string())];
    assert_eq!(
        validate(&both, chain, vec![]),
        (0, vec![missing("client", "root")])
    );

    // This deployment creates the client secret, because the agent uses it too.
    let result = validate(
        &[github, ("client", SchemaType::string())],
        vec![github_with_client()],
        vec![default("client", json!("s3cr3t"))],
    );
    assert_eq!(result, (1, vec![]));

    // No agent uses the secret, so it does not block the deployment.
    assert_eq!(
        validate(&[], vec![github_with_client()], vec![]),
        (0, vec![])
    );
}

#[test]
fn compile_mcp_checks_reserved_arguments_only_on_exported_commands() {
    let environment = test_environment();
    let mut definition = executable_test_tool("foo", "search");
    definition.commands.nodes[1]
        .body
        .as_mut()
        .unwrap()
        .options
        .push(golem_common::schema::tool::OptionSpec {
            long: "idempotency-key".to_string(),
            short: None,
            aliases: Vec::new(),
            doc: Doc::default(),
            value_name: None,
            shape: golem_common::schema::tool::OptionShape::Scalar(SchemaType::string()),
            default: None,
            required: false,
            env_var: None,
        });
    definition.commands.nodes[0]
        .subcommands
        .push(CommandIndex(2));
    definition.commands.nodes.push(CommandNode {
        name: "list".to_string(),
        ..definition.commands.nodes[1].clone()
    });
    definition.commands.nodes[2]
        .body
        .as_mut()
        .unwrap()
        .options
        .clear();
    let component = native_tool_component("owner", "foo", definition);
    let compile = |exclude: Option<Vec<String>>| {
        let deployment = mcp_deployment(
            environment.id,
            "reserved.example.com",
            BTreeMap::new(),
            BTreeMap::from([(
                ToolName::try_from("foo").unwrap(),
                McpDeploymentToolOptions {
                    security_scheme: None,
                    include: None,
                    exclude,
                },
            )]),
        );
        let context = DeploymentContext {
            environment: environment.clone(),
            executable_revisions: test_executable_revisions(&[&component]),
            components: BTreeMap::from([(component.component_name.clone(), component.clone())]),
            http_api_deployments: BTreeMap::new(),
            mcp_deployments: BTreeMap::from([(deployment.domain.clone(), deployment)]),
            registered_agent_types: HashMap::new(),
        };
        let mut errors = Vec::new();
        let tools = context.compile_tools(
            golem_common::model::deployment::DeploymentRevision::INITIAL,
            &mut errors,
            &mut Vec::new(),
        );
        let compiled = context.compile_mcp_deployments(
            AccountId::new(),
            golem_common::model::deployment::DeploymentRevision::INITIAL,
            &HashMap::new(),
            &tools,
            &test_mcp_declaration_chains(&context, &tools),
            &mut errors,
        );
        (compiled, errors)
    };

    let (_, errors) = compile(None);
    assert!(errors.iter().any(|e| matches!(e, DeployValidationError::McpDeploymentInvalidTool { error, .. } if error.contains("`foo search`") && error.contains("`idempotency-key`"))), "{errors:?}");

    let (compiled, errors) = compile(Some(vec!["search".to_string()]));
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(compiled[0].tools.len(), 1);
    assert_eq!(compiled[0].tools[0].mcp_name, "foo_list");
}

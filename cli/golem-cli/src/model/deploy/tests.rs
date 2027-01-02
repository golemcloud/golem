use super::*;
use golem_common::base_model::UntypedJsonBody;
use golem_common::base_model::retry_policy::{ApiNeverPolicy, ApiPredicateFalse};
use golem_common::base_model::retry_policy::{ApiPredicate, ApiRetryPolicy};
use golem_common::model::agent::CorsOptions;
use golem_common::model::agent_secret::{AgentSecretId, AgentSecretPath};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::quota::{
    EnforcementAction, ResourceCapacityLimit, ResourceDefinitionId, ResourceLimit, ResourceName,
};
use golem_common::model::retry_policy::{RetryPolicyId, RetryPolicyRevision};
use golem_common::schema::agent::{InputSchema, NamedField, OutputSchema};
use golem_common::schema::schema_type::SchemaType;
use golem_common::schema::{SchemaGraph, SchemaTypeDef, SchemaValue, TypeId};
use golem_schema::Empty;
use test_r::test;
use uuid::Uuid;

#[test]
fn deploy_preview_shows_processor_replacement_under_the_same_name() {
    let provision = |version: &str, grant_id: Uuid| diff::AgentTypeProvisionConfig {
        plugins_by_installation_name: BTreeMap::from([(
            "audit".into(),
            diff::PluginInstallation {
                installation_name: "audit".into(),
                name: "processor".into(),
                version: version.into(),
                grant_id: Some(grant_id),
                priority: 0,
                parameters: BTreeMap::from([(
                    "settings".into(),
                    serde_json::json!({ "token": "agent-installation-secret" }).to_string(),
                )]),
            },
        )]),
        env: BTreeMap::new(),
        config: BTreeMap::new(),
        files_by_path: BTreeMap::new(),
        initial_permissions: Default::default(),
    };
    for (version, grant_id) in [
        ("v1", Uuid::nil()),
        ("v2", Uuid::nil()),
        ("v2", Uuid::from_u128(1)),
    ] {
        let preview = serde_json::to_value(display_plugins(
            MaskingConfig::hide_secrets(),
            &provision(version, grant_id),
        ))
        .unwrap();
        let fingerprint = mask_secret_with_fingerprint(r#""agent-installation-secret""#);
        let settings = serde_json::json!({"token": fingerprint}).to_string();
        assert_eq!(
            preview,
            serde_json::json!({"audit": {"name": "processor", "version": version, "grantId": grant_id, "priority": 0, "parameters": {"settings": settings}}})
        );
    }
}

#[test]
fn deploy_display_preserves_agent_id_binding_and_create_route() {
    use golem_common::model::agent::{
        AgentIdBinding, AgentIdBindingDetails, SystemVariableSegment,
    };

    for create_route in [
        None,
        Some(vec![]),
        Some(vec![
            PathSegment::SystemVariable(SystemVariableSegment {
                value: golem_common::model::agent::SystemVariable::AgentType,
            }),
            PathSegment::Segment(golem_schema::http::PathSegment::Literal(
                golem_schema::http::LiteralSegment {
                    value: "create".into(),
                },
            )),
        ]),
    ] {
        for path in [false, true] {
            let details = AgentIdBindingDetails {
                name: "instance".into(),
            };
            let binding = if path {
                AgentIdBinding::Path(details)
            } else {
                AgentIdBinding::Query(details)
            };
            let mount = HttpMountDetails {
                path_prefix: vec![],
                auth_details: None,
                phantom_agent: false,
                agent_id_binding: Some(binding),
                create_route: create_route.clone(),
                cors_options: CorsOptions {
                    allowed_patterns: vec![],
                },
                webhook_suffix: vec![],
                static_bindings: vec![],
                filesystem_bindings: vec![],
                file_response_headers: vec![],
                openapi_provider_method: None,
            };
            let value = serde_json::to_value(display_http_mount(&mount)).unwrap();
            assert_eq!(
                value["agentIdBinding"],
                serde_json::json!({
                    "type": if path { "Path" } else { "Query" },
                    "name": "instance",
                })
            );
            assert_eq!(value["phantomAgent"], false);
            assert!(value.get("phantomIdBinding").is_none());
            match &create_route {
                None => assert!(value.get("createRoute").is_none()),
                Some(segments) if segments.is_empty() => assert_eq!(value["createRoute"], "/"),
                Some(_) => assert_eq!(value["createRoute"], "/{AgentType}/create"),
            }
            let unbound = HttpMountDetails {
                agent_id_binding: None,
                create_route: None,
                ..mount
            };
            let value = serde_json::to_value(display_http_mount(&unbound)).unwrap();
            assert!(value.get("agentIdBinding").is_none());
            assert!(value.get("createRoute").is_none());
            assert!(value.get("phantomIdBinding").is_none());
        }
    }
}

#[test]
fn mcp_import_only_yaml_diff_preserves_configuration_and_hides_credentials() {
    use golem_common::model::diff::Diffable;
    use golem_common::model::mcp_import::{McpImportAuthInput, McpImportDeployment};

    let input = McpImportDeployment {
        url: "https://upstream.example/mcp".into(),
        auth: Some(McpImportAuthInput {
            bearer: Some("private-test-token".into()),
            basic: None,
        }),
        security_scheme: None,
        prefix: Some("upstream".into()),
        include: None,
        exclude: None,
        version: None,
        initial_card: None,
    };
    let (descriptor, _) = input.into_parts(EnvironmentId::new()).unwrap();
    let deployment = diff::Deployment {
        mcp_imports: BTreeMap::from([("0".into(), descriptor.clone().into())]),
        ..Default::default()
    };
    let empty = diff::Deployment::default();
    let diff = deployment.diff_with_current(&empty).unwrap().unwrap();
    let agent_types = HashMap::new();
    let display = |deployment| {
        DeploymentDisplay::from_context(DeploymentDisplayContext {
            masking: MaskingConfig::hide_secrets(),
            mode: DeploymentDisplayMode::ChangedOnly,
            deployment,
            diff: &diff,
            agent_types_by_component: &agent_types,
        })
        .unwrap()
    };
    let full = display(&deployment);
    let yaml = full
        .unified_yaml_diff_with_current(&display(&empty))
        .unwrap();
    assert!(yaml.contains("mcpImports"));
    assert!(yaml.contains("https://upstream.example/mcp"));
    assert!(!yaml.contains("private-test-token"));
    let hash_only = diff::Deployment {
        mcp_imports: BTreeMap::from([(
            "0".into(),
            diff::HashOf::from_hash(descriptor.hash().unwrap()),
        )]),
        ..Default::default()
    };
    assert!(
        display(&hash_only)
            .to_yaml_for_diff()
            .unwrap()
            .contains("mcpImports")
    );
    assert!(
        display(&empty)
            .unified_yaml_diff_with_current(&full)
            .unwrap()
            .contains("-mcpImports")
    );
}

fn schema_str() -> SchemaType {
    SchemaType::string()
}

fn http_method(input: SchemaType, output: OutputSchema) -> AgentMethodSchema {
    AgentMethodSchema {
        name: "exchange".to_string(),
        description: String::new(),
        prompt_hint: None,
        input_schema: InputSchema::parameters([NamedField::user_supplied("input", input)]),
        output_schema: output,
        http_endpoint: vec![HttpEndpointDetails {
            http_method: HttpMethod::Method(golem_schema::http::HttpMethod::Post(Empty {})),
            path_suffix: vec![],
            header_vars: vec![],
            query_vars: vec![],
            auth_details: None,
            cors_options: CorsOptions {
                allowed_patterns: vec![],
            },
            mode: None,
            durable_streams: None,
        }],
        read_only: None,
    }
}

fn route_mode_diff(graph: &SchemaGraph, stream_method: &AgentMethodSchema) -> String {
    let rest_method = http_method(SchemaType::string(), OutputSchema::Unit);
    let current = display_method(&SourceLanguage::TypeScript, graph, &rest_method);
    let new = display_method(&SourceLanguage::TypeScript, graph, stream_method);

    diff::unified_diff(
        serde_yaml::to_string(&current).unwrap(),
        serde_yaml::to_string(&new).unwrap(),
    )
}

#[test]
fn deploy_diff_http_route_mode_tracks_method_streams() {
    let empty_graph = SchemaGraph::empty();
    let rest = display_method(
        &SourceLanguage::TypeScript,
        &empty_graph,
        &http_method(SchemaType::string(), OutputSchema::Unit),
    );
    assert_eq!(rest.http[0].route_mode, "Rest");

    let input_stream = http_method(
        SchemaType::stream(Some(SchemaType::string())),
        OutputSchema::Unit,
    );
    let output_stream = http_method(
        SchemaType::string(),
        OutputSchema::Single(Box::new(SchemaType::stream(Some(SchemaType::u8())))),
    );
    let ref_graph = SchemaGraph {
        defs: vec![SchemaTypeDef {
            id: TypeId::new("StreamRef"),
            name: None,
            body: SchemaType::stream(Some(SchemaType::u64())),
        }],
        root: SchemaType::record(vec![]),
    };
    let referenced_stream = http_method(
        SchemaType::ref_to(TypeId::new("StreamRef")),
        OutputSchema::Unit,
    );

    for (graph, method) in [
        (&empty_graph, &input_stream),
        (&empty_graph, &output_stream),
        (&ref_graph, &referenced_stream),
    ] {
        let rendered = display_method(&SourceLanguage::TypeScript, graph, method);
        assert_eq!(rendered.http[0].route_mode, "DurableStreams");

        let route_mode_change = route_mode_diff(graph, method);
        assert!(route_mode_change.contains("-  routeMode: Rest"));
        assert!(route_mode_change.contains("+  routeMode: DurableStreams"));
    }

    // Each endpoint of a method shows its own mode.
    let mut sse = output_stream.clone();
    sse.http_endpoint.push(HttpEndpointDetails {
        mode: Some(golem_schema::http::HttpRouteMode::Sse),
        ..sse.http_endpoint[0].clone()
    });
    let rendered = display_method(&SourceLanguage::TypeScript, &empty_graph, &sse);
    assert_eq!(rendered.http[0].route_mode, "DurableStreams");
    assert_eq!(rendered.http[1].route_mode, "Sse");
}

fn secret_dto(
    path: &[&str],
    secret_type: SchemaGraph,
    value: Option<SchemaValue>,
) -> AgentSecretDto {
    AgentSecretDto {
        id: AgentSecretId(Uuid::nil()),
        environment_id: EnvironmentId(Uuid::nil()),
        path: CanonicalAgentSecretPath::from_segments(
            &path.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        ),
        revision: serde_json::from_value(serde_json::json!(0)).unwrap(),
        secret_type,
        has_value: value.is_some(),
        destinations: Vec::new(),
        oauth: None,
    }
}

fn retry_policy(name: &str, priority: u32) -> RetryPolicyDto {
    RetryPolicyDto {
        id: RetryPolicyId(Uuid::nil()),
        environment_id: EnvironmentId(Uuid::nil()),
        name: name.to_string(),
        revision: RetryPolicyRevision::INITIAL,
        priority,
        predicate: UntypedJsonBody(
            serde_json::to_value(ApiPredicate::False(ApiPredicateFalse {})).unwrap(),
        ),
        policy: UntypedJsonBody(
            serde_json::to_value(ApiRetryPolicy::Never(ApiNeverPolicy {})).unwrap(),
        ),
    }
}

fn resource(name: &str, limit_value: u64) -> ResourceDefinition {
    ResourceDefinition {
        id: ResourceDefinitionId(Uuid::nil()),
        revision: serde_json::from_value(serde_json::json!(0)).unwrap(),
        environment_id: EnvironmentId(Uuid::nil()),
        name: ResourceName(name.to_string()),
        limit: ResourceLimit::Capacity(ResourceCapacityLimit { value: limit_value }),
        enforcement_action: EnforcementAction::Reject,
        unit: "unit".to_string(),
        units: "units".to_string(),
    }
}

fn resource_creation(name: &str, limit_value: u64) -> ResourceDefinitionCreation {
    ResourceDefinitionCreation {
        name: ResourceName(name.to_string()),
        limit: ResourceLimit::Capacity(ResourceCapacityLimit { value: limit_value }),
        enforcement_action: EnforcementAction::Reject,
        unit: "unit".to_string(),
        units: "units".to_string(),
    }
}

#[test]
fn tool_publication_plan_distinguishes_work_and_conflicts() {
    let entry = |action| ToolPublicationPlanEntry {
        action,
        name: "example".to_string(),
        version: "1.0.0".to_string(),
        reason: None,
    };

    assert!(
        !ToolPublicationPlan::new(
            BTreeSet::new(),
            vec![entry(ToolPublicationPlanAction::NoChange)]
        )
        .has_work()
    );
    assert!(
        ToolPublicationPlan::new(
            BTreeSet::new(),
            vec![entry(ToolPublicationPlanAction::Publish)]
        )
        .has_work()
    );
    assert!(
        ToolPublicationPlan::new(
            BTreeSet::new(),
            vec![entry(ToolPublicationPlanAction::Conflict)]
        )
        .has_conflicts()
    );
}

#[test]
fn environment_setup_secret_type_rendering_matches_between_manifest_and_environment() {
    let mut secret_types = BTreeMap::new();
    secret_types.insert(
        CanonicalAgentSecretPath(vec!["superSecret".into()]),
        schema_str(),
    );

    let plan = build_environment_setup_plan(
        MaskingConfig::hide_secrets(),
        vec![DeploymentAgentSecretDefault {
            path: AgentSecretPath(vec!["superSecret".to_string()]),
            secret_value: serde_json::json!("same-value"),
        }],
        Vec::new(),
        Vec::new(),
        vec![secret_dto(
            &["superSecret"],
            SchemaGraph::anonymous(SchemaType::string()),
            Some(SchemaValue::String("same-value".to_string())),
        )],
        Vec::new(),
        Vec::new(),
        &secret_types,
        &BTreeMap::new(),
        &SourceLanguage::TypeScript,
    )
    .unwrap();

    assert!(
        plan.display
            .skipped_already_exists
            .secret_values
            .contains("superSecret")
    );
}

#[test]
fn environment_setup_classifies_secret_create_and_skip_existing() {
    let mut secret_types = BTreeMap::new();
    secret_types.insert(
        CanonicalAgentSecretPath(vec!["createSecret".into()]),
        schema_str(),
    );
    secret_types.insert(
        CanonicalAgentSecretPath(vec!["existingSecret".into()]),
        schema_str(),
    );

    let plan = build_environment_setup_plan(
        MaskingConfig::hide_secrets(),
        vec![
            DeploymentAgentSecretDefault {
                path: AgentSecretPath(vec!["createSecret".to_string()]),
                secret_value: serde_json::json!("create"),
            },
            DeploymentAgentSecretDefault {
                path: AgentSecretPath(vec!["existingSecret".to_string()]),
                secret_value: serde_json::json!("manifest"),
            },
        ],
        Vec::new(),
        Vec::new(),
        vec![secret_dto(
            &["existingSecret"],
            SchemaGraph::anonymous(SchemaType::string()),
            Some(SchemaValue::String("env".to_string())),
        )],
        Vec::new(),
        Vec::new(),
        &secret_types,
        &BTreeMap::new(),
        &SourceLanguage::TypeScript,
    )
    .unwrap();

    assert!(
        plan.display
            .to_be_applied
            .secret_values
            .contains_key("createSecret")
    );
    assert!(
        plan.display
            .skipped_already_exists
            .secret_values
            .contains("existingSecret")
    );
}

#[test]
fn environment_setup_sends_secret_defaults_only_when_needed() {
    let secret_default = |name: &str| DeploymentAgentSecretDefault {
        path: AgentSecretPath(vec![name.to_string()]),
        secret_value: serde_json::json!(format!("{{{{ {name} }}}}")),
    };
    let string_schema = SchemaGraph::anonymous(SchemaType::string());
    let secret_value_schemas = ["missing", "withoutValue", "compatible", "incompatible"]
        .into_iter()
        .map(|name| {
            (
                CanonicalAgentSecretPath(vec![name.into()]),
                string_schema.clone(),
            )
        })
        .collect::<BTreeMap<_, _>>();

    let plan = build_environment_setup_plan(
        MaskingConfig::hide_secrets(),
        vec![
            secret_default("missing"),
            secret_default("withoutValue"),
            secret_default("compatible"),
            secret_default("incompatible"),
        ],
        Vec::new(),
        Vec::new(),
        vec![
            secret_dto(&["withoutValue"], string_schema.clone(), None),
            secret_dto(
                &["compatible"],
                string_schema.clone(),
                Some(SchemaValue::String(String::new())),
            ),
            secret_dto(
                &["incompatible"],
                SchemaGraph::anonymous(SchemaType::u32()),
                Some(SchemaValue::U32(1)),
            ),
        ],
        Vec::new(),
        Vec::new(),
        &BTreeMap::new(),
        &secret_value_schemas,
        &SourceLanguage::TypeScript,
    )
    .unwrap();

    assert_eq!(
        plan.agent_secret_defaults,
        vec![secret_default("missing"), secret_default("withoutValue")]
    );
    assert_eq!(
        plan.replaceable_agent_secret_defaults,
        vec![secret_default("incompatible")]
    );
    assert_eq!(
        plan.display
            .to_be_applied
            .secret_values
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        vec!["missing".to_string(), "withoutValue".to_string()]
    );
    assert_eq!(
        plan.display.skipped_already_exists.secret_values,
        BTreeSet::from(["compatible".to_string(), "incompatible".to_string()])
    );
}

#[test]
fn environment_setup_classifies_retry_policies_and_resources() {
    let plan = build_environment_setup_plan(
        MaskingConfig::hide_secrets(),
        Vec::new(),
        vec![
            DeploymentRetryPolicyDefault {
                name: "create-policy".to_string(),
                priority: 1,
                predicate: ApiPredicate::False(ApiPredicateFalse {}),
                policy: ApiRetryPolicy::Never(ApiNeverPolicy {}),
            },
            DeploymentRetryPolicyDefault {
                name: "existing-policy".to_string(),
                priority: 2,
                predicate: ApiPredicate::False(ApiPredicateFalse {}),
                policy: ApiRetryPolicy::Never(ApiNeverPolicy {}),
            },
        ],
        vec![
            resource_creation("create-resource", 1),
            resource_creation("existing-resource", 2),
        ],
        Vec::new(),
        vec![retry_policy("existing-policy", 999)],
        vec![resource("existing-resource", 999)],
        &BTreeMap::new(),
        &BTreeMap::new(),
        &SourceLanguage::TypeScript,
    )
    .unwrap();

    assert!(
        plan.display
            .to_be_applied
            .retry_policies
            .contains_key("create-policy")
    );
    assert!(
        plan.display
            .skipped_already_exists
            .retry_policies
            .contains("existing-policy")
    );

    assert!(
        plan.display
            .to_be_applied
            .resources
            .contains_key("create-resource")
    );
    assert!(
        plan.display
            .skipped_already_exists
            .resources
            .contains("existing-resource")
    );
}

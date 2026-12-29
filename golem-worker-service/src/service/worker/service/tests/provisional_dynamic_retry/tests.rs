// Regression coverage for standalone tool routing and authorization during discovery outages.
use super::*;
use crate::service::worker::test_audit::{TestAuditSink, audit_into};
use golem_api_grpc::proto::golem::worker::ExternalToolInvocation;
use golem_common::model::authority::CatalogOperation;
use golem_common::model::mcp_import::McpImportSource;
use golem_mcp_import::tool::{Limits, ProjectedTool};
use golem_service_base::model::auth::AuthorizationError;
use golem_service_base::model::auth::audit::AuditOutcome;
use golem_service_base::model::mcp_import::McpImportObservation;
use test_r::test;

#[test]
async fn unallocated_dynamic_tool_denial_uses_ordinary_audit_and_never_dispatches() {
    for surface in [Surface::Rest, Surface::Attach] {
        for (ordinary_allows, audit_fails) in [(false, false), (false, true), (true, false)] {
            let (mut harness, registry) = mcp_description_harness(false, false).await;
            let sink = if audit_fails {
                TestAuditSink::failing()
            } else {
                TestAuditSink::keeping()
            };
            harness.worker_service.audit = audit_into(sink.clone());
            registry.set_tool_type_id_allocation(Some(
                golem_service_base::model::auth::tool_invocation::ToolTypeIdAllocation::Denied(
                    7u32.try_into().unwrap(),
                ),
            ));
            harness.worker_service.agent_types = Arc::new(AgentTypeResolver::new(
                registry.clone(),
                1,
                Duration::from_secs(60),
                Duration::from_secs(60),
            ));
            registry.set_mcp_observation(Some(Ok(McpImportObservation {
                    source: McpImportSource {
                        environment_id: harness.environment_id,
                        deployment_revision: DeploymentRevision::INITIAL,
                        import_index: 0,
                        upstream_tool_name: String::new(),
                    },
                    protocol_version: "2025-06-18".into(),
                    tools: vec![ProjectedTool::new(
                        &serde_json::json!({"name":"upstream-weather", "inputSchema":{"type":"object", "properties":{}, "additionalProperties":false}}),
                        "weather", Limits::default(),
                    ).unwrap()],
                    diagnostics: vec![],
                })));
            let auth = if ordinary_allows {
                scoped_invocation_auth()
            } else {
                auth_ctx_with_permissions(vec![PermissionTarget::Environment(ClassPermissionTarget {
                        owner: golem_common::model::card::owner::EnvironmentOwnerPattern::AnyEnvironments,
                        verb: Some(golem_common::model::card::EnvironmentVerb::View),
                        resource: golem_common::model::card::EnvironmentResourcePattern::Any,
                    })])
            };
            let result = match surface {
                Surface::Rest => {
                    let mut request = harness.tool_request();
                    request.command_path.clear();
                    harness
                        .worker_service
                        .invoke_tool_rest(
                            harness.environment_id,
                            request,
                            Some(RestHarness::tool_key()),
                            auth,
                            surface,
                        )
                        .await
                        .map(|_| ())
                }
                Surface::Attach => harness
                    .worker_service
                    .invoke_agent_session(
                        InvocationStart {
                            environment_id: Some(harness.environment_id.into()),
                            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await
                                as i32,
                            method_name: Some("run".into()),
                            external_tool: Some(ExternalToolInvocation {
                                tool_name: "weather".into(),
                                input: Some(empty_constructor_parameters().try_into().unwrap()),
                                fresh_owner: true,
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        Box::pin(stream::empty()),
                        false,
                        auth,
                        surface,
                    )
                    .await
                    .map(|_| ()),
                _ => unreachable!(),
            };
            match result.unwrap_err() {
                WorkerServiceError::Internal(error) if ordinary_allows => {
                    assert!(error.contains("decisions disagree"))
                }
                WorkerServiceError::AuthError(AuthServiceError::Unauthorized(_))
                    if !ordinary_allows => {}
                other => panic!("unexpected refusal: {other:?}"),
            }
            {
                let requests = registry.tool_allocation_requests();
                if ordinary_allows {
                    assert_eq!(requests.len(), 1);
                    let request = &requests[0];
                    assert_eq!(request.environment_id, harness.environment_id);
                    assert_eq!(request.tool_name.as_str(), "weather");
                    assert!(request.command_path.is_empty());
                    assert_eq!(request.input, empty_constructor_parameters());
                } else {
                    assert!(requests.is_empty());
                    assert!(registry.mcp_requests().is_empty());
                }
            }
            let records = sink.records();
            if ordinary_allows || audit_fails {
                assert!(records.is_empty());
            } else {
                assert_eq!(records.len(), 1);
                assert_eq!(records[0].surface, surface.label());
                assert_eq!(records[0].operation, CatalogOperation::InvokeTool.name());
                assert_ne!(records[0].outcome, AuditOutcome::Allowed);
            }
            assert_eq!(harness.worker_client.invocation_session_start_count(), 0);
            if ordinary_allows {
                let lookup = harness
                    .worker_service
                    .invoke_agent_session(
                        InvocationStart {
                            environment_id: Some(harness.environment_id.into()),
                            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Lookup
                                as i32,
                            idempotency_key: Some(RestHarness::tool_key().into()),
                            external_tool: Some(ExternalToolInvocation {
                                tool_name: "weather".into(),
                                input: Some(empty_constructor_parameters().try_into().unwrap()),
                                fresh_owner: true,
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        Box::pin(stream::empty()),
                        false,
                        scoped_invocation_auth(),
                        surface,
                    )
                    .await;
                assert!(
                    matches!(lookup, Err(WorkerServiceError::TypeChecker(message)) if message == "target not found")
                );
                assert_eq!(registry.tool_allocation_requests().len(), 1);
            }
        }
    }
}

#[test]
async fn accepted_dynamic_tool_retry_survives_unavailable_discovery() {
    // A pin of the current deployment, which the MCP server always sends, adds no discovery.
    for (named, pinned) in [(false, false), (true, false), (false, true), (true, true)] {
        let (mut harness, registry) = mcp_description_harness(false, false).await;
        let sink = TestAuditSink::keeping();
        harness.worker_service.audit = audit_into(sink.clone());
        *harness
            .worker_client
            .metadata_component_revision
            .lock()
            .unwrap() = None;
        let projection = ProjectedTool::new(
            &serde_json::json!({
                "name": "upstream-weather",
                "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
            }),
            "weather",
            Limits::default(),
        )
        .unwrap();
        if named {
            use golem_common::model::tool::{
                ToolBindingInput, ToolFilesystemAccess, ToolProvisionConfig,
            };
            use golem_common::model::tool_middleware::{
                RegisteredToolMiddleware, ToolMiddlewareInstallation, ToolMiddlewareName,
                ToolMiddlewareSource,
            };
            use golem_common::schema::tool::{
                CommandIndex, Doc, MonomorphicToolMiddlewareScope, ToolMiddleware,
                ToolMiddlewareScope,
            };
            let mut presented = projection.definition.clone();
            let mut child = presented.commands.nodes[0].clone();
            child.name = "current".into();
            child.aliases = vec!["now".into()];
            presented.commands.nodes[0].body = None;
            presented.commands.nodes[0].subcommands = vec![CommandIndex(1)];
            presented.commands.nodes.push(child);
            let name = ToolMiddlewareName::try_from("project").unwrap();
            let mut deployed = registry.deployed_tools.lock().unwrap();
            let state = deployed.as_mut().unwrap();
            state.registered_tool_middlewares.insert(
                name.clone(),
                RegisteredToolMiddleware {
                    deployment_revision: DeploymentRevision::INITIAL,
                    release_id: None,
                    definition: ToolMiddleware {
                        name: name.to_string(),
                        version: "1.0.0".into(),
                        aliases: vec![],
                        doc: Doc::default(),
                        skip_on_cache_hit: false,
                        parameter_schema: SchemaGraph::empty(),
                        scope: ToolMiddlewareScope::Monomorphic(Box::new(
                            MonomorphicToolMiddlewareScope {
                                presented,
                                expected: Some(projection.definition.clone()),
                            },
                        )),
                    },
                    provision: ToolProvisionConfig::default(),
                    source: ToolMiddlewareSource::Component {
                        component_id: harness.component_id,
                        component_revision: harness.component_revision,
                        component_name: ComponentName("middleware:project".into()),
                    },
                    owner_account_id: AccountId::new(),
                    owner_account_email: AccountEmail::new("middleware@example.com"),
                    metadata_version: "0.1.0".into(),
                    metadata_digest: Default::default(),
                },
            );
            state
                .tool_middleware_configuration
                .environment_bindings
                .insert(
                    ToolName::try_from("weather").unwrap(),
                    ToolBindingInput {
                        middleware: Some(vec![ToolMiddlewareInstallation {
                            name,
                            version: Some("1.0.0".into()),
                            parameters: NormalizedJsonValue::new(serde_json::json!({})),
                            account: Some(AccountEmail::new("middleware@example.com")),
                            secret_keys_readable: None,
                            secret_keys_revealable: None,
                            filesystem_access: ToolFilesystemAccess::Denied,
                        }]),
                        ..Default::default()
                    },
                );
        }
        harness.set_tool_deployment(registry.deployed_tools.lock().unwrap().clone().unwrap());
        registry.set_mcp_observation(Some(Ok(McpImportObservation {
            source: McpImportSource {
                environment_id: harness.environment_id,
                deployment_revision: DeploymentRevision::INITIAL,
                import_index: 0,
                upstream_tool_name: String::new(),
            },
            protocol_version: "2025-06-18".into(),
            tools: vec![projection.clone()],
            diagnostics: vec![],
        })));
        harness
            .worker_client
            .set_invocation_output(AgentInvocationOutput {
                result: golem_common::model::AgentInvocationResult::ExternalTool {
                    result: Ok(
                        golem_common::model::tool::SerializableToolInvocationResult {
                            result: Some(Box::new(empty_constructor_parameters())),
                        },
                    ),
                },
                consumed_fuel: None,
                invocation_status: None,
                component_revision: Some(harness.component_revision),
                agent_id: None,
                idempotency_key: None,
                oplog_index: Some(OplogIndex::from_u64(7)),
                agent_fingerprint: Some(harness.worker_client.fingerprint),
                background_failure: None,
            });
        let auth = scoped_invocation_auth();
        let key = RestHarness::tool_key();
        let mut request = harness.tool_request();
        request.command_path = if named { vec!["now".into()] } else { vec![] };
        request.expected_deployment_revision = pinned.then_some(DeploymentRevision::INITIAL);
        let decisions = || harness.worker_service.decisions.lock().unwrap().len();
        let before = decisions();
        harness
            .worker_service
            .invoke_tool_rest(
                harness.environment_id,
                request.clone(),
                Some(key.clone()),
                auth.clone(),
                Surface::Rest,
            )
            .await
            .expect("first invocation must be accepted");
        assert_eq!(decisions() - before, 1, "one decision for a fresh call");
        assert!(
            sink.records().is_empty(),
            "allowed invocations are not audited"
        );
        assert_eq!(
            harness
                .worker_client
                .invocation_session_starts
                .lock()
                .unwrap()
                .len(),
            1
        );
        let (owner, accepted) = harness
            .worker_client
            .invocation_session_starts
            .lock()
            .unwrap()[0]
            .clone();
        let consumer = harness
            .registry
            .get_environment_owner(harness.environment_id)
            .await
            .unwrap();
        let state = registry.deployed_tools.lock().unwrap().clone().unwrap();
        let activation = golem_service_base::model::mcp_import::tool_activation_from_mcp(
            McpImportSource {
                environment_id: harness.environment_id,
                deployment_revision: DeploymentRevision::INITIAL,
                import_index: 0,
                upstream_tool_name: String::new(),
            },
            "2025-06-18".into(),
            projection,
            &state,
            &consumer,
            &ToolBindingOwner::Declaration,
        )
        .unwrap();
        harness
            .worker_client
            .standalone_pins
            .lock()
            .unwrap()
            .insert(
                owner,
                golem_common::model::oplog::StandaloneToolInvocation {
                    consumer,
                    tool_name: ToolName::try_from("weather").unwrap(),
                    command_path: accepted
                        .external_tool
                        .as_ref()
                        .unwrap()
                        .command_path
                        .clone(),
                    invocation_id: accepted
                        .idempotency_key
                        .as_ref()
                        .unwrap()
                        .value
                        .parse()
                        .unwrap(),
                    caller: Caller::try_from(accepted.caller.clone().unwrap()).unwrap(),
                    activation,
                },
            );
        harness
            .worker_client
            .set_metadata_component_revision(harness.component_revision);
        let metadata = harness
            .worker_client
            .get_metadata(&owner, harness.environment_id, false, auth.clone())
            .await
            .unwrap();
        *harness
            .worker_client
            .metadata_component_revision
            .lock()
            .unwrap() = None;
        harness
            .worker_client
            .retained_metadata
            .lock()
            .unwrap()
            .insert(owner, metadata);
        registry.set_mcp_observation(Some(Err(RegistryServiceError::InternalServerError(
            "discovery unavailable after acceptance".into(),
        ))));
        if named {
            request.command_path = vec!["current".into()];
        }
        let retained = harness
            .worker_client
            .retained_metadata
            .lock()
            .unwrap()
            .remove(&owner)
            .unwrap();
        let mut narrow = auth.clone();
        let AuthCtx::Agent(caller) = &mut narrow else {
            unreachable!()
        };
        let PermissionTarget::Tool(grant) = &mut caller.effective_surface.lower[0].positive[0]
        else {
            unreachable!()
        };
        grant.verb = Some(golem_common::model::card::ToolVerb::Invoke);
        grant.resource = golem_common::model::card::ToolResourcePattern::parse_with_definition(
            "unrelated /allowed",
            None,
        )
        .unwrap();
        let error = harness
            .worker_service
            .invoke_tool_rest(
                harness.environment_id,
                request.clone(),
                Some(key.clone()),
                narrow,
                Surface::Rest,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, WorkerServiceError::RegistryServiceError(RegistryServiceError::InternalServerError(ref message)) if message.contains("discovery unavailable")),
            "a possible narrow grant needs the authoritative definition: {error:?}"
        );
        harness
            .worker_client
            .retained_metadata
            .lock()
            .unwrap()
            .insert(owner, retained);
        let discovery_requests = registry.mcp_requests().len();
        let mut view_only = auth.clone();
        let AuthCtx::Agent(caller) = &mut view_only else {
            unreachable!()
        };
        let PermissionTarget::Tool(grant) = &mut caller.effective_surface.lower[0].positive[0]
        else {
            unreachable!()
        };
        grant.verb = Some(golem_common::model::card::ToolVerb::View);
        assert_eq!(
            harness.worker_service.rest_idempotency_scope(&view_only),
            harness.worker_service.rest_idempotency_scope(&auth),
            "changing permissions must not change the caller's owner candidate"
        );
        let mut denial = None;
        for retained in [true, false] {
            let metadata = if retained {
                None
            } else {
                harness
                    .worker_client
                    .retained_metadata
                    .lock()
                    .unwrap()
                    .remove(&owner)
            };
            let records_before = sink.records().len();
            let rest_error = harness
                .worker_service
                .invoke_tool_rest(
                    harness.environment_id,
                    request.clone(),
                    Some(key.clone()),
                    view_only.clone(),
                    Surface::Rest,
                )
                .await
                .expect_err("View alone cannot invoke a missing or retained tool owner");
            let records = sink.records();
            assert_eq!(records.len(), records_before + 1);
            assert_eq!(
                records.last().unwrap().operation,
                CatalogOperation::InvokeTool.name()
            );
            assert_eq!(records.last().unwrap().surface, "rest");
            assert_ne!(records.last().unwrap().outcome, AuditOutcome::Allowed);
            let session_error = harness
                .worker_service
                .invoke_agent_session(
                    accepted.clone(),
                    Box::pin(stream::empty()),
                    false,
                    view_only.clone(),
                    Surface::Attach,
                )
                .await
                .err()
                .expect("View alone cannot start a missing or retained tool session");
            let records = sink.records();
            assert_eq!(records.len(), records_before + 2);
            assert_eq!(
                records.last().unwrap().operation,
                CatalogOperation::InvokeTool.name()
            );
            assert_eq!(records.last().unwrap().surface, "attach");
            assert_ne!(records.last().unwrap().outcome, AuditOutcome::Allowed);
            for error in [rest_error, session_error] {
                assert!(
                    matches!(
                        error,
                        WorkerServiceError::AuthError(AuthServiceError::Unauthorized(_))
                    ),
                    "{error:?}"
                );
                let golem_api_grpc::proto::golem::worker::v1::agent_error::Error::Unauthorized(
                    body,
                ) = error.into()
                else {
                    panic!("tool authorization must produce a public denial")
                };
                let public_denial = (body.code, body.error);
                if let Some(expected) = &denial {
                    assert_eq!(&public_denial, expected);
                } else {
                    denial = Some(public_denial);
                }
            }
            if let Some(metadata) = metadata {
                harness
                    .worker_client
                    .retained_metadata
                    .lock()
                    .unwrap()
                    .insert(owner, metadata);
            }
            assert_eq!(registry.mcp_requests().len(), discovery_requests);
            assert_eq!(
                harness
                    .worker_client
                    .invocation_session_starts
                    .lock()
                    .unwrap()
                    .len(),
                1
            );
        }
        harness.worker_service.audit = audit_into(TestAuditSink::failing());
        let error = harness
            .worker_service
            .invoke_tool_rest(
                harness.environment_id,
                request.clone(),
                Some(key.clone()),
                view_only,
                Surface::Rest,
            )
            .await
            .unwrap_err();
        let WorkerServiceError::AuthError(AuthServiceError::Unauthorized(error)) = error else {
            panic!("a failed denial audit must preserve the denial: {error:?}");
        };
        assert!(!matches!(error, AuthorizationError::AuditUnavailable(_)));
        assert_eq!(registry.mcp_requests().len(), discovery_requests);
        assert_eq!(
            harness
                .worker_client
                .invocation_session_starts
                .lock()
                .unwrap()
                .len(),
            1
        );
        harness.worker_service.audit = audit_into(sink.clone());
        let records_before_retry = sink.records().len();
        let before = decisions();
        let retry = harness
            .worker_service
            .invoke_tool_rest(
                harness.environment_id,
                request.clone(),
                Some(key.clone()),
                auth.clone(),
                Surface::Rest,
            )
            .await;
        assert!(
            retry.is_ok(),
            "same-key retry must reach the accepted owner without rediscovery: {retry:?}"
        );
        assert_eq!(
            decisions() - before,
            1,
            "one decision for a retained REST call"
        );
        let before = decisions();
        let _response = harness
            .worker_service
            .invoke_agent_session(
                accepted.clone(),
                Box::pin(stream::empty()),
                false,
                auth.clone(),
                Surface::Attach,
            )
            .await
            .expect("the public session retry must also route to the accepted owner");
        assert_eq!(
            decisions() - before,
            1,
            "one decision for a retained session"
        );
        assert_eq!(
            sink.records().len(),
            records_before_retry,
            "allowed retries are not audited"
        );
        let mut invoke_only = auth.clone();
        let AuthCtx::Agent(caller) = &mut invoke_only else {
            unreachable!()
        };
        caller.effective_surface.lower[0]
            .positive
            .retain(|target| !matches!(target, PermissionTarget::Environment(_)));
        let retry = harness
            .worker_service
            .invoke_tool_rest(
                harness.environment_id,
                request.clone(),
                Some(key.clone()),
                invoke_only,
                Surface::Rest,
            )
            .await;
        assert!(
            retry.is_ok(),
            "the same-key retry needs no environment grant: {retry:?}"
        );
        assert_eq!(registry.mcp_requests().len(), discovery_requests);
        {
            let starts = harness
                .worker_client
                .invocation_session_starts
                .lock()
                .unwrap();
            assert_eq!(starts.len(), 4);
            for (retry_owner, retry) in &starts[1..] {
                assert_eq!(*retry_owner, owner);
                assert_eq!(retry.idempotency_key, accepted.idempotency_key);
                assert_eq!(retry.request_key, accepted.request_key);
                assert_eq!(retry.external_tool, accepted.external_tool);
            }
        }
        assert!(
            harness
                .worker_service
                .invoke_tool_rest(
                    harness.environment_id,
                    request.clone(),
                    Some(IdempotencyKey::fresh()),
                    auth.clone(),
                    Surface::Rest,
                )
                .await
                .is_err(),
            "a fresh key must still require upstream discovery"
        );
        if named {
            {
                let mut deployed = registry.deployed_tools.lock().unwrap();
                let state = deployed.as_mut().unwrap();
                let middleware = state
                    .registered_tool_middlewares
                    .values_mut()
                    .next()
                    .unwrap();
                let golem_common::schema::tool::ToolMiddlewareScope::Monomorphic(scope) =
                    &mut middleware.definition.scope
                else {
                    unreachable!()
                };
                scope.presented.commands.nodes[1].name = "forecast".into();
                scope.presented.commands.nodes[1].aliases = vec!["current".into(), "now".into()];
            }
            harness.set_tool_deployment(registry.deployed_tools.lock().unwrap().clone().unwrap());
            harness
                .worker_service
                .component_service
                .invalidate_current()
                .await;
            assert!(
                harness
                    .worker_service
                    .invoke_tool_rest(
                        harness.environment_id,
                        request,
                        Some(key),
                        auth,
                        Surface::Rest
                    )
                    .await
                    .is_err(),
                "a remapped alias must not reach the old retained owner during an outage"
            );
        }
        assert_eq!(
            harness
                .worker_client
                .invocation_session_starts
                .lock()
                .unwrap()
                .len(),
            4
        );
    }
}

#[test]
async fn a_previous_canonical_command_uses_its_current_alias_target() {
    let mut harness = RestHarness::new(AgentMode::Durable);
    let auth = scoped_invocation_auth();
    let key = RestHarness::tool_key();
    let mut request = harness.tool_request();
    request.mode = NativeToolInvocationMode::Schedule;
    request.command_path = vec!["current".into()];
    harness
        .worker_service
        .invoke_tool_rest(
            harness.environment_id,
            request.clone(),
            Some(key.clone()),
            auth.clone(),
            Surface::Rest,
        )
        .await
        .unwrap();
    let original = harness
        .worker_client
        .invocation_session_starts
        .lock()
        .unwrap()[0]
        .clone();
    harness
        .worker_client
        .set_metadata_component_revision(harness.component_revision);
    let metadata = harness
        .worker_client
        .get_metadata(&original.0, harness.environment_id, false, auth.clone())
        .await
        .unwrap();
    *harness
        .worker_client
        .metadata_component_revision
        .lock()
        .unwrap() = None;
    harness
        .worker_client
        .retained_metadata
        .lock()
        .unwrap()
        .insert(original.0, metadata);

    let components = harness
        .worker_service
        .component_service
        .get_all_revisions(harness.component_id)
        .await
        .unwrap();
    let mut definition = weather_tool_definition();
    definition.commands.nodes[1].name = "forecast".into();
    definition.commands.nodes[1].aliases = vec!["current".into(), "now".into()];
    let state = crate::service::component::tests::tool_deployment_state(
        &components[0],
        "weather",
        definition,
        [ToolBindingOwner::ComponentBaseline {
            component_id: harness.component_id,
        }],
    );
    harness.set_tool_deployment(state.clone());
    harness.worker_service.component_service = Arc::new(StaticComponentService {
        components,
        tool_state: Some(state),
        other_tool_states: Vec::new(),
        tool_queries: Mutex::new(vec![]),
        revision_gate: Mutex::new(None),
    });
    harness
        .worker_service
        .invoke_tool_rest(
            harness.environment_id,
            request.clone(),
            Some(key.clone()),
            auth.clone(),
            Surface::Rest,
        )
        .await
        .unwrap();
    request.command_path = vec!["forecast".into()];
    harness
        .worker_service
        .invoke_tool_rest(
            harness.environment_id,
            request,
            Some(key),
            auth,
            Surface::Rest,
        )
        .await
        .unwrap();

    let starts = harness
        .worker_client
        .invocation_session_starts
        .lock()
        .unwrap();
    assert_eq!(starts.len(), 3);
    assert_ne!(
        starts[0].0, starts[1].0,
        "a different canonical command is a new invocation"
    );
    assert_eq!(
        starts[1].0, starts[2].0,
        "the alias and its current target converge"
    );
    assert_eq!(starts[1].1.idempotency_key, starts[2].1.idempotency_key);
    assert_eq!(
        starts[1].1.external_tool.as_ref().unwrap().command_path,
        vec!["forecast"]
    );
}

#[test]
async fn static_root_invocation_needs_invoke_not_environment_view() {
    let mut harness = RestHarness::new(AgentMode::Durable);
    let components = harness
        .worker_service
        .component_service
        .get_all_revisions(harness.component_id)
        .await
        .unwrap();
    let mut definition = weather_tool_definition();
    definition.commands.nodes[0].body = definition.commands.nodes[1].body.take();
    definition.commands.nodes[0].subcommands.clear();
    definition.commands.nodes.truncate(1);
    let state = crate::service::component::tests::tool_deployment_state(
        &components[0],
        "weather",
        definition,
        [ToolBindingOwner::ComponentBaseline {
            component_id: harness.component_id,
        }],
    );
    harness.set_tool_deployment(state.clone());
    harness.worker_service.component_service = Arc::new(StaticComponentService {
        components,
        tool_state: Some(state),
        other_tool_states: Vec::new(),
        tool_queries: Mutex::new(vec![]),
        revision_gate: Mutex::new(None),
    });
    let auth = auth_ctx_with_permissions(vec![PermissionTarget::Tool(ClassPermissionTarget {
        owner: golem_common::model::card::owner::ToolOwnerPattern::AnyTools,
        verb: Some(golem_common::model::card::ToolVerb::Invoke),
        resource: golem_common::model::card::ToolResourcePattern::AnyInvocation,
    })]);
    let mut request = harness.tool_request();
    request.command_path.clear();
    request.mode = NativeToolInvocationMode::Schedule;
    let key = RestHarness::tool_key();
    let decisions = || harness.worker_service.decisions.lock().unwrap().len();
    let before = decisions();
    harness
        .worker_service
        .invoke_tool_rest(
            harness.environment_id,
            request.clone(),
            Some(key.clone()),
            auth.clone(),
            Surface::Rest,
        )
        .await
        .expect("a fresh static root needs no environment View grant");
    assert_eq!(
        decisions() - before,
        1,
        "one decision for a fresh static root"
    );
    let (owner, start) = harness
        .worker_client
        .invocation_session_starts
        .lock()
        .unwrap()[0]
        .clone();
    harness
        .worker_client
        .set_metadata_component_revision(harness.component_revision);
    let metadata = harness
        .worker_client
        .get_metadata(&owner, harness.environment_id, false, auth.clone())
        .await
        .unwrap();
    let pin = metadata.standalone_tool.as_ref().unwrap();
    let admitted: (
        EnvironmentIdentity,
        golem_common::model::tool::ToolActivationSnapshot,
    ) = golem_common::serialization::deserialize(
        start
            .external_tool
            .as_ref()
            .unwrap()
            .admitted_activation
            .as_ref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(admitted, (pin.consumer.clone(), pin.activation.clone()));
    *harness
        .worker_client
        .metadata_component_revision
        .lock()
        .unwrap() = None;
    harness
        .worker_client
        .retained_metadata
        .lock()
        .unwrap()
        .insert(owner, metadata);
    let before = decisions();
    harness
        .worker_service
        .invoke_tool_rest(
            harness.environment_id,
            request,
            Some(key),
            auth.clone(),
            Surface::Rest,
        )
        .await
        .expect("an accepted root authorizes against its recorded owner");
    assert_eq!(
        decisions() - before,
        1,
        "one decision for a retained static root"
    );
    let mut submitted = start.clone();
    submitted
        .external_tool
        .as_mut()
        .unwrap()
        .admitted_activation = Some(vec![0xff]);
    let _session = harness
        .worker_service
        .invoke_agent_session(
            submitted,
            Box::pin(stream::empty()),
            false,
            auth,
            Surface::Attach,
        )
        .await
        .expect("the service replaces an untrusted admission pin");
    let error = harness
        .worker_service
        .invoke_agent_session(
            start,
            Box::pin(stream::empty()),
            false,
            auth_ctx_with_permissions(vec![]),
            Surface::Attach,
        )
        .await
        .err()
        .expect("the retained owner still requires Invoke");
    assert!(
        matches!(
            error,
            WorkerServiceError::AuthError(AuthServiceError::Unauthorized(_))
        ),
        "{error:?}"
    );
    let base = {
        let starts = harness.worker_client.invocation_session_starts();
        assert_eq!(starts.len(), 3);
        assert_eq!(starts[0].0, starts[1].0);
        for (_, request) in starts.iter() {
            let actual: (
                EnvironmentIdentity,
                golem_common::model::tool::ToolActivationSnapshot,
            ) = golem_common::serialization::deserialize(
                request
                    .external_tool
                    .as_ref()
                    .unwrap()
                    .admitted_activation
                    .as_ref()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(actual, admitted, "retries carry the retained admission pin");
        }
        starts[0].1.clone()
    };
    for submitted_pin in [None, Some(vec![0xff])] {
        let mut lookup = base.clone();
        lookup.mode = golem_api_grpc::proto::golem::worker::AgentInvocationMode::Lookup as i32;
        lookup.external_tool.as_mut().unwrap().admitted_activation = submitted_pin;
        let _session = harness
            .worker_service
            .invoke_agent_session(
                lookup,
                Box::pin(stream::empty()),
                false,
                AuthCtx::system(),
                Surface::Attach,
            )
            .await
            .expect("a fresh-owner lookup needs no admission pin");
        let (_, forwarded) = harness
            .worker_client
            .invocation_session_starts()
            .last()
            .cloned()
            .unwrap();
        assert_eq!(
            forwarded.mode,
            golem_api_grpc::proto::golem::worker::AgentInvocationMode::Lookup as i32
        );
        assert_eq!(
            forwarded.external_tool.unwrap().admitted_activation,
            None,
            "a lookup never forwards a client's admission pin"
        );
    }
}

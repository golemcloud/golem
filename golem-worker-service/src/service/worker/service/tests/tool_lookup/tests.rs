use super::*;
use golem_common::model::tool::ToolSource;
use golem_common::model::tool_middleware::CompiledToolDeclarationMiddlewareChain;
use test_r::test;

fn retain_tool_invocation(
    harness: &RestHarness,
    tool_name: &str,
    type_id: u32,
    invocation_id: golem_common::model::InvocationId,
    auth: &AuthCtx,
) {
    let (consumer, state) = harness
        .worker_client
        .standalone_context
        .lock()
        .unwrap()
        .clone()
        .unwrap();
    let mut activation = state
        .declaration_activation(
            &ToolName::try_from("weather").unwrap(),
            &ToolBindingOwner::Declaration,
        )
        .unwrap()
        .unwrap();
    let name = ToolName::try_from(tool_name).unwrap();
    activation.registered_tool.name = name.clone();
    activation.registered_tool.definition.commands.nodes[0].name = tool_name.into();
    activation.binding.tool_name = name.clone();
    let owner = AgentId::standalone_tool_invocation(
        harness.environment_id,
        type_id.try_into().unwrap(),
        invocation_id,
    );
    harness
        .worker_client
        .standalone_pins
        .lock()
        .unwrap()
        .insert(
            owner,
            golem_common::model::oplog::StandaloneToolInvocation {
                consumer,
                tool_name: name,
                command_path: vec!["current".into()],
                invocation_id,
                caller: harness.worker_service.rest_caller(auth),
                activation,
            },
        );
}

#[test]
async fn standalone_startup_failure_is_readable_by_public_id_and_tool_key() {
    use crate::api::invocation::{InvocationOutcome, InvocationState};
    use golem_api_grpc::proto::golem::worker::ExternalToolInvocation;
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        InvocationKind, InvocationLifecycleState,
    };
    use golem_common::model::{
        InvocationId, InvocationOwner, OwnedInvocationId, StandaloneToolInvocation,
    };

    let mut harness = RestHarness::new(AgentMode::Durable);
    let component = harness
        .worker_service
        .component_service
        .get_revision(harness.component_id, harness.component_revision)
        .await
        .unwrap();
    let state = crate::service::component::tests::tool_deployment_state(
        &component,
        "weather",
        weather_tool_definition(),
        [ToolBindingOwner::ComponentBaseline {
            component_id: component.id,
        }],
    );
    harness.worker_service.agent_types = agent_type_resolver(Arc::new(TestRegistryService {
        removed: false,
        older: Vec::new(),
        provisional_tool_state: Some(state),
        resolved: ResolvedAgentType {
            registered_agent_type: RegisteredAgentType {
                type_id: harness.type_id,
                agent_type: component.metadata.agent_types()[0].clone(),
                implemented_by: RegisteredAgentTypeImplementer {
                    component_id: component.id,
                    component_revision: component.revision,
                    component_name: component.component_name.0.clone(),
                    account_id: component.account_id,
                    account_email: component.account_email.clone(),
                },
            },
            environment_id: harness.environment_id,
            deployment_revision: DeploymentRevision::INITIAL,
            current_deployment_revision: Some(CurrentDeploymentRevision::INITIAL),
        },
    }));
    harness
        .worker_client
        .set_metadata_component_revision(harness.component_revision);
    let auth = scoped_invocation_auth();
    let key = RestHarness::tool_key();
    let tool = ToolName::try_from("weather").unwrap();
    let unique = StandaloneToolInvocation::unique_part(
        harness.environment_id,
        &tool,
        harness.worker_service.rest_idempotency_scope(&auth),
        "current",
        Some(&key),
    );
    let id = OwnedInvocationId::new(InvocationOwner::Tool(tool.clone()), unique);
    let owner = AgentId::standalone_tool_invocation(
        harness.environment_id,
        TypeId::try_from(1u32).unwrap(),
        unique,
    );
    retain_tool_invocation(&harness, "weather", 1, unique, &auth);
    *harness.worker_client.invocation_summary.lock().unwrap() = Some(invocation_summary_proto(
        unique,
        InvocationLifecycleState::Failed,
        InvocationKind::Tool,
        Some("tool:weather/current".into()),
    ));
    let mut lookup = InvocationStart {
        environment_id: Some(harness.environment_id.into()),
        idempotency_key: Some(IdempotencyKey::from(unique.to_string()).into()),
        mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Lookup as i32,
        external_tool: Some(ExternalToolInvocation {
            tool_name: "weather".into(),
            fresh_owner: true,
            ..Default::default()
        }),
        ..Default::default()
    };
    RoutedTarget::existing(owner, None).apply(&mut lookup);
    let mut starter_without_invoke = auth.clone();
    let AuthCtx::Agent(starter) = &mut starter_without_invoke else {
        unreachable!()
    };
    starter.effective_surface = Default::default();
    for caller in [starter_without_invoke.clone(), scoped_invocation_auth()] {
        let is_starter = caller == starter_without_invoke;
        let one_shot = harness
            .worker_service
            .lookup_agent_invocation(lookup.clone(), caller.clone(), Surface::Rest)
            .await;
        let session = harness
            .worker_service
            .invoke_agent_session(
                lookup.clone(),
                Box::pin(stream::empty()),
                false,
                caller,
                Surface::Attach,
            )
            .await;
        assert_eq!(one_shot.is_ok(), is_starter, "{one_shot:?}");
        assert_eq!(session.is_ok(), is_starter);
    }
    for invalid in 0..3 {
        let mut request = lookup.clone();
        match invalid {
            0 => request.expected_callee_fingerprint = Some(AgentFingerprint::new().0.into()),
            1 => {
                request.idempotency_key =
                    Some(IdempotencyKey::from(InvocationId::new().to_string()).into())
            }
            _ => RoutedTarget::existing(
                AgentId::standalone_tool_invocation(
                    harness.environment_id,
                    1u32.try_into().unwrap(),
                    InvocationId::new(),
                ),
                None,
            )
            .apply(&mut request),
        }
        assert!(
            harness
                .worker_service
                .invoke_agent_session(
                    request,
                    Box::pin(stream::empty()),
                    false,
                    starter_without_invoke.clone(),
                    Surface::Attach,
                )
                .await
                .is_err()
        );
    }
    assert!(
        !harness
            .worker_client
            .effects
            .lock()
            .unwrap()
            .contains(&"accepted_tool_input")
    );
    *harness.worker_client.invocation_error.lock().unwrap() =
        Some(WorkerExecutorError::failed_to_resume_worker(
            owner,
            WorkerExecutorError::runtime("primary instantiation refused"),
        ));

    let got = harness
        .worker_service
        .get_invocation(
            harness.environment_id,
            &id,
            ClaimVisibility::Hidden,
            auth.clone(),
            Surface::Rest,
        )
        .await
        .unwrap();
    assert_eq!(got.summary.invocation_id, id.to_string());
    assert_eq!(got.summary.state, InvocationState::Failed);
    let Some(InvocationOutcome::Failure(failure)) = got.result else {
        panic!("the public response must contain the recorded startup failure");
    };
    assert!(
        failure.error.contains("primary instantiation refused"),
        "{}",
        failure.error
    );
    for command in [None, Some("current")] {
        let found = harness
            .worker_service
            .lookup_invocations(
                harness.environment_id,
                None,
                &key,
                None,
                Some(&tool),
                command,
                auth.clone(),
                Surface::Rest,
            )
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].invocation_id, id.to_string());
        assert_eq!(found[0].state, InvocationState::Failed);
    }
}

#[test]
async fn removed_tool_invocations_use_retained_names() {
    let mut harness = RestHarness::new(AgentMode::Durable);
    let component = harness
        .worker_service
        .component_service
        .get_revision(harness.component_id, harness.component_revision)
        .await
        .unwrap();
    harness.worker_service.agent_types = agent_type_resolver(Arc::new(TestRegistryService {
        removed: true,
        older: Vec::new(),
        provisional_tool_state: None,
        resolved: ResolvedAgentType {
            registered_agent_type: RegisteredAgentType {
                type_id: harness.type_id,
                agent_type: component.metadata.agent_types()[0].clone(),
                implemented_by: RegisteredAgentTypeImplementer {
                    component_id: component.id,
                    component_revision: component.revision,
                    component_name: component.component_name.0.clone(),
                    account_id: component.account_id,
                    account_email: component.account_email.clone(),
                },
            },
            environment_id: harness.environment_id,
            deployment_revision: DeploymentRevision::INITIAL,
            current_deployment_revision: None,
        },
    }));
    harness
        .worker_client
        .set_metadata_component_revision(harness.component_revision);
    let auth = scoped_invocation_auth();
    let key = RestHarness::tool_key();
    let tool = ToolName::try_from("weather").unwrap();
    let unique = golem_common::model::StandaloneToolInvocation::unique_part(
        harness.environment_id,
        &tool,
        harness.worker_service.rest_idempotency_scope(&auth),
        "current",
        Some(&key),
    );
    let id = golem_common::model::OwnedInvocationId::new(
        golem_common::model::InvocationOwner::Tool(tool.clone()),
        unique,
    );
    retain_tool_invocation(&harness, "weather", 1, unique, &auth);
    *harness.worker_client.invocation_summary.lock().unwrap() = Some(invocation_summary_proto(
        unique,
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationLifecycleState::Pending,
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationKind::Tool,
        Some("tool:weather/current".into()),
    ));
    let direct = harness
        .worker_service
        .get_invocation(
            harness.environment_id,
            &id,
            ClaimVisibility::Hidden,
            auth.clone(),
            Surface::Rest,
        )
        .await
        .unwrap();
    assert_eq!(direct.summary.invocation_id, id.to_string());
    // Another principal's broad declaration/invocation grants do not make it the starter.
    let other = scoped_invocation_auth();
    assert!(
        harness
            .worker_service
            .get_invocation(
                harness.environment_id,
                &id,
                ClaimVisibility::Hidden,
                other.clone(),
                Surface::Rest,
            )
            .await
            .is_err()
    );
    assert!(
        harness
            .worker_service
            .cancel_invocation_by_id(harness.environment_id, &id, other, Surface::Rest)
            .await
            .is_err()
    );
    harness
        .worker_service
        .get_invocation(
            harness.environment_id,
            &id,
            ClaimVisibility::Hidden,
            AuthCtx::system(),
            Surface::Rest,
        )
        .await
        .unwrap();
    harness
        .worker_client
        .invocation_caller_reads
        .lock()
        .unwrap()
        .clear();
    harness
        .worker_service
        .cancel_invocation_by_id(harness.environment_id, &id, auth.clone(), Surface::Rest)
        .await
        .unwrap();
    assert!(
        harness
            .worker_client
            .effects
            .lock()
            .unwrap()
            .contains(&"cancel-invocation")
    );
    let found = harness
        .worker_service
        .lookup_invocations(
            harness.environment_id,
            None,
            &key,
            None,
            Some(&tool),
            Some("current"),
            auth.clone(),
            Surface::Rest,
        )
        .await
        .unwrap();
    assert_eq!(found[0].invocation_id, id.to_string());
    // A cancel and a lookup use only the summary, so they read no request entry.
    let caller_reads = harness
        .worker_client
        .invocation_caller_reads
        .lock()
        .unwrap()
        .clone();
    assert!(!caller_reads.is_empty());
    assert!(
        caller_reads
            .iter()
            .all(|read| *read == InvocationCallerRead::Skip),
        "{caller_reads:?}"
    );
    let hosted = harness
        .worker_service
        .lookup_invocations(
            harness.environment_id,
            Some(&harness.keyed_agent_id()),
            &key,
            None,
            Some(&tool),
            Some("current"),
            auth.clone(),
            Surface::Rest,
        )
        .await
        .unwrap();
    assert_eq!(
        hosted[0].invocation_id,
        format!("{}.{}", harness.keyed_agent_id(), unique)
    );
    for agent in [None, Some(harness.keyed_agent_id())] {
        let error = harness
            .worker_service
            .lookup_invocations(
                harness.environment_id,
                agent.as_ref(),
                &key,
                None,
                Some(&tool),
                None,
                auth.clone(),
                Surface::Rest,
            )
            .await
            .unwrap_err();
        if agent.is_some() {
            assert!(matches!(error, WorkerServiceError::TypeChecker(_)));
            assert!(error.to_string().contains("--command"));
        } else {
            assert!(
                matches!(&error, WorkerServiceError::InvocationNotFound(message)
                    if message == "no invocation of weather has this idempotency key"),
                "{error:?}"
            );
        }
    }
    // A removed tool answers a caller with no grants as an absent tool does.
    for name in ["weather", "absent"] {
        let error = harness
            .worker_service
            .lookup_invocations(
                harness.environment_id,
                None,
                &key,
                None,
                Some(&ToolName::try_from(name).unwrap()),
                None,
                auth_ctx_with_permissions(vec![]),
                Surface::Rest,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&error, WorkerServiceError::InvocationNotFound(message)
                if *message == format!("no invocation of {name} has this idempotency key")),
            "{name}: {error:?}"
        );
    }
    let old_address = harness.worker_client.invocation_reads.lock().unwrap()[0].0;
    assert_eq!(
        old_address,
        AgentId::standalone_tool_invocation(
            harness.environment_id,
            1u32.try_into().unwrap(),
            unique
        )
    );
    let renamed = golem_common::model::OwnedInvocationId::new(
        golem_common::model::InvocationOwner::Tool(ToolName::try_from("renamed-weather").unwrap()),
        unique,
    );
    retain_tool_invocation(&harness, "renamed-weather", 44, unique, &auth);
    harness
        .worker_service
        .get_invocation(
            harness.environment_id,
            &renamed,
            ClaimVisibility::Hidden,
            auth.clone(),
            Surface::Rest,
        )
        .await
        .unwrap();
    assert_ne!(
        harness
            .worker_client
            .invocation_reads
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .0,
        old_address
    );
    let never = golem_common::model::OwnedInvocationId::new(
        golem_common::model::InvocationOwner::Tool(ToolName::try_from("never-existed").unwrap()),
        unique,
    );
    assert!(matches!(
        harness
            .worker_service
            .get_invocation(
                harness.environment_id,
                &never,
                ClaimVisibility::Hidden,
                auth,
                Surface::Rest,
            )
            .await,
        Err(WorkerServiceError::InvocationNotFound(_))
    ));
}

#[test]
async fn lookup_accepts_the_command_exposed_by_declaration_middleware() {
    let mut harness = RestHarness::new(AgentMode::Durable);
    let component = harness
        .worker_service
        .component_service
        .get_revision(harness.component_id, harness.component_revision)
        .await
        .unwrap();
    let owner = ToolBindingOwner::ComponentBaseline {
        component_id: component.id,
    };
    let tool_name = ToolName::try_from("weather").unwrap();
    let mut state = crate::service::component::tests::tool_deployment_state(
        &component,
        "weather",
        weather_tool_definition(),
        [
            owner.clone(),
            ToolBindingOwner::AgentType {
                agent_type_name: harness.agent_type_name.clone(),
            },
        ],
    );
    let provider_id = ComponentId::new();
    let ToolSource::Component { component_id, .. } = &mut state
        .registered_tools
        .get_mut(&tool_name)
        .unwrap()
        .registration
        .source
    else {
        unreachable!()
    };
    *component_id = provider_id;
    assert_ne!(provider_id, component.id);
    let mut presented = weather_tool_definition();
    presented.commands.nodes[1].name = "forecast".into();
    presented.commands.nodes[1].aliases = vec!["today".into()];
    state.tool_declaration_middleware_chains.insert(
        tool_name.clone(),
        CompiledToolDeclarationMiddlewareChain {
            deployment_revision: state.deployment_revision,
            tool_name: tool_name.clone(),
            effective_definition: presented,
            occurrences: vec![],
        },
    );
    harness.set_tool_deployment(state.clone());
    harness.worker_service.component_service = Arc::new(StaticComponentService {
        components: vec![component.clone()],
        tool_state: Some(state.clone()),
        other_tool_states: Vec::new(),
        tool_queries: Mutex::new(vec![]),
        revision_gate: Mutex::new(None),
    });
    harness.worker_service.agent_types = agent_type_resolver(Arc::new(TestRegistryService {
        removed: false,
        older: Vec::new(),
        provisional_tool_state: Some(state),
        resolved: ResolvedAgentType {
            registered_agent_type: RegisteredAgentType {
                type_id: harness.type_id,
                agent_type: component.metadata.agent_types()[0].clone(),
                implemented_by: RegisteredAgentTypeImplementer {
                    component_id: component.id,
                    component_revision: component.revision,
                    component_name: component.component_name.0.clone(),
                    account_id: component.account_id,
                    account_email: component.account_email.clone(),
                },
            },
            environment_id: harness.environment_id,
            deployment_revision: DeploymentRevision::INITIAL,
            current_deployment_revision: Some(CurrentDeploymentRevision::INITIAL),
        },
    }));
    let auth = scoped_invocation_auth();
    let key = RestHarness::tool_key();
    let mut request = harness.tool_request();
    request.command_path = vec!["forecast".into()];
    request.mode = NativeToolInvocationMode::Schedule;
    let accepted = harness
        .worker_service
        .invoke_tool_rest(
            harness.environment_id,
            request,
            Some(key.clone()),
            auth.clone(),
            Surface::Rest,
        )
        .await
        .expect("the outward middleware command is callable");
    harness.worker_service.component_service = Arc::new(StaticComponentService {
        components: vec![component],
        tool_state: None,
        other_tool_states: Vec::new(),
        tool_queries: Mutex::new(vec![]),
        revision_gate: Mutex::new(None),
    });
    let id = golem_common::model::OwnedInvocationId::new(
        golem_common::model::InvocationOwner::Tool(tool_name.clone()),
        accepted.idempotency_key,
    );
    *harness.worker_client.invocation_summary.lock().unwrap() = Some(invocation_summary_proto(
        id.id(),
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationLifecycleState::Pending,
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationKind::Tool,
        Some("tool:weather/forecast".into()),
    ));
    harness
        .worker_client
        .set_metadata_component_revision(harness.component_revision);
    let direct = harness
        .worker_service
        .get_invocation(
            harness.environment_id,
            &id,
            ClaimVisibility::Hidden,
            auth.clone(),
            Surface::Rest,
        )
        .await
        .expect("the invocation exists and is readable");
    assert_eq!(direct.summary.invocation_id, id.to_string());
    for command in [Some("forecast"), Some("today"), None] {
        let found = harness
            .worker_service
            .lookup_invocations(
                harness.environment_id,
                None,
                &key,
                None,
                Some(&tool_name),
                command,
                auth.clone(),
                Surface::Rest,
            )
            .await
            .expect("lookup must accept the currently callable outward command");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].invocation_id, id.to_string());
        let hosted = harness
            .worker_service
            .lookup_invocations(
                harness.environment_id,
                Some(&harness.keyed_agent_id()),
                &key,
                None,
                Some(&tool_name),
                command,
                auth.clone(),
                Surface::Rest,
            )
            .await
            .unwrap();
        assert_eq!(hosted.len(), 1);
        assert_eq!(
            hosted[0].operation.as_deref(),
            Some("tool:weather/forecast")
        );
    }
}

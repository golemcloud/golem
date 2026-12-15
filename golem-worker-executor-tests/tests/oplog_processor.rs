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

use crate::Tracing;
use crate::active_agents::{ComponentLoadGate, GatedComponentService};
use axum::{Json, Router, routing::post};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    CreateWorkerRequest, ForkWorkerRequest, ProcessOplogEntriesRequest, create_worker_response,
    fork_worker_response, process_oplog_entries_response,
};
use golem_common::agent_key;
use golem_common::model::account::AccountId;
use golem_common::model::agent::{AgentKey, AgentMode, OwnerKind, ParsedAgentKey};
use golem_common::model::caller::Caller;
use golem_common::model::card::parse_polymorphic_permission;
use golem_common::model::component::{ComponentDto, InstalledPlugin, PluginPriority};
use golem_common::model::component_metadata::ComponentProvisionConfig;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::environment_plugin_grant::EnvironmentPluginGrantId;
use golem_common::model::oplog::{OplogEntry, OplogIndex};
use golem_common::model::plugin_registration::PluginRegistrationId;
use golem_common::model::{
    AgentId, AgentInvocation, AgentInvocationPayload, AgentMetadata, AgentStatus, InvocationId,
    OwnedAgentId, StoredAgentInvocationPayload, Timestamp,
};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::component::Component;
use golem_test_framework::dsl::{CALL_TIMEOUT, SETTLE_TIMEOUT, TestDsl, within};
use golem_test_framework::local_http::LocalHttpServer;
use golem_worker_executor::services::oplog::OplogServiceOps;
use golem_worker_executor::services::{
    HasOplogProcessorPlugin, HasOplogService, HasWorkerActivator, UsesAllDeps,
};
use golem_worker_executor::storage::keyvalue::fault_injecting::{
    FaultInjectingKeyValueStorage, KeyValueStorageFaults,
};
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestExecutorOverrides,
    TestWorkerExecutor, WorkerExecutorTestDependencies, callers, start, start_with_overrides,
    test_component,
};
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, test, test_dep, timeout};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use uuid::Uuid;

inherit_test_dep!(Tracing);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(
    #[tagged_as("agent_sdk_rust")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
test_component!(
    processor_component,
    "processor_component",
    "oplog_processor_release",
    "oplog:processor"
);

async fn deliver(
    executor: &TestWorkerExecutor,
    request: ProcessOplogEntriesRequest,
) -> anyhow::Result<()> {
    let response = executor
        .client
        .clone()
        .process_oplog_entries(request)
        .await?
        .into_inner();
    anyhow::ensure!(
        matches!(
            response.result,
            Some(process_oplog_entries_response::Result::Success(_))
        ),
        "processor delivery failed: {response:?}"
    );
    Ok(())
}

/// The caller of an oplog batch: the installer of the processor as the original caller and the
/// source agent as the immediate caller.
fn batch_caller(
    installer: AccountId,
    source: AgentId,
    source_metadata: &AgentMetadata,
    environment_id: EnvironmentId,
) -> Caller {
    Caller {
        original: callers::account_principal(installer),
        immediate: callers::agent_in(
            source,
            source_metadata
                .agent_type_name
                .clone()
                .expect("the source agent has a type"),
            source_metadata.fingerprint,
            environment_id,
        )
        .immediate,
        tokens: Vec::new(),
    }
}

async fn next_callback(
    callbacks: &mut UnboundedReceiver<serde_json::Value>,
) -> anyhow::Result<serde_json::Value> {
    Ok(
        within(SETTLE_TIMEOUT, "the processor callback", callbacks.recv())
            .await?
            .unwrap(),
    )
}

fn finished_count(entries: &[OplogEntry]) -> usize {
    entries
        .iter()
        .filter(|entry| matches!(entry, OplogEntry::AgentInvocationFinished { .. }))
        .count()
}

/// An executor whose component loads wait at `gate` while it is armed.
struct GatedExecutor {
    context: TestContext,
    gate: Arc<ComponentLoadGate>,
    executor: TestWorkerExecutor,
}

impl GatedExecutor {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let gate = Arc::new(ComponentLoadGate::new());
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_component_service: Some(Arc::new({
                    let gate = gate.clone();
                    move |inner| {
                        Arc::new(GatedComponentService {
                            inner,
                            gate: gate.clone(),
                        })
                    }
                })),
                ..Default::default()
            },
        )
        .await?;
        Ok(Self {
            context,
            gate,
            executor,
        })
    }
}

/// The idle `Clock` agent `processor-source` whose oplog the batches carry.
struct SourceAgent {
    component: ComponentDto,
    key: ParsedAgentKey,
    id: OwnedAgentId,
}

async fn start_source_agent(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<SourceAgent> {
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let key = agent_key!("Clock", "processor-source");
    let id = executor.start_agent(&component.id, key.clone()).await?;
    executor
        .wait_for_status(&id, AgentStatus::Idle, CALL_TIMEOUT)
        .await?;
    Ok(SourceAgent { component, key, id })
}

/// The batch that the processor target receives, and the key it was accepted with.
struct AcceptedBatch {
    request: ProcessOplogEntriesRequest,
    target: AgentId,
    target_owned: OwnedAgentId,
    key: InvocationId,
}

fn assert_execution_count(entries: &[OplogEntry], key: &InvocationId, count: usize) {
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry,
                OplogEntry::AgentInvocationStarted { invocation_id, .. } if invocation_id == key
            ))
            .count(),
        count
    );
}

#[test]
#[timeout("3m")]
async fn processor_foreign_secret_results_require_cards_including_mixed_batches(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] provider_component: &PrecompiledComponent,
    #[tagged_as("processor_component")] processor_component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use crate::scope_cards::{ScopeCardAuthority, ScopeCardService, configure_scope_card_root};
    use golem_common::model::agent_secret::{
        AgentSecretId, AgentSecretOwner, AgentSecretRevision, CanonicalAgentSecretPath,
    };
    use golem_common::model::card::StoredCard;
    use golem_common::model::card::owner::EnvironmentOwnerPattern;
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::oplog::PublicOplogEntry;
    use golem_common::schema::{
        NamedFieldType, SchemaGraph, SchemaType, SchemaValue, SecretValuePayload, TypedSchemaValue,
    };
    use golem_service_base::model::agent_secret::AgentSecret;
    use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;

    let context = TestContext::new(last_unique_id);
    let foreign = EnvironmentId::new();
    let local_secret_id = AgentSecretId::new();
    let foreign_secret_id = AgentSecretId::new();
    let environments = Arc::new(TestEnvironmentStateService::default());
    let authority = Arc::new(ScopeCardAuthority::default());
    for (id, name, value) in [
        (context.default_environment_id, "test-env", "local-value"),
        (foreign, "foreign-env", "foreign-value"),
    ] {
        environments.set_agent_secret(AgentSecret {
            id: if id == foreign {
                foreign_secret_id
            } else {
                local_secret_id
            },
            environment_id: id,
            owner: AgentSecretOwner::Environment,
            path: CanonicalAgentSecretPath(vec!["secretPath".into()]),
            revision: AgentSecretRevision::INITIAL,
            destinations: vec![],
            secret_type: SchemaGraph::anonymous(SchemaType::string()),
            secret_value: Some(SchemaValue::String(value.into())),
        });
        environments.set_environment_owner(
            id,
            EnvironmentOwnerPattern::Environment {
                account: "test@golem".into(),
                application: "test-app".try_into().unwrap(),
                environment: name.try_into().unwrap(),
            },
        );
    }
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            create_card_service: Some(Arc::new({
                let authority = authority.clone();
                move || {
                    Arc::new(ScopeCardService {
                        authority: authority.clone(),
                    })
                }
            })),
            environment_state_service: Some(environments.clone()),
            ..Default::default()
        },
    )
    .await?;
    let foreign_grant = parse_polymorphic_permission(
        "secret(test@golem/test-app/foreign-env) @ * : * : secretPath",
    )?;
    let mut providers = Vec::new();
    let mut provider_bindings = Vec::new();
    for (environment, name) in [
        (context.default_environment_id, "local"),
        (foreign, "foreign"),
    ] {
        let component = executor
            .component_dep(&context.default_environment_id, provider_component)
            .unique()
            .update_agent_provision_config("SecretHandleAgent", |config| {
                config.initial_permissions.lower_bound.positive.extend([
                    foreign_grant.clone(),
                    parse_polymorphic_permission(
                        "secret(test@golem/test-app/test-env) @ * : hold : secretPath",
                    )
                    .unwrap(),
                ]);
            })
            .store()
            .await?;
        let key = agent_key!("SecretHandleAgent", name);
        if providers.is_empty() {
            configure_scope_card_root(&authority, &component, &key)?;
        } else {
            authority.add_card(StoredCard::Polymorphic(
                component.metadata.agent_type_provision_configs[&key.agent_type]
                    .initial_permissions
                    .clone(),
            ));
        }
        let id = executor.start_agent(&component.id, key.clone()).await?;
        executor
            .wait_for_status(&id, AgentStatus::Idle, Duration::from_secs(20))
            .await?;
        provider_bindings.push((component, key, environment));
        providers.push(id);
    }
    let metadata = executor.get_worker_metadata(&providers[0]).await?;
    let first_entry = executor
        .stored_oplog(&providers[0].agent_id)
        .await
        .into_iter()
        .next()
        .unwrap();
    let (tx, mut callbacks) = tokio::sync::mpsc::unbounded_channel();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let callback_url = format!("http://{}/batch", listener.local_addr()?);
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().route(
                "/batch",
                post(move |Json(body): Json<serde_json::Value>| {
                    let tx = tx.clone();
                    async move {
                        tx.send(body).unwrap();
                    }
                }),
            ),
        )
        .await
        .unwrap();
    });
    let _server_guard = tokio_util::task::AbortOnDropHandle::new(server);
    for (selection, grant, local_grant, expected) in [
        (vec![0], false, false, Some(vec!["local-value"])),
        (vec![1], false, false, None),
        (vec![1], true, false, Some(vec!["foreign-value"])),
        (vec![0, 1], false, false, None),
        (vec![0, 1], true, false, None),
        (
            vec![0, 1],
            true,
            true,
            Some(vec!["foreign-value", "local-value"]),
        ),
    ] {
        // Returning a handle transfers its resource, so each RPC needs a fresh admitted handle.
        for &index in &selection {
            let (component, key, environment) = &provider_bindings[index];
            executor
                .invoke_and_await_agent(
                    component,
                    key,
                    "set_secret",
                    TypedSchemaValue::new(
                        SchemaGraph::anonymous(SchemaType::record(vec![NamedFieldType {
                            name: "secret".into(),
                            body: SchemaType::secret(Default::default()),
                            metadata: Default::default(),
                        }])),
                        SchemaValue::Record {
                            fields: vec![SchemaValue::Secret(SecretValuePayload {
                                secret_id: if *environment == foreign {
                                    foreign_secret_id.0
                                } else {
                                    local_secret_id.0
                                },
                                environment_id: environment.0.into(),
                                owner: golem_common::schema::schema_value::SecretOwner::Environment,
                                config_key: Some(vec!["secretPath".into()]),
                                resolved_at: jiff::Timestamp::UNIX_EPOCH,
                                category: None,
                            })],
                        },
                    ),
                )
                .await?;
        }
        let processor = executor
            .component_dep(&context.default_environment_id, processor_component)
            .unique()
            .store()
            .await?;
        let processor = deps
            .component_writer
            .get_component_metadata_at_revision(&processor.id, processor.revision)
            .await?;
        let target = OwnedAgentId::new(context.default_environment_id, &AgentId::random_reserved());
        assert!(executor.get_worker_metadata(&target).await.is_err());
        assert!(executor.active_agent(&target).await.is_none());
        assert!(executor.stored_oplog(&target.agent_id).await.is_empty());
        let mut config = ComponentProvisionConfig::default();
        config
            .initial_permissions
            .lower_positive
            .push(parse_polymorphic_permission(
                "agent(?env/*/*) @ * : invoke : *",
            )?);
        if grant {
            config
                .initial_permissions
                .lower_positive
                .push(foreign_grant.clone());
        }
        if local_grant {
            config
                .initial_permissions
                .lower_positive
                .push(parse_polymorphic_permission(
                    "secret(?env) @ * : * : secretPath",
                )?);
        }
        authority.add_card(StoredCard::Polymorphic(config.initial_permissions.clone()));
        deps.component_writer
            .set_component_provision_config(&processor.id, processor.revision, config)
            .await?;
        let mut executions_before = Vec::new();
        for provider in &providers {
            executions_before.push(executor.get_oplog(provider, OplogIndex::INITIAL).await?.iter().filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(parameters) if parameters.method_name.as_deref() == Some("secret_handles"))
            }).count());
        }
        let fetches = environments.agent_secret_revision_calls();
        deliver(
            &executor,
            ProcessOplogEntriesRequest {
                agent_id: Some(target.agent_id.into()),
                component_id: Some(processor.id.into()),
                environment_id: Some(context.default_environment_id.into()),
                component_revision: processor.revision.into(),
                idempotency_key: Some(InvocationId(Uuid::new_v4()).into()),
                account_id: Some(context.account_id.into()),
                config: processor_config(
                    &processor,
                    &[
                        (
                            "callback-url".into(),
                            serde_json::json!(callback_url).to_string(),
                        ),
                        (
                            "secret-provider".into(),
                            serde_json::json!(
                                selection
                                    .iter()
                                    .map(|&index| providers[index].agent_id.to_string())
                                    .collect::<Vec<_>>()
                                    .join(",")
                            )
                            .to_string(),
                        ),
                    ]
                    .into(),
                )?,
                metadata: Some(metadata.clone().try_into().map_err(anyhow::Error::msg)?),
                first_entry_index: 1,
                entries: vec![first_entry.clone().try_into().map_err(anyhow::Error::msg)?],
                auth_ctx: Some(AuthCtx::system().into()),
                caller: Some(callers::anonymous().into()),
            },
        )
        .await?;
        let callback = tokio::time::timeout(Duration::from_secs(30), callbacks.recv())
            .await?
            .unwrap();
        for &index in &selection {
            let executions_after = executor.get_oplog(&providers[index], OplogIndex::INITIAL).await?.iter().filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(parameters) if parameters.method_name.as_deref() == Some("secret_handles"))
            }).count();
            assert_eq!(
                executions_after,
                executions_before[index] + 1,
                "provider RPC must execute, including when admitting its secret result is denied: {callback}"
            );
        }
        if let Some(expected) = expected {
            assert_eq!(
                callback["secret_probe"],
                serde_json::json!({"Ok": expected})
            );
        } else {
            let error = callback["secret_probe"]["Err"]
                .as_str()
                .expect("denied result");
            assert!(
                error.contains("Denied") && error.contains("permission denied"),
                "wrong denial: {error}"
            );
            assert_eq!(
                environments.agent_secret_revision_calls(),
                fetches,
                "denied foreign batch fetched material"
            );
        }
        println!(
            "processor secret admission: providers={selection:?}, foreign_grant={grant}, local_grant={local_grant}, denied={}, material_fetches={}",
            callback["secret_probe"]["Err"].is_string(),
            environments.agent_secret_revision_calls() - fetches,
        );
    }
    Ok(())
}

/// E6 of secret egress: an operator-authorized processor invocation bypasses permission
/// targets, but never the destinations of a secret it substitutes (O1).
#[test]
#[timeout("3m")]
async fn processor_secret_egress_is_limited_to_the_secret_destinations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] provider_component: &PrecompiledComponent,
    #[tagged_as("processor_component")] processor_component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use crate::scope_cards::{ScopeCardAuthority, ScopeCardService, configure_scope_card_root};
    use golem_common::model::agent_secret::{
        AgentSecretId, AgentSecretOwner, AgentSecretRevision, CanonicalAgentSecretPath,
    };
    use golem_common::model::card::{StoredCard, parse_polymorphic_permission};
    use golem_common::model::component_metadata::ComponentProvisionConfig;
    use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue};
    use golem_service_base::model::agent_secret::AgentSecret;
    use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Each server counts the requests that carry the secret value.
    let value = format!("v-gol1141-{}", Uuid::new_v4());
    let counting_server = |value: String| {
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let router = Router::new().fallback(move |headers: axum::http::HeaderMap| {
            let counter = counter.clone();
            let value = value.clone();
            async move {
                if headers
                    .get("x-api-key")
                    .and_then(|header| header.to_str().ok())
                    == Some(&value)
                {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                "ok"
            }
        });
        (hits, router)
    };
    let (allowed_hits, allowed_router) = counting_server(value.clone());
    let (outside_hits, outside_router) = counting_server(value.clone());
    let allowed = LocalHttpServer::serve(allowed_router).await?;
    let outside = LocalHttpServer::serve(outside_router).await?;

    let context = TestContext::new(last_unique_id);
    let environments = Arc::new(TestEnvironmentStateService::default());
    let authority = Arc::new(ScopeCardAuthority::default());
    environments.set_agent_secret(AgentSecret {
        id: AgentSecretId::new(),
        environment_id: context.default_environment_id,
        owner: AgentSecretOwner::Environment,
        path: CanonicalAgentSecretPath(vec!["secretPath".into()]),
        revision: AgentSecretRevision::INITIAL,
        destinations: vec![format!("http://127.0.0.1:{}", allowed.port()).parse()?],
        secret_type: SchemaGraph::anonymous(SchemaType::string()),
        secret_value: Some(SchemaValue::String(value.clone())),
    });
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            create_card_service: Some(Arc::new({
                let authority = authority.clone();
                move || {
                    Arc::new(ScopeCardService {
                        authority: authority.clone(),
                    })
                }
            })),
            environment_state_service: Some(environments.clone()),
            ..Default::default()
        },
    )
    .await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider_component)
        .unique()
        .update_agent_provision_config("SecretHandleAgent", |config| {
            config.initial_permissions.lower_bound.positive.push(
                parse_polymorphic_permission(
                    "secret(test@golem/test-app/test-env) @ * : hold : secretPath",
                )
                .unwrap(),
            );
        })
        .store()
        .await?;
    let provider_key = agent_key!("SecretHandleAgent", "egress-provider");
    configure_scope_card_root(&authority, &provider_component, &provider_key)?;
    let provider = executor
        .start_agent(&provider_component.id, provider_key)
        .await?;
    executor
        .wait_for_status(&provider, AgentStatus::Idle, Duration::from_secs(20))
        .await?;
    let metadata = executor.get_worker_metadata(&provider).await?;
    let first_entry = executor
        .stored_oplog(&provider.agent_id)
        .await
        .into_iter()
        .next()
        .expect("the provider has an oplog");

    let (tx, mut callbacks) = tokio::sync::mpsc::unbounded_channel();
    let callback = LocalHttpServer::serve(Router::new().route(
        "/batch",
        post(move |Json(body): Json<serde_json::Value>| {
            let tx = tx.clone();
            async move {
                tx.send(body).unwrap();
            }
        }),
    ))
    .await?;
    let processor = executor
        .component_dep(&context.default_environment_id, processor_component)
        .unique()
        .store()
        .await?;
    let processor = deps
        .component_writer
        .get_component_metadata_at_revision(&processor.id, processor.revision)
        .await?;
    let mut config = ComponentProvisionConfig::default();
    config
        .initial_permissions
        .lower_positive
        .push(parse_polymorphic_permission(
            "agent(?env/*/*) @ * : invoke : *",
        )?);
    authority.add_card(StoredCard::Polymorphic(config.initial_permissions.clone()));
    deps.component_writer
        .set_component_provision_config(&processor.id, processor.revision, config)
        .await?;

    let processor_agent =
        OwnedAgentId::new(context.default_environment_id, &AgentId::random_reserved());
    deliver(
        &executor,
        ProcessOplogEntriesRequest {
            agent_id: Some(processor_agent.agent_id.into()),
            component_id: Some(processor.id.into()),
            environment_id: Some(context.default_environment_id.into()),
            component_revision: processor.revision.into(),
            idempotency_key: Some(InvocationId(Uuid::new_v4()).into()),
            account_id: Some(context.account_id.into()),
            config: processor_config(
                &processor,
                &[
                    (
                        "callback-url".into(),
                        serde_json::json!(callback.url("/batch")).to_string(),
                    ),
                    (
                        "secret-provider".into(),
                        serde_json::json!(provider.agent_id.to_string()).to_string(),
                    ),
                    (
                        "egress-probe-url".into(),
                        serde_json::json!(format!("{},{}", allowed.url("/"), outside.url("/")))
                            .to_string(),
                    ),
                ]
                .into(),
            )?,
            metadata: Some(metadata.try_into().map_err(anyhow::Error::msg)?),
            first_entry_index: 1,
            entries: vec![first_entry.try_into().map_err(anyhow::Error::msg)?],
            auth_ctx: Some(AuthCtx::system().into()),
            caller: Some(callers::anonymous().into()),
        },
    )
    .await?;
    let batch = tokio::time::timeout(Duration::from_secs(30), callbacks.recv())
        .await?
        .unwrap();

    assert_eq!(
        batch["egress_probe"],
        serde_json::json!({"Ok": [{"Ok": 200}, {"Err": "egress-auth:destination"}]}),
        "operator authority reaches the destination and nothing else"
    );
    assert_eq!(allowed_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        outside_hits.load(Ordering::SeqCst),
        0,
        "no value may reach a non-destination"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn processor_reserved_id_is_rejected_at_ingress(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let GatedExecutor {
        context, executor, ..
    } = GatedExecutor::start(deps, last_unique_id).await?;
    let source = start_source_agent(&executor, &context, host_api_tests).await?;
    let reserved = OwnedAgentId::new(context.default_environment_id, &AgentId::random_reserved());

    // Ordinary ingress must not turn a reserved processor identity into an agent.
    let creation = executor
        .client
        .clone()
        .create_worker(CreateWorkerRequest {
            constructor: Some(
                AgentKey::new(source.key.agent_type.clone(), source.key.parameters.clone())?
                    .try_into()
                    .map_err(anyhow::Error::msg)?,
            ),
            unkeyed_id: Some(reserved.agent_id.into()),
            component_id: Some(source.component.id.into()),
            component_owner_account_id: Some(context.account_id.into()),
            environment_id: Some(context.default_environment_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        })
        .await?
        .into_inner();
    assert!(matches!(
        creation.result,
        Some(create_worker_response::Result::Failure(_))
    ));
    assert!(executor.get_worker_metadata(&reserved).await.is_err());
    Ok(())
}

fn processor_config(
    processor: &Component,
    parameters: &std::collections::BTreeMap<String, String>,
) -> anyhow::Result<Vec<golem_api_grpc::proto::golem::worker::TypedAgentConfigEntry>> {
    processor
        .metadata
        .oplog_processor_config()
        .expect("processor declares config")
        .fill(parameters, "test-installation")?
        .into_iter()
        .map(TryInto::try_into)
        .collect::<Result<_, String>>()
        .map_err(anyhow::Error::msg)
}

/// The service acknowledges durable acceptance of a batch before loading the processor
/// component: the batch is pending, not executed, while the component load is held.
async fn accept_without_loading(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    gate: &ComponentLoadGate,
    source: &SourceAgent,
    processor: &Component,
    callbacks: &mut UnboundedReceiver<serde_json::Value>,
    callback_url: String,
) -> anyhow::Result<AcceptedBatch> {
    let metadata = executor.get_worker_metadata(&source.id).await?;
    let source_entries = executor.stored_oplog(&source.id.agent_id).await;
    let seed = executor.active_agent(&source.id).await.unwrap().primary();
    let source_metadata = seed.get_latest_worker_metadata().await;
    let dispatcher = seed.all().oplog_processor_plugin();
    let oplog_service = seed.all().oplog_service();
    drop(seed);
    // Another account than the one that created the source agent installs the processor.
    let installer = AccountId::new();
    let batch_caller = batch_caller(
        installer,
        source.id.agent_id,
        &source_metadata,
        context.default_environment_id,
    );
    let plugin = InstalledPlugin {
        installation_id: Default::default(),
        installation_name: "test-installation".to_string(),
        environment_plugin_grant_id: Some(EnvironmentPluginGrantId::new()),
        priority: PluginPriority(0),
        parameters: [
            (
                "callback-url".to_string(),
                serde_json::json!(callback_url).to_string(),
            ),
            (
                "settings".to_string(),
                serde_json::json!({"batchLimit": 17, "labels": ["west", "staging"]}).to_string(),
            ),
        ]
        .into(),
        plugin_registration_id: Some(PluginRegistrationId::new()),
        plugin_name: "processor-owner-test".to_string(),
        plugin_version: "1".to_string(),
        oplog_processor_component_id: Some(processor.id),
        oplog_processor_component_revision: Some(processor.revision),
        installed_by: installer,
    };
    let target = dispatcher
        .resolve_target(context.default_environment_id, &plugin)
        .await?;
    assert!(dispatcher.is_local(&target).await?);
    let target_owned = OwnedAgentId::new(context.default_environment_id, &target);
    let mut request = ProcessOplogEntriesRequest {
        agent_id: Some(target.into()),
        component_id: Some(processor.id.into()),
        environment_id: Some(context.default_environment_id.into()),
        component_revision: processor.revision.into(),
        idempotency_key: Some(InvocationId(Uuid::new_v4()).into()),
        account_id: Some(context.account_id.into()),
        config: processor_config(processor, &plugin.parameters)?,
        metadata: Some(metadata.try_into().map_err(anyhow::Error::msg)?),
        first_entry_index: 1,
        entries: source_entries
            .into_iter()
            .take(1)
            .map(TryInto::try_into)
            .collect::<Result<_, _>>()
            .map_err(anyhow::Error::msg)?,
        auth_ctx: Some(AuthCtx::system().into()),
        caller: Some(batch_caller.clone().into()),
    };
    let mut user_request = request.clone();
    user_request.auth_ctx = Some(executor.auth_ctx().into());
    let rejected = executor
        .client
        .clone()
        .process_oplog_entries(user_request)
        .await?
        .into_inner();
    assert!(matches!(
        rejected.result,
        Some(process_oplog_entries_response::Result::Failure(_))
    ));
    assert!(executor.get_worker_metadata(&target_owned).await.is_err());

    gate.arm();
    dispatcher
        .send(
            source_metadata,
            &plugin,
            &target,
            OplogIndex::INITIAL,
            vec![executor.stored_oplog(&source.id.agent_id).await.remove(0)],
        )
        .await?;
    drop(dispatcher);
    gate.entered().await;
    let accepted = executor.stored_oplog(&target).await;
    let (key, payload) = accepted
        .iter()
        .find_map(|entry| match entry {
            OplogEntry::PendingAgentInvocation {
                invocation_id,
                payload,
                ..
            } => Some((*invocation_id, payload.clone())),
            _ => None,
        })
        .expect("local dispatch must durably accept the batch");
    request.idempotency_key = Some(key.into());
    // The batch runs with the installer as the original caller and the source agent as the
    // immediate caller, never as the source agent's creator or as the processor itself.
    let StoredAgentInvocationPayload::ProcessOplogEntries { caller, .. } = oplog_service
        .download_payload(
            &OwnedAgentId::new(context.default_environment_id, &target),
            AgentMode::Durable,
            payload,
        )
        .await
        .map_err(anyhow::Error::msg)?
    else {
        panic!("the pending invocation is not an oplog batch");
    };
    assert_eq!(caller, batch_caller);
    let OplogEntry::Create { parameters, .. } = &accepted[0] else {
        panic!("missing Create")
    };
    // The first batch creates the processor.
    assert_eq!(parameters.create_request.caller, batch_caller);
    assert_eq!(parameters.owner_kind, OwnerKind::OplogProcessor);
    assert_eq!(parameters.agent_mode, AgentMode::Durable);
    assert!(parameters.agent_type_name.is_none());
    assert!(parameters.canonical_key.is_none());
    assert!(accepted.iter().any(|entry| matches!(entry,
        OplogEntry::PendingAgentInvocation { invocation_id, .. } if invocation_id == &key
    )));
    assert_execution_count(&accepted, &key, 0);
    assert!(callbacks.try_recv().is_err());
    Ok(AcceptedBatch {
        request,
        target,
        target_owned,
        key,
    })
}

/// Shard recovery of the restarted executor runs the accepted batch once, and the processor
/// owner cannot be forked. Returns the callback that the batch sent.
async fn recover_accepted_batch(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    source: &SourceAgent,
    batch: &AcceptedBatch,
    callbacks: &mut UnboundedReceiver<serde_json::Value>,
) -> anyhow::Result<serde_json::Value> {
    let callback = next_callback(callbacks).await?;
    assert_eq!(callback["source_worker_id"], source.id.agent_id.to_string());
    assert_eq!(callback["agent_type"], "Clock");
    assert_eq!(callback["account_id"], context.account_id.to_string());
    assert_eq!(callback["first_entry_index"], 1);
    assert_eq!(callback["entry_count"], 1);
    assert_eq!(
        callback["initializer_config_denied"], true,
        "the host denied config access from the processor's initializer"
    );
    assert_eq!(
        callback["settings"],
        serde_json::json!({"batch_limit": 17, "labels": ["west", "staging"]})
    );
    executor
        .wait_for_status(&batch.target_owned, AgentStatus::Idle, CALL_TIMEOUT)
        .await?;
    let completed = executor.stored_oplog(&batch.target).await;
    assert_execution_count(&completed, &batch.key, 1);

    let cut = OplogIndex::from_u64(completed.len() as u64);
    assert!(cut >= OplogIndex::INITIAL.next());
    // Processor owners cannot be forked, regardless of the target's agent type.
    let fork_target = OwnedAgentId::new(
        context.default_environment_id,
        &AgentId::random(source.id.agent_id.type_id().unwrap()),
    );
    let fork = executor
        .client
        .clone()
        .fork_worker(ForkWorkerRequest {
            source_agent_id: Some(batch.target.into()),
            target_agent_id: Some(fork_target.agent_id.into()),
            oplog_index_cutoff: cut.into(),
            environment_id: Some(context.default_environment_id.into()),
            component_owner_account_id: Some(context.account_id.into()),
            component_owner_account_email: "test@golem".to_string(),
            auth_ctx: Some(executor.auth_ctx().into()),
            caller: Some(callers::anonymous().into()),
            expected_fingerprint: None,
            never_live: false,
        })
        .await?
        .into_inner();
    let Some(fork_worker_response::Result::Failure(error)) = fork.result else {
        panic!("oplog-processor owners must not be forked: {fork:?}")
    };
    assert_eq!(
        WorkerExecutorError::try_from(error).map_err(anyhow::Error::msg)?,
        WorkerExecutorError::invalid_request("Only component-agent owners can be forked")
    );
    assert!(executor.get_worker_metadata(&fork_target).await.is_err());
    assert!(
        executor
            .stored_oplog(&fork_target.agent_id)
            .await
            .is_empty()
    );
    assert!(!executor.worker_is_cached(&fork_target).await);
    Ok(callback)
}

/// A repeated delivery of the batch is deduplicated, a changed one with the same key is
/// rejected, and a fresh key runs the batch again. Returns the fresh key.
async fn deduplicate_batches(
    executor: &TestWorkerExecutor,
    batch: &AcceptedBatch,
    callback: &serde_json::Value,
    callbacks: &mut UnboundedReceiver<serde_json::Value>,
) -> anyhow::Result<InvocationId> {
    deliver(executor, batch.request.clone()).await?;
    let mut changed = batch.request.clone();
    changed.metadata.as_mut().unwrap().retry_count += 1;
    let rejected = executor
        .client
        .clone()
        .process_oplog_entries(changed)
        .await?
        .into_inner();
    assert!(matches!(
        &rejected.result,
        Some(process_oplog_entries_response::Result::Failure(_))
    ));
    assert!(format!("{rejected:?}").contains("IdempotencyConflict"));
    let fresh_key = InvocationId(Uuid::new_v4());
    let mut fresh = batch.request.clone();
    fresh.idempotency_key = Some(fresh_key.into());
    deliver(executor, fresh).await?;
    let next = next_callback(callbacks).await?;
    assert_eq!(&next, callback);
    executor
        .wait_for_status(&batch.target_owned, AgentStatus::Idle, CALL_TIMEOUT)
        .await?;
    let completed = executor.stored_oplog(&batch.target).await;
    assert_execution_count(&completed, &batch.key, 1);
    assert_execution_count(&completed, &fresh_key, 1);
    assert_eq!(finished_count(&completed), 2);
    assert!(
        callbacks.try_recv().is_err(),
        "a duplicate batch repeated the HTTP effect"
    );
    Ok(fresh_key)
}

/// After a restart, a repeated delivery of a completed batch is deduplicated, and a fresh key
/// runs the batch again.
async fn deduplicate_after_restart(
    executor: &TestWorkerExecutor,
    batch: AcceptedBatch,
    fresh_key: &InvocationId,
    callback: &serde_json::Value,
    callbacks: &mut UnboundedReceiver<serde_json::Value>,
) -> anyhow::Result<()> {
    deliver(executor, batch.request.clone()).await?;
    let after_restart_key = InvocationId(Uuid::new_v4());
    let mut after_restart = batch.request;
    after_restart.idempotency_key = Some(after_restart_key.into());
    deliver(executor, after_restart).await?;
    let after_restart_callback = next_callback(callbacks).await?;
    assert_eq!(&after_restart_callback, callback);
    executor
        .wait_for_status(&batch.target_owned, AgentStatus::Idle, CALL_TIMEOUT)
        .await?;
    let reconstructed = executor.stored_oplog(&batch.target).await;
    assert_execution_count(&reconstructed, &batch.key, 1);
    assert_execution_count(&reconstructed, fresh_key, 1);
    assert_execution_count(&reconstructed, &after_restart_key, 1);
    assert_eq!(finished_count(&reconstructed), 3);
    assert!(
        callbacks.try_recv().is_err(),
        "completed replay repeated the HTTP effect"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn processor_only_owner_recovers_accepted_batch_and_deduplicates(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("processor_component")] processor_component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let GatedExecutor {
        context,
        gate,
        executor,
    } = GatedExecutor::start(deps, last_unique_id).await?;
    let processor = executor
        .component_dep(&context.default_environment_id, processor_component)
        .unique()
        .store()
        .await?;
    let mut config = ComponentProvisionConfig::default();
    config
        .env
        .insert("PROBE_PROCESSOR_CONFIG_ON_INIT".into(), "1".into());
    config
        .initial_permissions
        .lower_positive
        .push(parse_polymorphic_permission(
            "env(?agent) @ * : read : PROBE_PROCESSOR_CONFIG_ON_INIT",
        )?);
    deps.component_writer
        .set_component_provision_config(&processor.id, processor.revision, config)
        .await?;
    let processor = deps
        .component_writer
        .get_component_metadata_at_revision(&processor.id, processor.revision)
        .await?;
    let source = start_source_agent(&executor, &context, host_api_tests).await?;
    let (callbacks_tx, mut callbacks) = unbounded_channel();
    let server = LocalHttpServer::serve(Router::new().route(
        "/batch",
        post(move |Json(body): Json<serde_json::Value>| {
            let callbacks_tx = callbacks_tx.clone();
            async move {
                callbacks_tx.send(body).unwrap();
            }
        }),
    ))
    .await?;

    let batch = accept_without_loading(
        &executor,
        &context,
        &gate,
        &source,
        &processor,
        &mut callbacks,
        server.url("/batch"),
    )
    .await?;

    // Do not resubmit or explicitly resume: shard recovery must rediscover this work.
    drop(executor);
    let executor = start(deps, &context).await?;
    let callback =
        recover_accepted_batch(&executor, &context, &source, &batch, &mut callbacks).await?;

    let fresh_key = deduplicate_batches(&executor, &batch, &callback, &mut callbacks).await?;

    let executor = executor.restart(Teardown::Drop).await?;
    deduplicate_after_restart(&executor, batch, &fresh_key, &callback, &mut callbacks).await?;
    Ok(())
}

#[test]
#[timeout("120s")]
async fn processor_committed_admission_survives_owner_retirement(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("processor_component")] processor_component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let faults = KeyValueStorageFaults::default();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_key_value_storage: Some(Arc::new({
                let faults = faults.clone();
                move |inner| Arc::new(FaultInjectingKeyValueStorage::new(inner, faults.clone()))
            })),
            ..Default::default()
        },
    )
    .await?;
    let source_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let processor = executor
        .component_dep(&context.default_environment_id, processor_component)
        .store()
        .await?;
    let source = executor
        .start_agent(
            &source_component.id,
            agent_key!("Clock", "provisional-admission-source"),
        )
        .await?;
    executor
        .wait_for_status(&source, AgentStatus::Idle, CALL_TIMEOUT)
        .await?;
    let seed = executor.active_agent(&source).await.unwrap().primary();
    let metadata = seed.get_latest_worker_metadata().await;
    seed.stop_if_idle().await;
    // Keep the service graph, but make the processor the only cached owner that the
    // public environment-unload boundary will retire.
    executor.active_agents().remove(&source).await;
    let target = AgentId::random_reserved();
    let target_owned = OwnedAgentId::new(context.default_environment_id, &target);
    let key = InvocationId(Uuid::new_v4());
    let batch_caller = batch_caller(
        AccountId::new(),
        source.agent_id,
        &metadata,
        context.default_environment_id,
    );
    // Recovery-index publication follows the durable PendingAgentInvocation commit,
    // while admission still holds the lifecycle lock.
    let gate = faults.pause_next("add");
    let activator = seed.all().worker_activator();
    let admission = tokio::spawn({
        let target_owned = target_owned.clone();
        let batch_caller = batch_caller.clone();
        async move {
            activator
                .enqueue_oplog_processor(
                    &target_owned,
                    processor.id,
                    processor.revision,
                    AgentInvocation::ProcessOplogEntries {
                        idempotency_key: key,
                        account_id: metadata.created_by,
                        config: Vec::new(),
                        metadata: metadata.into(),
                        first_entry_index: OplogIndex::INITIAL,
                        caller: batch_caller,
                        entries: vec![OplogEntry::GrowMemory {
                            timestamp: Timestamp::now_utc(),
                            delta: 1,
                        }],
                    },
                )
                .await
        }
    });
    gate.entered().await;
    let accepted = executor.stored_oplog(&target).await;
    assert!(
        accepted.iter().any(|entry| matches!(entry,
            OplogEntry::PendingAgentInvocation { invocation_id, .. } if invocation_id == &key
        )),
        "the gate must follow durable acceptance"
    );
    // The batch keeps the caller that its sender built.
    let payload = accepted
        .iter()
        .find_map(|entry| match entry {
            OplogEntry::PendingAgentInvocation {
                invocation_id,
                operation,
                payload,
                ..
            } if invocation_id == &key => Some((operation.clone(), payload.clone())),
            _ => None,
        })
        .expect("the pending batch is in the oplog");
    // The payload is stored inline or externally: read it through the oplog service either way.
    let (operation, payload) = payload;
    let recorded = seed
        .all()
        .oplog_service()
        .download_payload(&target_owned, AgentMode::Durable, payload)
        .await
        .expect("the pending batch payload reads")
        .with_operation(*operation)
        .expect("the pending batch payload matches its operation");
    let AgentInvocationPayload::ProcessOplogEntries { caller, .. } = recorded else {
        panic!("the pending invocation is not an oplog batch");
    };
    assert_eq!(caller, batch_caller);
    let active = executor.active_agents();
    let retirement = active.unload_environment(context.default_environment_id);
    tokio::pin!(retirement);
    // The uncontended cache snapshot reaches retirement synchronously; retirement
    // records its cancellation before it waits for admission's lifecycle lock.
    assert!(futures::poll!(&mut retirement).is_pending());
    gate.release();
    let ((), result) = tokio::join!(retirement, admission);
    let result = result?;
    assert!(
        result.is_ok(),
        "committed processor batch was returned as rejected: {result:?}"
    );
    Ok(())
}

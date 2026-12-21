use golem_common::model::account::AccountSummary;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::agent_config::CanonicalAgentConfigPath;
use golem_common::model::application::{ApplicationCreation, ApplicationName};
use golem_common::model::component::{
    AgentTypeProvisionConfigCreation, ComponentCreation, ComponentName, ComponentUpdate,
    ToolDeploymentConfigCreation, ToolDeploymentConfigUpdate, ToolProvisionConfigCreation,
    ToolProvisionConfigUpdate,
};
use golem_common::model::deployment::{
    DeploymentCreation, DeploymentPlan, DeploymentRevision, DeploymentVersion,
};
use golem_common::model::diff::{self, Hashable};
use golem_common::model::environment::{Environment, EnvironmentCreation, EnvironmentName};
use golem_common::model::environment_tool_grant::EnvironmentToolGrantCreation;
use golem_common::model::tool::{
    ConfigKeyScope, RemoteToolDeployment, ToolBindingInput, ToolBindingOwner,
    ToolDeclarationConfig, ToolName, ToolProvisionConfig, ToolRegistration, ToolSource,
};
use golem_common::model::tool_middleware::{ToolMiddlewareInstallation, ToolMiddlewareMergeMode};
use golem_common::model::tool_release::{
    SystemToolAvailability, ToolRelease, ToolReleaseById, ToolReleaseOrigin, ToolReleaseReference,
    tool_source_digest,
};
use golem_component_host::extraction::extract_component_metadata_from_bytes;
use golem_registry_service::bootstrap::Services;
use golem_registry_service::config::{
    ComponentCompilationConfig, LoginConfig, RegistryServiceConfig,
};
use golem_registry_service::repo::deployment::{DbDeploymentRepo, DeploymentRepo};
use golem_registry_service::services::deployment::{DeployValidationError, DeploymentWriteError};
use golem_registry_service::services::native_tool_catalog::NativeToolDescriptor;
use golem_registry_service::services::tool_release::ToolReleaseError;
use golem_schema::Empty;
use golem_service_base::config::BlobStorageConfig;
use golem_service_base::db::sqlite::SqlitePool;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::component::Component;
use golem_service_support::config::{DbConfig, DbSqliteConfig};
use std::collections::{BTreeMap, BTreeSet};
use test_r::{test, timeout};
use tokio::task::JoinSet;

#[test]
fn registry_native_fixture_matches_executor_registration() {
    let name = ToolName::try_from("native-durable-helper").unwrap();
    let descriptor = test_native_descriptor(&name, "1.0.0");
    let executor_definition = golem_worker_executor_test_utils::native_test_helper_definition(
        std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    );

    assert_eq!(descriptor.release_name, name);
    assert_eq!(descriptor.definition, executor_definition);
    assert_eq!(descriptor.definition.id, "executor-native-helper");
    assert_eq!(
        descriptor.definition.tool.name(),
        Some(descriptor.release_name.as_str())
    );
}

struct NativeFixture {
    services: Services,
    environment: Environment,
    caller: Component,
    agent: AgentTypeName,
    release: ToolRelease,
    release_owner: AccountSummary,
    auth: AuthCtx,
    _directory: tempfile::TempDir,
    _tasks: JoinSet<anyhow::Result<()>>,
}

impl NativeFixture {
    async fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let config = RegistryServiceConfig {
            db: DbConfig::Sqlite(DbSqliteConfig {
                database: directory
                    .path()
                    .join("registry.db")
                    .to_string_lossy()
                    .into_owned(),
                max_connections: 4,
                foreign_keys: true,
            }),
            login: LoginConfig::Disabled(Empty {}),
            blob_storage: BlobStorageConfig::default_in_memory(),
            component_compilation: ComponentCompilationConfig::Disabled(Empty {}),
            ..Default::default()
        };
        let owner = &config.initial_accounts["builtin_tool_owner"];
        let consumer = &config.initial_accounts["root"];
        let mut tasks = JoinSet::new();
        let services = Services::new_without_component_builtins(&config, &mut tasks)
            .await
            .unwrap();
        let auth = services
            .auth_service
            .authenticate_token(consumer.token.clone().unwrap())
            .await
            .unwrap();
        let release_owner = AccountSummary {
            id: owner.id,
            name: owner.name.clone(),
            email: owner.email.clone(),
        };
        services
            .native_tool_catalog
            .provision(
                vec![test_native_descriptor(
                    &"native-durable-helper".parse().unwrap(),
                    "1.0.0",
                )],
                release_owner.clone(),
                &services.tool_release_service,
            )
            .await
            .unwrap();
        let release = services.native_tool_catalog.active().remove(0).release;
        let app = services
            .application_service
            .create(
                consumer.id,
                ApplicationCreation {
                    name: ApplicationName("native-consumer".into()),
                },
                &auth,
            )
            .await
            .unwrap();
        let environment = services
            .environment_service
            .create(
                app.id,
                EnvironmentCreation {
                    name: EnvironmentName("native-tests".into()),
                    compatibility_check: false,
                    tool_compatibility_mode: Default::default(),
                    version_check: false,
                    security_overrides: false,
                },
                &auth,
            )
            .await
            .unwrap();
        let wasm = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../test-components/golem_it_tool_streaming_rust_caller_release.wasm"
        ))
        .expect("build the tool-streaming caller before running this test");
        let metadata = extract_component_metadata_from_bytes(&wasm, true, true)
            .await
            .unwrap();
        let agent_type = metadata
            .agent_types
            .into_iter()
            .find(|agent| agent.type_name.0 == "ToolStreamingCaller")
            .expect("the real caller component must export ToolStreamingCaller");
        let agent = agent_type.type_name.clone();
        let caller = services
            .component_write_service
            .create(
                environment.id,
                ComponentCreation {
                    oplog_processor_config: None,
                    package_metadata: None,
                    component_name: ComponentName("golem-it:tool-streaming-rust-caller".into()),
                    component_provision_config: Default::default(),
                    agent_types: vec![agent_type],
                    agent_type_provision_configs: BTreeMap::from([(
                        agent.clone(),
                        AgentTypeProvisionConfigCreation {
                            initial_permissions: Default::default(),
                            env: BTreeMap::new(),
                            config: vec![],
                            plugin_installations: vec![],
                            files: BTreeMap::new(),
                        },
                    )]),
                    tools: vec![],
                    tool_deployment_configs: BTreeMap::new(),
                    tool_middlewares: vec![],
                    tool_middleware_provision_configs: BTreeMap::new(),
                },
                wasm,
                None,
                &auth,
            )
            .await
            .unwrap();
        Self {
            services,
            environment,
            caller,
            agent,
            release,
            release_owner,
            auth,
            _directory: directory,
            _tasks: tasks,
        }
    }

    async fn plan(&self) -> DeploymentPlan {
        self.services
            .deployment_service
            .get_current_deployment_plan(self.environment.id, &self.auth)
            .await
            .unwrap()
    }

    async fn grant(&self) {
        let granted = self
            .services
            .environment_tool_grant_service
            .create(
                self.environment.id,
                EnvironmentToolGrantCreation {
                    release: ToolReleaseReference::ById(ToolReleaseById {
                        release_id: self.release.id,
                    }),
                    automatic: false,
                },
                &self.auth,
            )
            .await
            .unwrap();
        assert!(!granted.grant.protected);
        assert!(!granted.grant.automatic);
        assert_eq!(granted.grant.tool_release_id, self.release.id);
    }

    fn declaration(&self, name: &str, marker: &str) -> RemoteToolDeployment {
        RemoteToolDeployment {
            name: name.parse().unwrap(),
            release: ToolReleaseReference::ById(ToolReleaseById {
                release_id: self.release.id,
            }),
            configuration: ToolDeclarationConfig {
                tools: Default::default(),
                provision: ToolProvisionConfig {
                    config: serde_json::json!({"marker": marker}).into(),
                    env: BTreeMap::from([("OWNER_MARKER".into(), marker.into())]),
                    ..Default::default()
                },
                binding: ToolBindingInput {
                    parameters: serde_json::json!({"marker": marker}).into(),
                    config_keys_readable: readable_scope("allowed"),
                    ..Default::default()
                },
                initial_permissions: Default::default(),
            },
            agents: BTreeSet::from([self.agent.clone()]),
            components: BTreeSet::from([self.caller.component_name.clone()]),
        }
    }

    fn request(
        &self,
        plan: &DeploymentPlan,
        declarations: Vec<RemoteToolDeployment>,
        version: &str,
    ) -> DeploymentCreation {
        let mut target = plan.to_diffable();
        target.remote_tools.clear();
        for declaration in &declarations {
            target.remote_tools.insert(
                declaration.name.to_string(),
                diff::RemoteToolDeployment {
                    tool: self.release.definition.name().unwrap().parse().unwrap(),
                    release_id: self.release.id,
                    version: self.release.version.clone(),
                    source_digest: tool_source_digest(&self.release.source),
                    owner_account_id: self.release.owner_account_id,
                    owner_account_email: self.release_owner.email.clone(),
                    metadata_version: self.release.metadata_version.clone(),
                    metadata_digest: self.release.metadata_digest,
                    provision: (&declaration.configuration.provision).into(),
                    initial_permissions: declaration.configuration.initial_permissions.clone(),
                    binding: declaration.configuration.binding.clone(),
                    agents: declaration.agents.clone(),
                    components: declaration.components.clone(),
                }
                .into(),
            );
        }
        DeploymentCreation {
            current_revision: plan.current_revision,
            expected_deployment_hash: target.hash().unwrap(),
            version: DeploymentVersion(version.into()),
            remote_tools: declarations,
            mcp_imports: vec![],
            publish_tools: vec![],
            publish_tool_middlewares: vec![],
            remote_tool_middlewares: vec![],
            universal_tool_middlewares: vec![],
            environment_tool_middleware_bindings: BTreeMap::new(),
            agent_tool_middleware_bindings: BTreeMap::new(),
            agent_secret_defaults: vec![],
            quota_resource_defaults: vec![],
            retry_policy_defaults: vec![],
            replace_incompatible_agent_secrets: false,
        }
    }
}

#[test]
#[timeout("120s")]
async fn native_release_requires_explicit_environment_grant_and_declaration() {
    let fixture = NativeFixture::new().await;
    assert!(fixture.release.immutable);
    assert_eq!(fixture.release.origin, ToolReleaseOrigin::ProtectedSystem);
    assert_eq!(
        fixture.release.system_availability,
        Some(SystemToolAvailability::Grantable)
    );
    assert!(
        fixture
            .services
            .environment_tool_grant_service
            .list_in_environment(fixture.environment.id, &fixture.auth)
            .await
            .unwrap()
            .is_empty()
    );

    let plan = fixture.plan().await;
    let omitted = fixture
        .services
        .deployment_write_service
        .create_deployment(
            fixture.environment.id,
            fixture.request(&plan, vec![], "omitted"),
            &fixture.auth,
        )
        .await
        .unwrap();
    let state = fixture
        .services
        .deployment_service
        .get_tool_deployment_state_at_revision(fixture.environment.id, omitted.revision)
        .await
        .unwrap()
        .unwrap();
    assert!(state.registered_tools.is_empty());
    assert!(state.tool_bindings.is_empty());

    let plan = fixture.plan().await;
    for name in [fixture.release.name.as_str(), "native-alias"] {
        let declaration = fixture.declaration(name, "ungranted");
        let error = fixture
            .services
            .deployment_write_service
            .create_deployment(
                fixture.environment.id,
                fixture.request(&plan, vec![declaration.clone()], "ungranted"),
                &fixture.auth,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, DeploymentWriteError::DeploymentValidationFailed(errors)
            if errors.iter().any(|error| matches!(error,
                DeployValidationError::RemoteToolUnavailable { tool_name } if tool_name == &declaration.name
            )))
        );
    }
    fixture.grant().await;
    let unchanged = fixture
        .services
        .deployment_write_service
        .create_deployment(
            fixture.environment.id,
            fixture.request(&plan, vec![], "granted-but-omitted"),
            &fixture.auth,
        )
        .await
        .unwrap_err();
    assert!(matches!(unchanged, DeploymentWriteError::NoOpDeployment));
    let state = fixture
        .services
        .deployment_service
        .get_tool_deployment_state_at_revision(fixture.environment.id, omitted.revision)
        .await
        .unwrap()
        .unwrap();
    assert!(state.registered_tools.is_empty());
    assert!(state.tool_bindings.is_empty());
    assert_eq!(
        fixture
            .services
            .environment_tool_grant_service
            .list_in_environment(fixture.environment.id, &fixture.auth)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[test]
#[timeout("120s")]
async fn native_aliases_pin_one_implementation_with_shared_declaration_configuration() {
    let fixture = NativeFixture::new().await;
    fixture.grant().await;
    let plan = fixture.plan().await;
    let first = fixture.declaration("native-first", "first");
    let mut second = fixture.declaration("native-second", "second");
    second.configuration.initial_permissions = serde_json::from_value(serde_json::json!({
        "lowerBound": {"positive": ["filesystem(?agent) @ * : read : /native-cache/**"], "negative": []},
        "upperBound": {"positive": ["filesystem(?agent) @ * : read : /native-cache/**"], "negative": []}
    })).unwrap();
    let duplicate = fixture
        .services
        .deployment_write_service
        .create_deployment(
            fixture.environment.id,
            fixture.request(&plan, vec![first.clone(), first.clone()], "duplicate"),
            &fixture.auth,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(duplicate, DeploymentWriteError::DuplicateRemoteToolName(name) if name == first.name)
    );

    for agent_scope in [false, true] {
        let mut request = fixture.request(&plan, vec![first.clone()], "dynamic-policy");
        let binding = ToolBindingInput {
            middleware: Some(vec![]),
            middleware_merge_mode: Some(ToolMiddlewareMergeMode::Replace),
            ..Default::default()
        };
        if agent_scope {
            request.agent_tool_middleware_bindings.insert(
                fixture.agent.clone(),
                BTreeMap::from([(first.name.clone(), binding)]),
            );
        } else {
            request
                .environment_tool_middleware_bindings
                .insert(first.name.clone(), binding);
        }
        let error = fixture
            .services
            .deployment_write_service
            .create_deployment(fixture.environment.id, request, &fixture.auth)
            .await
            .unwrap_err();
        let expected_message = if agent_scope {
            "caller middleware cannot override a tool declaration; configure MCP middleware in the environment binding"
        } else {
            "dynamic middleware bindings can only target MCP tools"
        };
        assert!(
            matches!(error, DeploymentWriteError::DeploymentValidationFailed(errors)
            if errors.iter().any(|error| matches!(error, DeployValidationError::ToolMiddleware { tool_name: Some(name), message, .. }
                if name == &first.name && message == expected_message)))
        );
    }

    let request = fixture.request(&plan, vec![first.clone(), second.clone()], "aliases");
    let expected_hash = request.expected_deployment_hash;
    let deployment = fixture
        .services
        .deployment_write_service
        .create_deployment(fixture.environment.id, request, &fixture.auth)
        .await
        .unwrap();
    assert_eq!(deployment.deployment_hash, expected_hash);
    let state = fixture
        .services
        .deployment_service
        .get_tool_deployment_state_at_revision(fixture.environment.id, deployment.revision)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.registered_tools.len(), 2);
    for declaration in [&first, &second] {
        let registered = &state.registered_tools[&declaration.name].registration;
        assert_eq!(registered.name, declaration.name);
        assert_eq!(registered.release_id, Some(fixture.release.id));
        assert_eq!(registered.source, fixture.release.source);
        assert_eq!(registered.definition, fixture.release.definition);
        assert_eq!(registered.metadata_digest, fixture.release.metadata_digest);
        assert_eq!(registered.configuration, declaration.configuration);
        for owner in [
            ToolBindingOwner::AgentType {
                agent_type_name: fixture.agent.clone(),
            },
            ToolBindingOwner::ComponentBaseline {
                component_id: fixture.caller.id,
            },
        ] {
            assert!(state.tool_bindings[&owner].contains(&declaration.name));
        }
    }
    assert_ne!(
        state.registered_tools[&first.name].type_id,
        state.registered_tools[&second.name].type_id
    );
    let summary = fixture
        .services
        .deployment_service
        .get_deployment_summary(fixture.environment.id, deployment.revision, &fixture.auth)
        .await
        .unwrap();
    assert_eq!(summary.to_diffable().hash().unwrap(), expected_hash);

    let plan = fixture.plan().await;
    let mut edited = first.clone();
    edited.configuration.binding.middleware = Some(vec![]);
    let middleware_edit = fixture.request(
        &plan,
        vec![edited.clone(), second.clone()],
        "middleware-edit",
    );
    assert_ne!(middleware_edit.expected_deployment_hash, expected_hash);
    edited.configuration.initial_permissions = second.configuration.initial_permissions.clone();
    let card_edit = fixture.request(&plan, vec![edited, second], "card-edit");
    assert_ne!(
        card_edit.expected_deployment_hash,
        middleware_edit.expected_deployment_hash
    );
    let edited_deployment = fixture
        .services
        .deployment_write_service
        .create_deployment(fixture.environment.id, card_edit.clone(), &fixture.auth)
        .await
        .unwrap();
    assert_eq!(
        edited_deployment.deployment_hash,
        card_edit.expected_deployment_hash
    );
}

#[test]
#[timeout("120s")]
async fn native_granted_release_must_match_the_active_host_catalog() {
    let fixture = NativeFixture::new().await;
    fixture.grant().await;
    let plan = fixture.plan().await;
    let declaration = fixture.declaration("native-alias", "stale");
    let request = fixture.request(&plan, vec![declaration.clone()], "stale-catalog");
    fixture
        .services
        .native_tool_catalog
        .provision(
            vec![test_native_descriptor(&fixture.release.name, "2.0.0")],
            fixture.release_owner.clone(),
            &fixture.services.tool_release_service,
        )
        .await
        .unwrap();
    let error = fixture
        .services
        .deployment_write_service
        .create_deployment(fixture.environment.id, request, &fixture.auth)
        .await
        .unwrap_err();
    assert!(
        matches!(error, DeploymentWriteError::InvalidNativeToolDeclaration { tool_name, reason }
        if tool_name == declaration.name && reason == "the pinned host implementation and metadata are not in the server catalog")
    );
}

#[test]
#[timeout("120s")]
async fn native_config_read_ceiling_cannot_be_widened_by_an_alias() {
    let fixture = NativeFixture::new().await;
    fixture.grant().await;
    let plan = fixture.plan().await;
    for scope in [ConfigKeyScope::All, readable_scope("outside")] {
        let mut declaration = fixture.declaration("native-alias", "ceiling");
        declaration.configuration.binding.config_keys_readable = scope;
        let error = fixture
            .services
            .deployment_write_service
            .create_deployment(
                fixture.environment.id,
                fixture.request(&plan, vec![declaration.clone()], "widened"),
                &fixture.auth,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, DeploymentWriteError::InvalidNativeToolDeclaration { tool_name, reason }
            if tool_name == declaration.name && reason == "configKeysReadable exceeds the host implementation's readable config scope")
        );
    }
}

#[test]
#[timeout("120s")]
async fn direct_publication_rejects_local_alias_with_unchanged_definition() {
    let fixture = NativeFixture::new().await;
    let original_name: ToolName = fixture.release.definition.name().unwrap().parse().unwrap();
    let registration = ToolRegistration {
        shell: false,
        name: original_name.clone(),
        deployment_revision: DeploymentRevision::INITIAL,
        release_id: None,
        definition: fixture.release.definition.clone(),
        configuration: ToolDeclarationConfig {
            tools: Default::default(),
            provision: ToolProvisionConfig::default(),
            binding: ToolBindingInput::default(),
            initial_permissions: Default::default(),
        },
        source: ToolSource::Component {
            component_id: fixture.caller.id,
            component_revision: fixture.caller.revision,
            component_name: fixture.caller.component_name.clone(),
        },
        owner_account_id: fixture.caller.account_id,
        owner_account_email: fixture.caller.account_email.clone(),
        metadata_version: fixture.release.metadata_version.clone(),
        metadata_digest: fixture.release.metadata_digest,
        initial_card: None,
    };
    let records = fixture
        .services
        .tool_release_service
        .prepare_publications(
            &fixture.environment,
            &BTreeMap::from([(original_name.clone(), registration.clone())]),
            std::slice::from_ref(&original_name),
            &fixture.auth,
        )
        .unwrap();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.tool_name, original_name.as_str());
    assert_eq!(record.tool_definition.value(), &registration.definition);
    assert_eq!(record.owner_account_id, fixture.caller.account_id.0);
    assert_eq!(record.component_id, Some(fixture.caller.id.0));
    assert_eq!(
        record.component_revision,
        Some(fixture.caller.revision.into())
    );
    assert_eq!(
        record.component_name.as_deref(),
        Some(fixture.caller.component_name.0.as_str())
    );
    assert!(record.host_tool_id.is_none());

    let alias: ToolName = "local-publication-alias".parse().unwrap();
    let mut aliased = registration;
    aliased.name = alias.clone();
    assert_eq!(aliased.definition.name(), Some(original_name.as_str()));
    let error = fixture
        .services
        .tool_release_service
        .prepare_publications(
            &fixture.environment,
            &BTreeMap::from([(alias.clone(), aliased)]),
            std::slice::from_ref(&alias),
            &fixture.auth,
        )
        .unwrap_err();
    assert!(matches!(error, ToolReleaseError::PublicationToolNotFound(name) if name == alias));
}

#[test]
#[timeout("120s")]
async fn local_declaration_revisions_ignore_caller_edits_and_isolate_configuration() {
    let fixture = NativeFixture::new().await;
    let pool = SqlitePool::configured(&DbSqliteConfig {
        database: fixture
            ._directory
            .path()
            .join("registry.db")
            .to_string_lossy()
            .into_owned(),
        max_connections: 1,
        foreign_keys: true,
    })
    .await
    .unwrap();
    let deployment_repo = DbDeploymentRepo::new(pool);
    let middleware_wasm = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../test-components/golem_it_tool_streaming_rust_middleware_release.wasm"
    ))
    .expect("build the tool-streaming middleware before running this test");
    let middleware_name: golem_common::model::tool_middleware::ToolMiddlewareName =
        "streaming-universal-pass-through".parse().unwrap();
    let middleware = extract_component_metadata_from_bytes(&middleware_wasm, true, true)
        .await
        .unwrap()
        .tool_middlewares
        .into_iter()
        .find(|middleware| middleware.name == "streaming-universal-pass-through")
        .unwrap();
    fixture
        .services
        .component_write_service
        .create(
            fixture.environment.id,
            ComponentCreation {
                package_metadata: None,
                component_name: ComponentName("golem-it:tool-streaming-rust-middleware".into()),
                component_provision_config: Default::default(),
                agent_types: vec![],
                oplog_processor_config: None,
                agent_type_provision_configs: BTreeMap::new(),
                tools: vec![],
                tool_deployment_configs: BTreeMap::new(),
                tool_middlewares: vec![middleware],
                tool_middleware_provision_configs: BTreeMap::from([(
                    middleware_name.clone(),
                    ToolProvisionConfigCreation {
                        config: serde_json::json!({}).into(),
                        env: BTreeMap::new(),
                        plugin_installations: vec![],
                        files: BTreeMap::new(),
                    },
                )]),
            },
            middleware_wasm,
            None,
            &fixture.auth,
        )
        .await
        .unwrap();
    let wasm = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../test-components/golem_it_tool_streaming_rust_provider_release.wasm"
    ))
    .expect("build the tool-streaming provider before running this test");
    let metadata = extract_component_metadata_from_bytes(&wasm, true, true)
        .await
        .unwrap();
    let definition = metadata
        .tools
        .into_iter()
        .find(|tool| tool.name() == Some("return-boundary-probe"))
        .expect("the real provider must export return-boundary-probe");
    let first: ToolName = "probe-first".parse().unwrap();
    let second: ToolName = "probe-second".parse().unwrap();
    let mut provider = fixture
        .services
        .component_write_service
        .create(
            fixture.environment.id,
            ComponentCreation {
                oplog_processor_config: None,
                package_metadata: None,
                component_name: ComponentName("golem-it:tool-streaming-rust-provider".into()),
                component_provision_config: Default::default(),
                agent_types: vec![],
                agent_type_provision_configs: BTreeMap::new(),
                tools: vec![definition],
                tool_deployment_configs: [first.clone(), second.clone()]
                    .into_iter()
                    .map(|name| {
                        (
                            name,
                            ToolDeploymentConfigCreation {
                                tool: "return-boundary-probe".parse().unwrap(),
                                provision: ToolProvisionConfigCreation {
                                    config: serde_json::json!({}).into(),
                                    env: BTreeMap::new(),
                                    plugin_installations: vec![],
                                    files: BTreeMap::new(),
                                },
                                binding: ToolBindingInput {
                                    middleware: Some(vec![ToolMiddlewareInstallation {
                                        name: middleware_name.clone(),
                                        version: None,
                                        parameters: serde_json::json!({}).into(),
                                        account: None,
                                        secret_keys_readable: None,
                                        secret_keys_revealable: None,
                                        filesystem_access: Default::default(),
                                    }]),
                                    ..Default::default()
                                },
                                initial_permissions: Default::default(),
                                components: BTreeSet::new(),
                                agents: BTreeSet::from([fixture.agent.clone()]),
                            },
                        )
                    })
                    .collect(),
                tool_middlewares: vec![],
                tool_middleware_provision_configs: BTreeMap::new(),
            },
            wasm,
            None,
            &fixture.auth,
        )
        .await
        .unwrap();
    let executable_revision = provider.revision;
    let mut initial = None;
    for phase in ["initial", "callers", "configuration"] {
        if phase != "initial" {
            let update = |name: &ToolName| ToolDeploymentConfigUpdate {
                tool: None,
                provision: (phase == "configuration" && name == &first).then(|| {
                    ToolProvisionConfigUpdate {
                        config: None,
                        env: Some(BTreeMap::from([("MARKER".into(), "changed".into())])),
                        plugin_updates: vec![],
                        files_to_add_or_update: BTreeMap::new(),
                        files_to_remove: vec![],
                        file_permission_updates: BTreeMap::new(),
                    }
                }),
                binding: None,
                initial_permissions: None,
                components: None,
                agents: (name == &first).then(BTreeSet::new),
            };
            provider = fixture
                .services
                .component_write_service
                .update(
                    provider.id,
                    ComponentUpdate {
                        oplog_processor_config: None,
                        current_revision: provider.revision,
                        package_metadata: None,
                        component_provision_config: None,
                        agent_types: None,
                        agent_type_provision_config_updates: None,
                        tools: None,
                        tool_deployment_config_updates: Some(BTreeMap::from([
                            (first.clone(), update(&first)),
                            (second.clone(), update(&second)),
                        ])),
                        tool_middlewares: None,
                        tool_middleware_provision_config_updates: None,
                        allow_incompatible_config: false,
                    },
                    None,
                    None,
                    &fixture.auth,
                )
                .await
                .unwrap();
            assert!(provider.revision > executable_revision);
        }
        let plan = fixture.plan().await;
        let mut request = fixture.request(&plan, vec![], phase);
        let mut target = plan.to_diffable();
        target
            .published_tool_middlewares
            .insert(middleware_name.to_string());
        request.expected_deployment_hash = target.hash().unwrap();
        request.publish_tool_middlewares = vec![middleware_name.clone()];
        let deployment = fixture
            .services
            .deployment_write_service
            .create_deployment(fixture.environment.id, request, &fixture.auth)
            .await
            .unwrap();
        let state = fixture
            .services
            .deployment_service
            .get_tool_deployment_state_at_revision(fixture.environment.id, deployment.revision)
            .await
            .unwrap()
            .unwrap();
        let wire: golem_api_grpc::proto::golem::registry::ToolDeploymentState =
            state.clone().into();
        let roundtrip = golem_common::model::tool::ToolDeploymentState::try_from(wire).unwrap();
        assert_eq!(roundtrip, state);
        let published_middleware = &state.registered_tool_middlewares[&middleware_name];
        assert!(published_middleware.release_id.is_some());
        for name in [&first, &second] {
            let chain = &state.tool_declaration_middleware_chains[name];
            assert_eq!(chain.occurrences.len(), 1);
            assert_eq!(&chain.occurrences[0].middleware, published_middleware);
            let record = deployment_repo
                .get_tool_declaration_revision(
                    fixture.environment.id.0,
                    name.as_str(),
                    state.registered_tools[name].declaration_revision.into(),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(record.declaration_middlewares.value().len(), 1);
            assert_eq!(
                record.declaration_middlewares.value()[0].release_id,
                published_middleware.release_id
            );
        }
        let first_registration = &state.registered_tools[&first].registration;
        let second_registration = &state.registered_tools[&second].registration;
        for registration in [first_registration, second_registration] {
            assert_eq!(
                registration.source,
                ToolSource::Component {
                    component_id: provider.id,
                    component_revision: executable_revision,
                    component_name: provider.component_name.clone(),
                }
            );
            assert!(
                state
                    .tool_declaration_middleware_chains
                    .contains_key(&registration.name)
            );
        }
        let owner = ToolBindingOwner::AgentType {
            agent_type_name: fixture.agent.clone(),
        };
        assert!(state.tool_bindings[&owner].contains(&second));
        assert_eq!(
            state.tool_bindings[&owner].contains(&first),
            phase == "initial"
        );
        if let Some((first_initial, second_initial)) = &initial {
            assert_eq!(
                state.registered_tools[&second].declaration_revision,
                *second_initial
            );
            if phase == "callers" {
                assert_eq!(
                    state.registered_tools[&first].declaration_revision,
                    *first_initial
                );
            } else {
                assert_ne!(
                    state.registered_tools[&first].declaration_revision,
                    *first_initial
                );
                assert_eq!(
                    first_registration.configuration.provision.env["MARKER"],
                    "changed"
                );
                assert!(second_registration.configuration.provision.env.is_empty());
            }
        } else {
            initial = Some((
                state.registered_tools[&first].declaration_revision,
                state.registered_tools[&second].declaration_revision,
            ));
        }
    }
}

fn readable_scope(key: &str) -> ConfigKeyScope {
    ConfigKeyScope::Keys(BTreeSet::from([CanonicalAgentConfigPath(vec![key.into()])]))
}

fn test_native_descriptor(name: &ToolName, version: &str) -> NativeToolDescriptor {
    let mut definition = golem_worker_executor_test_utils::native_test_helper_definition(
        std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    );
    definition.implementation_version = version.to_string();
    definition.tool.version = version.to_string();
    definition = golem_native_tool::NativeToolDefinition::new(
        definition.id,
        definition.implementation_version,
        definition.tool,
    )
    .unwrap();
    NativeToolDescriptor {
        definition,
        release_name: name.clone(),
        provision: ToolProvisionConfig::default(),
        environment_binding: ToolBindingInput {
            config_keys_readable: readable_scope("allowed"),
            ..Default::default()
        },
    }
}

#[test]
#[timeout("120s")]
async fn declaration_initial_card_is_issued_within_the_deployer_delegation() {
    use golem_common::model::card::{
        DelegationCard, DelegationSurface, StoredCard, parse_polymorphic_permission,
        permission_card_envelope,
    };
    use golem_common::model::component::AgentTypeInitialPermissions;
    use golem_registry_service::repo::card::{CardRepo, DbCardRepo};
    use golem_registry_service::repo::model::card::CardRecord;

    let fixture = NativeFixture::new().await;
    fixture.grant().await;
    let pool = SqlitePool::configured(&DbSqliteConfig {
        database: fixture
            ._directory
            .path()
            .join("registry.db")
            .to_string_lossy()
            .into_owned(),
        max_connections: 1,
        foreign_keys: true,
    })
    .await
    .unwrap();
    let cards = DbCardRepo::new(pool);
    let permissions = AgentTypeInitialPermissions::from_patterns(
        vec![
            parse_polymorphic_permission("network() @ * : connect : declared.example.com:443")
                .unwrap(),
        ],
        vec![],
        vec![],
        vec![],
    );
    let parent = permissions.to_polymorphic_card();
    let parent_id = parent.card_id;
    let envelope = permission_card_envelope(&parent.lower_positive, &[], &[], &[]).unwrap();
    cards
        .create(CardRecord::polymorphic_creation(parent, None))
        .await
        .unwrap();
    let delegation = DelegationSurface {
        cards: vec![DelegationCard {
            source_card_id: Some(parent_id),
            lower_positive: envelope.lower_positive,
            lower_negative: vec![],
            upper_positive: vec![],
            upper_negative: vec![],
        }],
    };
    let AuthCtx::User(mut user) = fixture.auth.clone() else {
        unreachable!()
    };
    let mut declaration = fixture.declaration("delegated-card", "delegated");
    declaration.configuration.initial_permissions = permissions;
    let deploy = |declaration: RemoteToolDeployment, auth: AuthCtx, version: &'static str| {
        let fixture = &fixture;
        async move {
            let plan = fixture.plan().await;
            fixture
                .services
                .deployment_write_service
                .create_deployment(
                    fixture.environment.id,
                    fixture.request(&plan, vec![declaration], version),
                    &auth,
                )
                .await
        }
    };

    user.delegation_surface = Some(DelegationSurface::default());
    let denied = deploy(declaration.clone(), AuthCtx::User(user.clone()), "denied").await;
    assert!(
        matches!(
            &denied,
            Err(DeploymentWriteError::DeploymentValidationFailed(errors))
                if errors.iter().any(|error| matches!(
                    error,
                    DeployValidationError::InvalidToolInitialPermissions { tool_name, .. }
                        if tool_name == &declaration.name
                ))
        ),
        "{denied:?}"
    );

    user.delegation_surface = Some(delegation);
    let issued_deployment = deploy(declaration.clone(), AuthCtx::User(user.clone()), "issued")
        .await
        .unwrap();
    let state_at = |revision| {
        fixture
            .services
            .deployment_service
            .get_tool_deployment_state_at_revision(fixture.environment.id, revision)
    };
    let state = state_at(issued_deployment.revision).await.unwrap().unwrap();
    let registered = &state.registered_tools[&declaration.name];
    let issued = registered.registration.initial_card.clone().unwrap();
    assert_eq!(issued.parent_ids, [parent_id]);
    assert!(!issued.system_card);
    assert_eq!(
        cards
            .get(issued.card_id)
            .await
            .unwrap()
            .unwrap()
            .data
            .value()
            .card,
        StoredCard::Polymorphic(issued.clone())
    );

    // A declaration whose initial permissions did not change keeps its card, even for a
    // deployer without a delegation surface.
    user.delegation_surface = None;
    let mut reconfigured = declaration.clone();
    reconfigured.configuration.binding.parameters =
        serde_json::json!({"marker": "reconfigured"}).into();
    let redeployed = deploy(reconfigured, AuthCtx::User(user.clone()), "reconfigured")
        .await
        .unwrap();
    let state = state_at(redeployed.revision).await.unwrap().unwrap();
    let kept = &state.registered_tools[&declaration.name];
    assert_ne!(kept.declaration_revision, registered.declaration_revision);
    assert_eq!(kept.registration.initial_card.as_ref(), Some(&issued));

    let revoked = fixture
        .services
        .card_service
        .revoke_card(parent_id, &AuthCtx::System)
        .await
        .unwrap();
    assert!(revoked.contains(&issued.card_id));
    assert!(cards.get(issued.card_id).await.unwrap().is_none());
}

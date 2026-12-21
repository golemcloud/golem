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

use super::support::{
    NativeOrderEffectGate, NativeOrderHttpServer, rust_provider_deployment,
    start_native_order_http_server,
};
use super::*;
use golem_common::model::component::{ComponentDto, ComponentId, InstalledPlugin};
use golem_common::schema::{IntoSchema, IntoTypedSchemaValue};
use golem_test_framework::local_http::LocalHttpServer;
use golem_worker_executor::storage::scheduler::SchedulerStorage;
use golem_worker_executor_test_utils::scheduler_storage_decorator::SchedulerStorageDecorator;
use golem_worker_executor_test_utils::standalone_tool::StandaloneToolCall;
use tokio_util::sync::CancellationToken;

pub(super) const REJECTED_OPERATION_CUT: OplogIndex = OplogIndex::from_u64(2);
pub(super) const ARCHIVE_LAST_INDEX: OplogIndex = OplogIndex::from_u64(100);

#[derive(IntoSchema)]
pub(super) struct ToolValueInput {
    pub value: String,
}

#[derive(IntoSchema)]
pub(super) struct InvocationIdInput {
    #[schema(rename = "rpc-name")]
    pub rpc_name: Option<String>,
}

#[derive(IntoSchema)]
pub(super) struct ToolModeInput {
    pub mode: String,
}

#[derive(Default)]
pub(super) struct BaselineOwnerPlugins {
    pub(super) baseline: Vec<InstalledPlugin>,
    pub(super) agent: Vec<InstalledPlugin>,
}

pub(super) struct BaselineOwnerComponentService {
    pub(super) inner: Arc<dyn ComponentService>,
    pub(super) owner_loads: Arc<AtomicUsize>,
    pub(super) http_port: u16,
    pub(super) extra_env: BTreeMap<String, String>,
    pub(super) plugins: Arc<std::sync::RwLock<BaselineOwnerPlugins>>,
}

#[async_trait::async_trait]
impl ComponentService for BaselineOwnerComponentService {
    async fn get(
        &self,
        engine: &Engine,
        id: ComponentId,
        revision: ComponentRevision,
    ) -> Result<(Component, ComponentMetadata), WorkerExecutorError> {
        let metadata = self.inner.get_metadata(id, Some(revision)).await?;
        if metadata.component_name.0 == "virtual-native-policy" {
            self.owner_loads.fetch_add(1, Ordering::SeqCst);
        }
        let (component, _) = self.inner.get(engine, id, revision).await?;
        Ok((component, self.get_metadata(id, Some(revision)).await?))
    }

    async fn get_metadata(
        &self,
        id: ComponentId,
        revision: Option<ComponentRevision>,
    ) -> Result<ComponentMetadata, WorkerExecutorError> {
        let mut component = self.inner.get_metadata(id, revision).await?;
        if component
            .component_name
            .0
            .starts_with("virtual-native-policy")
        {
            let permissions = component
                .metadata
                .agent_type_provision_configs()
                .get(&AgentTypeName("ToolStreamingCaller".to_string()))
                .unwrap()
                .initial_permissions
                .clone();
            component.metadata =
                component
                    .metadata
                    .with_component_provision_config(ComponentProvisionConfig {
                        initial_permissions: permissions,
                        plugins: self.plugins.read().unwrap().baseline.clone(),
                        env: BTreeMap::from([
                            (
                                "NATIVE_ORDER_HTTP_PORT".to_string(),
                                self.http_port.to_string(),
                            ),
                            ("FORBID_AGENT_CONSTRUCTION".to_string(), "true".to_string()),
                        ])
                        .into_iter()
                        .chain(self.extra_env.clone())
                        .collect(),
                        ..Default::default()
                    });
            let mut provisions = component.metadata.agent_type_provision_configs().clone();
            provisions
                .get_mut(&AgentTypeName("ToolStreamingCaller".into()))
                .unwrap()
                .plugins = self.plugins.read().unwrap().agent.clone();
            component.metadata = component.metadata.with_provision_configs(provisions);
        }
        Ok(component)
    }

    async fn resolve_component(
        &self,
        reference: String,
        environment: EnvironmentId,
        application: ApplicationId,
        account: AccountId,
    ) -> Result<Option<ComponentId>, WorkerExecutorError> {
        self.inner
            .resolve_component(reference, environment, application, account)
            .await
    }

    async fn all_cached_metadata(&self) -> Vec<ComponentMetadata> {
        self.inner.all_cached_metadata().await
    }

    async fn invalidate_all_metadata_for_environment(&self, environment: EnvironmentId) {
        self.inner
            .invalidate_all_metadata_for_environment(environment)
            .await
    }
}

pub struct BaselineToolDeployment {
    pub provider: ComponentDto,
    pub component: ComponentDto,
    pub deployment: ToolDeploymentState,
}

impl BaselineToolDeployment {
    pub fn replaced_by_host(&self, tool_name: &ToolName) -> ToolDeploymentState {
        let mut deployment = self.deployment.clone();
        let source = ToolSource::Host {
            host_tool_id: "mcp-import".to_string().try_into().unwrap(),
            implementation_version: "1".into(),
        };
        deployment
            .registered_tools
            .get_mut(tool_name)
            .unwrap()
            .registration
            .source = source;
        deployment
    }

    pub async fn store(
        executor: &TestWorkerExecutor,
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
        provider: &PrecompiledComponent,
        caller: &PrecompiledComponent,
    ) -> anyhow::Result<Self> {
        let provider_component = executor
            .component_dep(&context.default_environment_id, provider)
            .store()
            .await?;
        let component = executor
            .component_dep(&context.default_environment_id, caller)
            .name("virtual-native-policy")
            .store()
            .await?;
        let metadata = extract_component_metadata(
            &deps
                .component_directory
                .join(format!("{}.wasm", provider.wasm_name)),
            false,
            true,
        )
        .await?;
        let mut deployment =
            rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
                .bound_to("ToolStreamingCaller")
                .build();
        configure_standalone_declarations(&mut deployment);
        Ok(Self {
            provider: provider_component,
            component,
            deployment,
        })
    }
}

/// Wires the nested RPC targets used by the standalone provider fixtures. Standalone entry
/// points resolve declarations directly; caller reachability is only for hosted calls.
pub(super) fn configure_standalone_declarations(deployment: &mut ToolDeploymentState) {
    for (name, tool) in &mut deployment.registered_tools {
        support::set_declaration_initial_permissions(
            &mut tool.registration,
            support::test_tool_initial_permissions(name.clone()),
        );
    }
    for (name, targets) in [
        ("streaming", &["streaming", "capable-streaming", "bash"][..]),
        ("capable-streaming", &["capable-streaming"][..]),
        ("native-streaming", &["native-durable-helper"][..]),
    ] {
        if let Some(tool) = deployment
            .registered_tools
            .get_mut(&ToolName::try_from(name).unwrap())
        {
            tool.registration.configuration.tools = targets
                .iter()
                .map(|target| ToolName::try_from(*target).unwrap())
                .collect();
        }
    }
}

pub struct StandaloneFixture {
    pub context: TestContext,
    pub environment: Arc<TestEnvironmentStateService>,
    pub(super) effect_gate: Arc<NativeOrderEffectGate>,
    pub effects: Arc<AtomicUsize>,
    owner_loads: Arc<AtomicUsize>,
    pub checkpoints: CrashCheckpointServer,
    pub promises: PromiseCheckpointServer,
    pub release_wakes: CancellationToken,
    pub storage: Arc<std::sync::Mutex<Option<Arc<dyn SchedulerStorage + Send + Sync>>>>,
    pub(super) retention_insert: Arc<retention_storage::RetentionInsertGate>,
    pub overrides: TestExecutorOverrides,
    pub tools: BaselineToolDeployment,
    _http: LocalHttpServer,
}

pub struct StandaloneSetup {
    pub fixture: StandaloneFixture,
    pub executor: TestWorkerExecutor,
}

impl StandaloneFixture {
    /// How many times an owner loaded the tools' compiled component.
    pub fn owner_loads(&self) -> usize {
        self.owner_loads.load(Ordering::SeqCst)
    }

    pub async fn start(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        provider: &PrecompiledComponent,
        caller: &PrecompiledComponent,
    ) -> anyhow::Result<StandaloneSetup> {
        Self::start_with_environment(last_unique_id, deps, provider, caller, None).await
    }

    pub async fn start_with_environment(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        provider: &PrecompiledComponent,
        caller: &PrecompiledComponent,
        discovery: Option<Arc<dyn EnvironmentStateService>>,
    ) -> anyhow::Result<StandaloneSetup> {
        let context = TestContext::new(last_unique_id);
        let environment = Arc::new(TestEnvironmentStateService::for_context(&context));
        let effect_gate = Arc::new(NativeOrderEffectGate::default());
        let NativeOrderHttpServer {
            port: http_port,
            server: http,
            effects,
        } = start_native_order_http_server(Some(effect_gate.clone())).await;
        let checkpoints = CrashCheckpointServer::start().await?;
        let promises = PromiseCheckpointServer::start().await?;
        let checkpoint_env: BTreeMap<String, String> = checkpoints
            .agent_env("")
            .into_iter()
            .chain(promises.agent_env("PROVIDER"))
            .collect();
        let release_wakes = CancellationToken::new();
        let storage = Arc::new(std::sync::Mutex::new(None));
        let retention_insert = Arc::new(retention_storage::RetentionInsertGate::default());
        let owner_loads = Arc::new(AtomicUsize::new(0));
        let loads = owner_loads.clone();
        let overrides = TestExecutorOverrides {
            environment_state_service: Some(discovery.unwrap_or_else(|| environment.clone())),
            wrap_scheduler_storage: Some(Arc::new({
                let release = release_wakes.clone();
                let storage = storage.clone();
                let hold_retention_insert = Arc::new(retention_storage::HoldRetentionInsert {
                    gate: retention_insert.clone(),
                })
                .wrap_scheduler_storage();
                move |inner| {
                    *storage.lock().unwrap() = Some(inner.clone());
                    Arc::new(crate::scheduled_ephemeral::PausedScheduler {
                        release: release.clone(),
                        invocation_wake: Default::default(),
                        acknowledged: Default::default(),
                    })
                    .wrap_scheduler_storage()(hold_retention_insert(inner))
                }
            })),
            wrap_component_service: Some(Arc::new({
                let checkpoint_env = checkpoint_env.clone();
                move |inner| {
                    Arc::new(BaselineOwnerComponentService {
                        inner,
                        owner_loads: loads.clone(),
                        http_port,
                        plugins: Default::default(),
                        extra_env: checkpoint_env.clone(),
                    })
                }
            })),
            ..Default::default()
        }
        .with_agent_sockets();
        let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
        let mut tools =
            BaselineToolDeployment::store(&executor, deps, &context, provider, caller).await?;
        for tool in tools.deployment.registered_tools.values_mut() {
            tool.registration
                .configuration
                .provision
                .env
                .extend(checkpoint_env.clone());
            tool.registration
                .configuration
                .provision
                .env
                .insert("NATIVE_ORDER_HTTP_PORT".into(), http_port.to_string());
        }
        tools
            .deployment
            .registered_tools
            .get_mut(&ToolName::try_from("streaming").unwrap())
            .unwrap()
            .registration
            .configuration
            .binding
            .filesystem_access = ToolFilesystemAccess::Allowed;
        environment.set_tool_deployment(
            context.default_environment_id,
            tools.component.id,
            tools.component.revision,
            Some(tools.deployment.clone()),
        );
        let fixture = Self {
            context,
            environment,
            effect_gate,
            effects,
            owner_loads,
            checkpoints,
            promises,
            release_wakes,
            storage,
            retention_insert,
            overrides,
            tools,
            _http: http,
        };
        Ok(StandaloneSetup { fixture, executor })
    }

    pub async fn call(
        &self,
        executor: &TestWorkerExecutor,
        key: &str,
        value: &str,
    ) -> anyhow::Result<StandaloneToolCall> {
        let tool = ToolName::try_from("streaming").unwrap();
        executor
            .standalone_tool(
                &self.tools.component,
                self.tools.deployment.registered_tools[&tool].type_id,
                "streaming",
                "no-stream",
                &IdempotencyKey::new(key.into()),
                ToolValueInput {
                    value: value.into(),
                }
                .into_typed_schema_value()?,
            )
            .await
    }
}

pub(super) async fn wait_for_retention_deletion(
    executor: &TestWorkerExecutor,
    owner: &OwnedAgentId,
) -> Result<(), tokio::time::error::Elapsed> {
    tokio::time::timeout(SETTLE_TIMEOUT, async {
        while executor.get_worker_metadata(owner).await.is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
}

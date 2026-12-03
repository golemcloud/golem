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
use axum::Router;
use axum::response::IntoResponse;
use axum::routing::{MethodRouter, post};
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::{AgentTypeName, ParsedAgentKey};
use golem_common::model::component::{ComponentDto, ComponentId, ComponentName, ComponentRevision};
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::json::NormalizedJsonValue;
use golem_common::model::mcp_import::{McpImport, McpImportSource};
use golem_common::model::oplog::payload::types::{
    SerializableToolDiscoverySnapshot, SerializableToolRpcError,
};
use golem_common::model::oplog::{
    AgentError, OplogIndex, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::tool::{
    CompiledToolBinding, HostToolId, RegisteredTool, SecretKeyScope, ToolBindingOwner,
    ToolDeploymentState, ToolName, ToolProvisionConfig, ToolSource,
};
use golem_common::model::tool_middleware::{
    CompiledToolMiddlewareChain, CompiledToolMiddlewareOccurrence, RegisteredToolMiddleware,
    ToolMiddlewareName, ToolMiddlewareSource,
};
use golem_common::model::{AgentStatus, IdempotencyKey, OwnedAgentId};
use golem_common::schema::tool::{
    CommandBody, CommandNode, CommandTree, Doc, Globals, Positionals, Tool, ToolMiddleware,
    ToolMiddlewareScope,
};
use golem_common::schema::{FromSchema, SchemaGraph, TypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_mcp_import::tool::{Diagnostic, Limits, ProjectedTool};
use golem_service_base::clients::registry::{McpRuntimeCredential, RegistryServiceError};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::mcp_import::McpImportObservation;
use golem_test_framework::dsl::{AgentResult, SETTLE_TIMEOUT, TestDsl};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::{Calls, Count, OplogRules, OplogView, Terminals};
use golem_worker_executor::services::resource_limits::{AtomicResourceEntry, ResourceLimits};
use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestExecutorOverrides,
    TestWorkerExecutor, WorkerExecutorTestDependencies, assert_worker_error,
};
use pretty_assertions::assert_eq;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);

const GET_ALL_TOOLS: &str = "golem::tool::host::get_all_tools";
const MCP_CALL: &str = "golem::tool::mcp::call";
const MCP_PRESENCE: &str = "golem::tool::mcp::presence";
const ENTITY_INVOKE: &str = "golem::entity::invoke";
const TOOL_RPC: &str = "tool_rpc_invoke_and_await_result";
/// The tool that the dynamic-tool tests call through their one MCP import.
const DYNAMIC_CALL: &str = "dynamic-call";

type ToolSummary = (String, String, String, Vec<String>, u64, u64);

#[derive(FromSchema)]
struct RecordedToolDiscoveryResponse {
    result: Result<SerializableToolDiscoverySnapshot, String>,
}

#[derive(FromSchema)]
struct RecordedMcpResponse {
    result: Result<Vec<u8>, SerializableToolRpcError>,
}

fn projected_tool(name: &str) -> ProjectedTool {
    ProjectedTool::new(
        &serde_json::json!({
            "name": name,
            "description": format!("Summary for {name}"),
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        name,
        Limits::default(),
    )
    .unwrap()
}

fn mcp_source(environment_id: EnvironmentId, revision: u64, import_index: u32) -> McpImportSource {
    McpImportSource {
        environment_id,
        deployment_revision: revision.try_into().unwrap(),
        import_index,
        upstream_tool_name: String::new(),
    }
}

fn mcp_observation(source: McpImportSource, names: &[&str]) -> McpImportObservation {
    McpImportObservation {
        source,
        protocol_version: golem_mcp_import::transport::PROTOCOL_VERSION.to_string(),
        tools: names.iter().map(|name| projected_tool(name)).collect(),
        diagnostics: Vec::new(),
    }
}

fn add_mcp_imports(deployment: &mut ToolDeploymentState, count: usize) {
    deployment.mcp_imports = (0..count)
        .map(|index| McpImport {
            url: format!("https://mcp-{index}.example.com"),
            auth: None,
            security_scheme: None,
            prefix: None,
            include: None,
            exclude: None,
            version: None,
        })
        .collect();
}

fn tool_names(tools: &[ToolSummary]) -> Vec<&str> {
    tools.iter().map(|tool| tool.0.as_str()).collect()
}

fn registered_tool(
    name: &str,
    component_id: ComponentId,
    component_revision: ComponentRevision,
    deployment_revision: DeploymentRevision,
    type_id: u32,
) -> RegisteredTool {
    RegisteredTool {
        type_id: golem_common::model::type_id::TypeId::try_from(type_id).unwrap(),
        registration: golem_common::model::tool::ToolRegistration {
            deployment_revision,
            release_id: None,
            definition: Tool {
                version: "1.0.0".to_string(),
                requires_filesystem: false,
                http_mount: None,
                commands: CommandTree {
                    nodes: vec![CommandNode {
                        name: name.to_string(),
                        aliases: vec![format!("{name}-alias")],
                        http: None,
                        doc: Doc {
                            summary: format!("Summary for {name}"),
                            ..Default::default()
                        },
                        globals: Globals::default(),
                        subcommands: Vec::new(),
                        body: Some(CommandBody {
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
                        }),
                    }],
                },
                schema: SchemaGraph::empty(),
            },
            provision: ToolProvisionConfig::default(),
            component_bindings: Default::default(),
            source: ToolSource::Component {
                component_id,
                component_revision,
                component_name: ComponentName("tool-component".to_string()),
            },
            owner_account_id: AccountId::new(),
            owner_account_email: AccountEmail::new("test@golem"),
            metadata_version: "0.1.0".to_string(),
            metadata_digest: Default::default(),
        },
    }
}

fn binding(
    agent_type: &AgentTypeName,
    tool_name: &ToolName,
    tool: &RegisteredTool,
) -> CompiledToolBinding {
    let tool = &tool.registration;
    CompiledToolBinding {
        deployment_revision: tool.deployment_revision,
        release_id: tool.release_id,
        owner: ToolBindingOwner::AgentType {
            agent_type_name: agent_type.clone(),
        },
        tool_name: tool_name.clone(),
        version: tool.definition.version.clone(),
        metadata_version: tool.metadata_version.clone(),
        metadata_digest: tool.metadata_digest,
        account_id: tool.owner_account_id,
        account_email: tool.owner_account_email.clone(),
        parameters: NormalizedJsonValue::new(serde_json::json!({})),
        config_keys_readable: Default::default(),
        secret_keys_readable: SecretKeyScope::All,
        secret_keys_revealable: SecretKeyScope::All,
        filesystem_access: golem_common::model::tool::ToolFilesystemAccess::Unset,
        source: tool.source.clone(),
        shell: false,
    }
}

pub(crate) fn deployment_state(
    agent_type: &AgentTypeName,
    deployment_revision: u64,
    component_revision: ComponentRevision,
    tools: &[(&str, ComponentId, bool)],
) -> ToolDeploymentState {
    let deployment_revision = DeploymentRevision::try_from(deployment_revision).unwrap();
    let registered_tools = tools
        .iter()
        .enumerate()
        .map(|(index, (name, component_id, _))| {
            let name = ToolName::try_from(*name).unwrap();
            let tool = registered_tool(
                name.as_str(),
                *component_id,
                component_revision,
                deployment_revision,
                u32::try_from(index + 1).unwrap(),
            );
            (name, tool)
        })
        .collect::<BTreeMap<_, _>>();
    let bindings = tools
        .iter()
        .filter(|(_, _, is_bound)| *is_bound)
        .map(|(name, _, _)| {
            let name = ToolName::try_from(*name).unwrap();
            let tool = registered_tools.get(&name).unwrap();
            (name.clone(), binding(agent_type, &name, tool))
        })
        .collect();

    let owner = ToolBindingOwner::AgentType {
        agent_type_name: agent_type.clone(),
    };
    ToolDeploymentState {
        deployment_revision,
        registered_tools,
        tool_bindings: BTreeMap::from([(owner, bindings)]),
        mcp_imports: Vec::new(),
        tool_middleware_configuration: Default::default(),
        registered_tool_middlewares: BTreeMap::new(),
        tool_middleware_chains: BTreeMap::new(),
    }
}

fn set_agent_bindings(
    deployment: &mut ToolDeploymentState,
    agent_type: &AgentTypeName,
    tool_names: &[&str],
) {
    let bindings = tool_names
        .iter()
        .map(|name| {
            let name = ToolName::try_from(*name).unwrap();
            let tool = deployment.registered_tools.get(&name).unwrap();
            (name.clone(), binding(agent_type, &name, tool))
        })
        .collect();
    let owner = ToolBindingOwner::AgentType {
        agent_type_name: agent_type.clone(),
    };
    deployment.tool_bindings.insert(owner, bindings);
}

fn add_missing_component_middleware(
    deployment: &mut ToolDeploymentState,
    agent_type: &AgentTypeName,
    tool_name: &ToolName,
    component_revision: ComponentRevision,
) -> ComponentId {
    let component_id = ComponentId::new();
    let middleware_name = ToolMiddlewareName::try_from("test-middleware").unwrap();
    let registered = RegisteredToolMiddleware {
        deployment_revision: deployment.deployment_revision,
        release_id: None,
        definition: ToolMiddleware {
            name: middleware_name.to_string(),
            version: "1.0.0".to_string(),
            aliases: Vec::new(),
            doc: Doc::default(),
            scope: ToolMiddlewareScope::Universal,
            parameter_schema: SchemaGraph::empty(),
        },
        provision: ToolProvisionConfig::default(),
        source: ToolMiddlewareSource::Component {
            component_id,
            component_revision,
            component_name: ComponentName("test-middleware-component".to_string()),
        },
        owner_account_id: AccountId::new(),
        owner_account_email: AccountEmail::new("middleware@example.com"),
        metadata_version: "0.1.0".to_string(),
        metadata_digest: Default::default(),
    };
    let effective_definition = deployment.registered_tools[tool_name]
        .registration
        .definition
        .clone();
    let occurrence = CompiledToolMiddlewareOccurrence {
        middleware: registered.clone(),
        parameters: golem_common::schema::TypedSchemaValue::new(
            registered.definition.parameter_schema.clone(),
            golem_common::schema::SchemaValue::Record { fields: vec![] },
        ),
        provision: ToolProvisionConfig::default(),
        config_keys_readable: Default::default(),
        secret_keys_readable: SecretKeyScope::All,
        secret_keys_revealable: SecretKeyScope::All,
        filesystem_access: golem_common::model::tool::ToolFilesystemAccess::Unset,
        expected_definition: None,
        presented_definition: None,
        next_effective_definition: effective_definition.clone(),
        compatibility: None,
    };
    deployment
        .registered_tool_middlewares
        .insert(middleware_name, registered);
    let owner = ToolBindingOwner::AgentType {
        agent_type_name: agent_type.clone(),
    };
    deployment.tool_middleware_chains.insert(
        owner.clone(),
        BTreeMap::from([(
            tool_name.clone(),
            CompiledToolMiddlewareChain {
                deployment_revision: deployment.deployment_revision,
                owner,
                tool_name: tool_name.clone(),
                effective_definition,
                occurrences: vec![occurrence],
            },
        )]),
    );
    component_id
}

fn rename_tool_with_middleware(
    deployment: &mut ToolDeploymentState,
    agent_type: &AgentTypeName,
    tool_name: &ToolName,
    presented_name: &str,
) {
    let owner = ToolBindingOwner::AgentType {
        agent_type_name: agent_type.clone(),
    };
    let mut effective_definition = deployment.registered_tools[tool_name]
        .registration
        .definition
        .clone();
    effective_definition.commands.nodes[0].name = presented_name.to_string();
    deployment.tool_middleware_chains.insert(
        owner.clone(),
        BTreeMap::from([(
            tool_name.clone(),
            CompiledToolMiddlewareChain {
                deployment_revision: deployment.deployment_revision,
                owner,
                tool_name: tool_name.clone(),
                effective_definition,
                occurrences: Vec::new(),
            },
        )]),
    );
}

fn summary(name: &str, component_id: ComponentId) -> ToolSummary {
    let (high_bits, low_bits) = component_id.0.as_u64_pair();
    (
        name.to_string(),
        "1.0.0".to_string(),
        format!("Summary for {name}"),
        vec![format!("{name}-alias")],
        high_bits,
        low_bits,
    )
}

/// An executor whose environment state service is `service`, with the stored host API test
/// component.
struct DiscoveryTest {
    context: TestContext,
    executor: TestWorkerExecutor,
    component: ComponentDto,
    service: Arc<TestEnvironmentStateService>,
}

/// A started `GolemHostApi` (or `ToolDiscoveryOther`) agent.
struct HostApiAgent {
    component: ComponentDto,
    key: ParsedAgentKey,
    id: OwnedAgentId,
}

impl DiscoveryTest {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        host_api_tests: &PrecompiledComponent,
    ) -> anyhow::Result<Self> {
        Self::start_with(
            deps,
            last_unique_id,
            host_api_tests,
            TestExecutorOverrides::default(),
        )
        .await
    }

    async fn start_with(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        host_api_tests: &PrecompiledComponent,
        overrides: TestExecutorOverrides,
    ) -> anyhow::Result<Self> {
        let service = Arc::new(TestEnvironmentStateService::default());
        let ExecutorTest {
            context,
            executor,
            component,
        } = ExecutorTest::start_with_overrides(
            deps,
            last_unique_id,
            host_api_tests,
            overrides.with_environment_state(&service),
        )
        .await?;
        Ok(Self {
            context,
            executor,
            component,
            service,
        })
    }

    async fn restart(self, teardown: Teardown) -> anyhow::Result<Self> {
        let executor = self.executor.restart(teardown).await?;
        Ok(Self { executor, ..self })
    }

    async fn abort_and_restart<T>(
        self,
        invocation: JoinHandle<T>,
        teardown: Teardown,
    ) -> anyhow::Result<Self> {
        let executor = self
            .executor
            .abort_and_restart(invocation, teardown)
            .await?;
        Ok(Self { executor, ..self })
    }

    async fn start_agent(
        &self,
        component: &ComponentDto,
        key: ParsedAgentKey,
    ) -> anyhow::Result<HostApiAgent> {
        let id = self
            .executor
            .start_agent(&component.id, key.clone())
            .await?;
        Ok(HostApiAgent {
            component: component.clone(),
            key,
            id,
        })
    }

    async fn all_tools(&self, agent: &HostApiAgent) -> anyhow::Result<Vec<ToolSummary>> {
        self.invoke_typed(agent, "get_all_tools", data_value!())
            .await
    }

    async fn tool(&self, agent: &HostApiAgent, name: &str) -> anyhow::Result<Option<ToolSummary>> {
        self.invoke_typed(agent, "get_tool", data_value!(name.to_string()))
            .await
    }

    async fn record_all_tools(&self, agent: &HostApiAgent) -> anyhow::Result<Vec<ToolSummary>> {
        self.invoke_typed(agent, "record_all_tools", data_value!())
            .await
    }

    async fn recorded_tools(&self, agent: &HostApiAgent) -> anyhow::Result<Vec<ToolSummary>> {
        self.invoke_typed(agent, "get_recorded_tools", data_value!())
            .await
    }

    /// Calls `tool` through the agent's `tool_rpc_invoke_and_await_result`, with no command
    /// path and empty input, and returns the tool result the guest saw.
    async fn call_tool(
        &self,
        agent: &HostApiAgent,
        tool: &str,
    ) -> anyhow::Result<Result<(), String>> {
        self.call_tool_raw(agent, tool).await?.into_typed()
    }

    /// As [`DiscoveryTest::call_tool`], without decoding the result, for calls that the
    /// executor fails.
    async fn call_tool_raw(&self, agent: &HostApiAgent, tool: &str) -> anyhow::Result<AgentResult> {
        self.executor
            .invoke_and_await_agent(&agent.component, &agent.key, TOOL_RPC, tool_params(tool))
            .await
    }

    async fn call_tool_with_key(
        &self,
        agent: &HostApiAgent,
        key: &IdempotencyKey,
        tool: &str,
    ) -> anyhow::Result<Result<(), String>> {
        self.executor
            .invoke_and_await_agent_with_key(
                &agent.component,
                &agent.key,
                key,
                TOOL_RPC,
                tool_params(tool),
            )
            .await?
            .into_typed()
    }

    fn spawn_call_tool(
        &self,
        agent: &HostApiAgent,
        tool: &str,
    ) -> JoinHandle<anyhow::Result<AgentResult>> {
        self.executor.spawn_invoke_and_await(
            &agent.component,
            &agent.key,
            TOOL_RPC,
            tool_params(tool),
        )
    }

    fn spawn_call_tool_with_key(
        &self,
        agent: &HostApiAgent,
        key: &IdempotencyKey,
        tool: &str,
    ) -> JoinHandle<anyhow::Result<AgentResult>> {
        self.executor.spawn_invoke_and_await_with_key(
            &agent.component,
            &agent.key,
            key,
            TOOL_RPC,
            tool_params(tool),
        )
    }

    /// The snapshot that the agent's only tool discovery recorded. Checks that it recorded
    /// `expected_revision` as the deployment revision.
    async fn recorded_discovery(
        &self,
        agent: &HostApiAgent,
        expected_revision: Option<u64>,
    ) -> anyhow::Result<SerializableToolDiscoverySnapshot> {
        let oplog = self.executor.committed_oplog(&agent.id).await?;
        let starts = oplog.starts_of(GET_ALL_TOOLS);
        assert_eq!(
            starts.len(),
            1,
            "expected one discovery Start: {}",
            oplog.describe()
        );
        let response = oplog
            .call(starts[0].oplog_index)
            .end_response::<RecordedToolDiscoveryResponse>()?;
        let snapshot = response.result.map_err(anyhow::Error::msg)?;
        assert_eq!(snapshot.deployment_revision, expected_revision);
        Ok(snapshot)
    }

    async fn invoke_typed<T: FromSchema + Send>(
        &self,
        agent: &HostApiAgent,
        method: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<T> {
        self.executor
            .invoke_and_await_typed(&agent.component, &agent.key, method, params)
            .await
    }
}

/// The parameters of `tool_rpc_invoke_and_await_result` for `tool`, with no command path and
/// empty input.
fn tool_params(tool: &str) -> TypedSchemaValue {
    data_value!(tool, Vec::<String>::new(), String::new())
}

/// A deployment of the host API agent with one MCP import, and the import's sources.
struct DynamicTool {
    service: Arc<TestEnvironmentStateService>,
    /// The import, as the observation requests name it.
    source: McpImportSource,
    /// The import's [`DYNAMIC_CALL`] tool, as the credential requests name it.
    credential_source: McpImportSource,
}

impl DynamicTool {
    /// Publishes a deployment at `revision` with one MCP import, served by `server` when given.
    fn deploy(test: &DiscoveryTest, revision: u64, server: Option<&LocalHttpServer>) -> Self {
        let mut deployment = deployment_state(
            &AgentTypeName("GolemHostApi".into()),
            revision,
            test.component.revision,
            &[],
        );
        add_mcp_imports(&mut deployment, 1);
        if let Some(server) = server {
            deployment.mcp_imports[0].url = format!("http://127.0.0.1:{}/mcp", server.port());
        }
        test.service.deploy_tools(&test.component, deployment);
        let source = mcp_source(test.context.default_environment_id, revision, 0);
        let mut credential_source = source.clone();
        credential_source.upstream_tool_name = DYNAMIC_CALL.into();
        Self {
            service: test.service.clone(),
            source,
            credential_source,
        }
    }

    /// The import lists `names`.
    fn observe(&self, names: &[&str]) {
        self.service.set_mcp_observation(
            self.source.clone(),
            Ok(mcp_observation(self.source.clone(), names)),
        );
    }

    /// Listing the import fails with `error`.
    fn observe_error(&self, error: RegistryServiceError) {
        self.service
            .set_mcp_observation(self.source.clone(), Err(error));
    }

    /// The tool's credential: none, with the OAuth grant `generation`.
    fn grant(&self, generation: Option<uuid::Uuid>) {
        self.service.set_mcp_credential(
            self.credential_source.clone(),
            McpRuntimeCredential {
                credential: None,
                oauth_grant_generation: generation,
            },
        );
    }
}

/// Serves `handler` at `/mcp` on `127.0.0.1`.
async fn mcp_server(handler: MethodRouter) -> anyhow::Result<LocalHttpServer> {
    LocalHttpServer::serve(Router::new().route("/mcp", handler)).await
}

/// Makes `account_id` / `email` the owner of `tool_name`'s registration and of its binding to
/// `agent_type`.
fn publish_as(
    deployment: &mut ToolDeploymentState,
    agent_type: &AgentTypeName,
    tool_name: &ToolName,
    account_id: AccountId,
    email: &AccountEmail,
) {
    let registration = &mut deployment
        .registered_tools
        .get_mut(tool_name)
        .unwrap()
        .registration;
    registration.owner_account_id = account_id;
    registration.owner_account_email = email.clone();
    let binding = agent_binding(deployment, agent_type, tool_name);
    binding.account_id = account_id;
    binding.account_email = email.clone();
}

/// Makes `source` the source of `tool_name`'s registration and of its binding to `agent_type`.
fn use_source(
    deployment: &mut ToolDeploymentState,
    agent_type: &AgentTypeName,
    tool_name: &ToolName,
    source: ToolSource,
) {
    deployment
        .registered_tools
        .get_mut(tool_name)
        .unwrap()
        .registration
        .source = source.clone();
    agent_binding(deployment, agent_type, tool_name).source = source;
}

fn agent_binding<'a>(
    deployment: &'a mut ToolDeploymentState,
    agent_type: &AgentTypeName,
    tool_name: &ToolName,
) -> &'a mut CompiledToolBinding {
    deployment
        .tool_bindings
        .get_mut(&ToolBindingOwner::AgentType {
            agent_type_name: agent_type.clone(),
        })
        .unwrap()
        .get_mut(tool_name)
        .unwrap()
}

/// The tools that the first deployment of `tool_discovery_host_filters_and_uses_caller_deployment_scope`
/// registers, by the component of each.
struct ScopeTools {
    alpha: ComponentId,
    beta: ComponentId,
    unbound: ComponentId,
}

/// Tool discovery lists the tools bound to the caller's agent type in the deployment of the
/// caller's component revision and environment, and follows updates and removal of that
/// deployment.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn tool_discovery_host_filters_and_uses_caller_deployment_scope(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let agent_type = AgentTypeName("GolemHostApi".to_string());
    let tools = ScopeTools {
        alpha: ComponentId::new(),
        beta: ComponentId::new(),
        unbound: ComponentId::new(),
    };
    let mut initial_deployment = deployment_state(
        &agent_type,
        1,
        ComponentRevision::try_from(1_u64).unwrap(),
        &[
            ("beta", tools.beta, true),
            ("unbound", tools.unbound, false),
            ("alpha", tools.alpha, true),
        ],
    );
    set_agent_bindings(
        &mut initial_deployment,
        &AgentTypeName("ToolDiscoveryOther".to_string()),
        &["beta"],
    );
    let test = DiscoveryTest::start(deps, last_unique_id, host_api_tests).await?;
    test.service
        .deploy_tools(&test.component, initial_deployment);

    let agent = check_component_scope(&test, &agent_type, &tools, host_api_tests).await?;
    check_agent_type_scope(&test, &tools).await?;
    check_environment_scope(&test, &agent_type, host_api_tests).await?;
    check_single_tool_lookup(&test, &agent, &tools).await?;
    check_live_and_component_updates(&test, &agent_type, &agent, host_api_tests).await?;
    check_removed_deployment(&test, &agent).await?;

    assert_eq!(
        test.service.tool_deployment_calls(),
        11,
        "one live deployment lookup per discovery call, none for an invalid tool name"
    );
    Ok(())
}

/// Each component sees only its own deployment. Returns the agent of the main component.
async fn check_component_scope(
    test: &DiscoveryTest,
    agent_type: &AgentTypeName,
    tools: &ScopeTools,
    host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<HostApiAgent> {
    let other_component = test
        .executor
        .component_dep(&test.context.default_environment_id, host_api_tests)
        .unique()
        .store()
        .await?;
    assert_eq!(other_component.revision, test.component.revision);
    let other_component_tool = ComponentId::new();
    test.service.deploy_tools(
        &other_component,
        deployment_state(
            agent_type,
            10,
            ComponentRevision::try_from(1_u64).unwrap(),
            &[("other-component", other_component_tool, true)],
        ),
    );
    let agent = test
        .start_agent(
            &test.component,
            agent_key!("GolemHostApi", "tool-discovery-live"),
        )
        .await?;
    let other_component_agent = test
        .start_agent(
            &other_component,
            agent_key!("GolemHostApi", "tool-discovery-other-component"),
        )
        .await?;

    assert_eq!(
        test.all_tools(&agent).await?,
        vec![summary("alpha", tools.alpha), summary("beta", tools.beta)],
        "the main component lists its bound tools by name, without the unbound one"
    );
    assert_eq!(
        test.all_tools(&other_component_agent).await?,
        vec![summary("other-component", other_component_tool)],
        "another component lists its own deployment"
    );
    Ok(agent)
}

/// Another agent type of the same component sees only its own bindings.
async fn check_agent_type_scope(test: &DiscoveryTest, tools: &ScopeTools) -> anyhow::Result<()> {
    let other_agent = test
        .start_agent(
            &test.component,
            agent_key!("ToolDiscoveryOther", "tool-discovery-other"),
        )
        .await?;
    assert_eq!(
        test.all_tools(&other_agent).await?,
        vec![summary("beta", tools.beta)]
    );
    Ok(())
}

/// A component in another environment sees the deployment of that environment.
async fn check_environment_scope(
    test: &DiscoveryTest,
    agent_type: &AgentTypeName,
    host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let other_environment_component = test
        .executor
        .component_dep(&EnvironmentId::new(), host_api_tests)
        .unique()
        .store()
        .await?;
    let other_environment_tool = ComponentId::new();
    test.service.deploy_tools(
        &other_environment_component,
        deployment_state(
            agent_type,
            1,
            ComponentRevision::try_from(1_u64).unwrap(),
            &[("other-environment", other_environment_tool, true)],
        ),
    );
    let agent = test
        .start_agent(
            &other_environment_component,
            agent_key!("GolemHostApi", "tool-discovery-other-environment"),
        )
        .await?;
    assert_eq!(
        test.all_tools(&agent).await?,
        vec![summary("other-environment", other_environment_tool)]
    );
    Ok(())
}

/// `get_tool` finds a bound tool, finds neither a missing nor an unbound one, and rejects an
/// invalid name without a deployment lookup.
async fn check_single_tool_lookup(
    test: &DiscoveryTest,
    agent: &HostApiAgent,
    tools: &ScopeTools,
) -> anyhow::Result<()> {
    assert_eq!(
        test.tool(agent, "alpha").await?,
        Some(summary("alpha", tools.alpha))
    );
    for name in ["missing", "unbound"] {
        assert_eq!(test.tool(agent, name).await?, None, "{name}");
    }

    let calls_before_invalid_name = test.service.tool_deployment_calls();
    assert_eq!(test.tool(agent, "Not-A-Tool").await?, None);
    assert_eq!(
        test.service.tool_deployment_calls(),
        calls_before_invalid_name,
        "an invalid tool name needs no deployment lookup"
    );
    Ok(())
}

/// A running agent sees an updated deployment of its revision. An agent of a new component
/// revision sees that revision's deployment, and the old agent keeps its own.
async fn check_live_and_component_updates(
    test: &DiscoveryTest,
    agent_type: &AgentTypeName,
    agent: &HostApiAgent,
    host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let gamma = ComponentId::new();
    test.service.deploy_tools(
        &test.component,
        deployment_state(
            agent_type,
            2,
            ComponentRevision::try_from(1_u64).unwrap(),
            &[("gamma", gamma, true)],
        ),
    );
    assert_eq!(test.all_tools(agent).await?, vec![summary("gamma", gamma)]);

    let updated_component = test
        .executor
        .update_component(&test.component.id, &host_api_tests.wasm_name)
        .await?;
    let epsilon = ComponentId::new();
    test.service.deploy_tools(
        &updated_component,
        deployment_state(
            agent_type,
            3,
            ComponentRevision::try_from(1_u64).unwrap(),
            &[("epsilon", epsilon, true)],
        ),
    );
    let updated_agent = test
        .start_agent(
            &updated_component,
            agent_key!("GolemHostApi", "tool-discovery-updated-component"),
        )
        .await?;
    assert_eq!(
        test.all_tools(&updated_agent).await?,
        vec![summary("epsilon", epsilon)],
        "the agent of the new revision"
    );
    assert_eq!(
        test.all_tools(agent).await?,
        vec![summary("gamma", gamma)],
        "the agent of the original revision"
    );
    Ok(())
}

/// Without a deployment, discovery lists no tools.
async fn check_removed_deployment(
    test: &DiscoveryTest,
    agent: &HostApiAgent,
) -> anyhow::Result<()> {
    test.service.remove_tools(&test.component);
    assert_eq!(test.all_tools(agent).await?, Vec::new());
    Ok(())
}

/// A tool that another account publishes passes the caller-owned authorization and reaches the
/// dispatch of its source, for a component source and for a host source.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn tool_invocation_uses_caller_owned_tagged_snapshot_dispatch(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let test = DiscoveryTest::start(deps, last_unique_id, host_api_tests).await?;
    let agent_type = AgentTypeName("GolemHostApi".to_string());
    let tool_name = ToolName::try_from("remote-search").unwrap();
    let publisher_account_id = AccountId::new();
    let publisher_account_email = AccountEmail::new("publisher@example.com");
    let tool_component = test
        .executor
        .component_dep(&test.context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let tool_component = test
        .executor
        .update_component(&tool_component.id, &host_api_tests.wasm_name)
        .await?;
    // The tool belongs to another account, another component and another component revision.
    assert_ne!(publisher_account_id, test.context.account_id);
    assert_ne!(tool_component.id, test.component.id);
    assert_ne!(tool_component.revision, test.component.revision);

    let mut component_deployment = deployment_state(
        &agent_type,
        1,
        tool_component.revision,
        &[(tool_name.as_str(), tool_component.id, true)],
    );
    publish_as(
        &mut component_deployment,
        &agent_type,
        &tool_name,
        publisher_account_id,
        &publisher_account_email,
    );
    test.service
        .deploy_tools(&test.component, component_deployment);
    let component_caller = test
        .start_agent(
            &test.component,
            agent_key!("GolemHostApi", "component-snapshot-dispatch"),
        )
        .await?;
    let component_result = test
        .call_tool(&component_caller, tool_name.as_str())
        .await?;
    assert!(
        component_result.as_ref().is_err_and(|error| {
            error.contains("InvalidToolName")
                && error.contains(tool_name.as_str())
                && !error.contains("Denied")
        }),
        "cross-account component source must pass caller-owned authorization and reach dispatch: {component_result:?}"
    );

    let updated_component = test
        .executor
        .update_component(&test.component.id, &host_api_tests.wasm_name)
        .await?;
    let mut host_deployment = deployment_state(
        &agent_type,
        2,
        updated_component.revision,
        &[(tool_name.as_str(), ComponentId::new(), true)],
    );
    publish_as(
        &mut host_deployment,
        &agent_type,
        &tool_name,
        publisher_account_id,
        &publisher_account_email,
    );
    use_source(
        &mut host_deployment,
        &agent_type,
        &tool_name,
        ToolSource::Host {
            host_tool_id: HostToolId::try_from("native-search".to_string()).unwrap(),
            implementation_version: "2026.08.28".to_string(),
        },
    );
    test.service
        .deploy_tools(&updated_component, host_deployment);
    let host_caller = test
        .start_agent(
            &updated_component,
            agent_key!("GolemHostApi", "host-snapshot-dispatch"),
        )
        .await?;
    let host_error = test
        .call_tool_raw(&host_caller, tool_name.as_str())
        .await
        .unwrap_err();
    assert_worker_error!(
        host_error,
        WorkerExecutorError::InvocationFailed { .. },
        "a host tool that is not installed fails the invocation"
    );
    let host_error = host_error.to_string();
    assert!(
        host_error.contains("native-search")
            && host_error.contains("2026.08.28")
            && host_error.contains("is not installed")
            && !host_error.contains("Denied")
            && !host_error.contains("panicked"),
        "host source must pass shared admission and reach tagged dispatch: {host_error:?}"
    );

    // Each caller looked up the deployment of its own component revision once.
    assert_eq!(test.service.tool_deployment_calls(), 2);
    assert_eq!(
        test.service.tool_deployment_lookups(),
        vec![
            (
                test.context.default_environment_id,
                test.component.id,
                test.component.revision,
            ),
            (
                test.context.default_environment_id,
                updated_component.id,
                updated_component.revision,
            ),
        ]
    );

    Ok(())
}

/// A tool whose pinned middleware component is missing fails the invocation instead of
/// bypassing the middleware.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn durable_tool_invocation_fails_when_middleware_component_is_missing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let test = DiscoveryTest::start(deps, last_unique_id, host_api_tests).await?;
    let agent_type = AgentTypeName("GolemHostApi".to_string());
    let tool_name = ToolName::try_from("middleware-search").unwrap();
    let mut deployment = deployment_state(
        &agent_type,
        1,
        test.component.revision,
        &[(tool_name.as_str(), test.component.id, true)],
    );
    let missing_component = add_missing_component_middleware(
        &mut deployment,
        &agent_type,
        &tool_name,
        test.component.revision,
    );
    test.service.deploy_tools(&test.component, deployment);
    let agent = test
        .start_agent(
            &test.component,
            agent_key!("GolemHostApi", "middleware-fail-closed"),
        )
        .await?;

    let error = test
        .call_tool_raw(&agent, tool_name.as_str())
        .await
        .expect_err("missing middleware component must fail the invocation");

    let not_found = format!("Component for id {missing_component} not found");
    assert_worker_error!(
        error,
        WorkerExecutorError::InvocationFailed { error, .. } if error.message().contains(&not_found),
        "dispatch must resolve the pinned middleware rather than bypass it"
    );
    assert_eq!(
        test.service.tool_deployment_lookups(),
        vec![(
            test.context.default_environment_id,
            test.component.id,
            test.component.revision
        )]
    );

    Ok(())
}

/// Replay rehydrates the exact deployment revision that the discovery recorded, without a live
/// lookup, and fails when that revision no longer exists.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn tool_discovery_replay_rehydrates_exact_revision_without_live_lookup(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let test = DiscoveryTest::start(deps, last_unique_id, host_api_tests).await?;
    let agent_type = AgentTypeName("GolemHostApi".to_string());
    let alpha = ComponentId::new();
    test.service.deploy_tools(
        &test.component,
        deployment_state(
            &agent_type,
            1,
            ComponentRevision::try_from(1_u64).unwrap(),
            &[("alpha", alpha, true)],
        ),
    );
    let agent = test
        .start_agent(
            &test.component,
            agent_key!("GolemHostApi", "tool-discovery-replay"),
        )
        .await?;

    // The live discovery records revision 1.
    assert_eq!(
        test.record_all_tools(&agent).await?,
        vec![summary("alpha", alpha)]
    );
    assert_eq!(test.service.tool_deployment_calls(), 1);
    test.executor.check_oplog_is_queryable(&agent.id).await?;
    assert_eq!(
        test.recorded_discovery(&agent, Some(1))
            .await?
            .dynamic_tools,
        Vec::new()
    );

    // Replay after a newer deployment uses revision 1; a live call uses the newer one.
    let beta = ComponentId::new();
    test.service.deploy_tools(
        &test.component,
        deployment_state(
            &agent_type,
            2,
            ComponentRevision::try_from(1_u64).unwrap(),
            &[("beta", beta, true)],
        ),
    );
    let test = test.restart(Teardown::Drop).await?;
    assert_eq!(
        test.recorded_tools(&agent).await?,
        vec![summary("alpha", alpha)]
    );
    assert_eq!(
        test.service.tool_deployment_calls(),
        1,
        "replay must not consult the current environment state"
    );
    assert_eq!(
        test.service.tool_deployment_revision_lookups(),
        vec![(
            test.context.default_environment_id,
            1_u64.try_into().unwrap()
        )]
    );
    assert_eq!(test.all_tools(&agent).await?, vec![summary("beta", beta)]);
    assert_eq!(test.service.tool_deployment_calls(), 2);

    // Replay fails when revision 1 no longer exists.
    test.service.remove_tool_deployment_revision(
        test.context.default_environment_id,
        1_u64.try_into().unwrap(),
    );
    let test = test.restart(Teardown::Drop).await?;
    let missing = test.recorded_tools(&agent).await.unwrap_err();
    assert_worker_error!(
        missing,
        WorkerExecutorError::InvocationFailed { error, .. } if error.message().contains("does not exist"),
        "replay of a removed deployment revision fails"
    );
    assert_eq!(
        test.service.tool_deployment_calls(),
        2,
        "missing history must not fall back to a current deployment"
    );
    assert_eq!(test.service.tool_deployment_revision_lookups().len(), 2);

    Ok(())
}

/// A tool that middleware presents under another name is still found by its binding name, live
/// and on replay.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn middleware_renamed_tool_keeps_binding_lookup_name_live_and_on_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let test = DiscoveryTest::start(deps, last_unique_id, host_api_tests).await?;
    let agent_type = AgentTypeName("GolemHostApi".to_string());
    let tool_name = ToolName::try_from("beta").unwrap();
    let tool_component = ComponentId::new();
    let mut deployment = deployment_state(
        &agent_type,
        1,
        test.component.revision,
        &[(tool_name.as_str(), tool_component, true)],
    );
    rename_tool_with_middleware(&mut deployment, &agent_type, &tool_name, "adapter-a");
    test.service.deploy_tools(&test.component, deployment);
    let agent = test
        .start_agent(
            &test.component,
            agent_key!("GolemHostApi", "middleware-renamed-discovery"),
        )
        .await?;

    assert_eq!(
        test.record_all_tools(&agent).await?,
        vec![summary("beta", tool_component)]
    );
    assert_eq!(
        test.tool(&agent, "beta").await?,
        Some(summary("beta", tool_component))
    );

    let test = test.restart(Teardown::Drop).await?;
    assert_eq!(
        test.recorded_tools(&agent).await?,
        vec![summary("beta", tool_component)]
    );
    assert_eq!(
        test.service.tool_deployment_revision_lookups(),
        vec![
            (
                test.context.default_environment_id,
                1_u64.try_into().unwrap()
            ),
            (
                test.context.default_environment_id,
                1_u64.try_into().unwrap()
            ),
        ],
        "both get_all_tools and get_tool must rehydrate their recorded deployment during replay"
    );

    Ok(())
}

/// Replay keeps "no deployment" and "an empty deployment" apart: the first replays as `None`,
/// the second rehydrates its exact revision, and neither picks a later deployment.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn tool_discovery_replay_distinguishes_absent_and_empty_deployments(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let test = DiscoveryTest::start(deps, last_unique_id, host_api_tests).await?;
    let agent_type = AgentTypeName("GolemHostApi".to_string());

    let absent = test
        .start_agent(
            &test.component,
            agent_key!("GolemHostApi", "tool-discovery-absent-replay"),
        )
        .await?;
    assert_eq!(test.record_all_tools(&absent).await?, Vec::new());
    assert_eq!(
        test.recorded_discovery(&absent, None).await?.dynamic_tools,
        Vec::new()
    );

    let empty_revision = DeploymentRevision::try_from(10_u64).unwrap();
    test.service.deploy_tools(
        &test.component,
        deployment_state(
            &agent_type,
            empty_revision.get(),
            test.component.revision,
            &[],
        ),
    );
    let empty = test
        .start_agent(
            &test.component,
            agent_key!("GolemHostApi", "tool-discovery-empty-replay"),
        )
        .await?;
    assert_eq!(test.record_all_tools(&empty).await?, Vec::new());
    assert_eq!(
        test.recorded_discovery(&empty, Some(empty_revision.get()))
            .await?
            .dynamic_tools,
        Vec::new()
    );

    test.service.deploy_tools(
        &test.component,
        deployment_state(
            &agent_type,
            11,
            test.component.revision,
            &[("populated", ComponentId::new(), true)],
        ),
    );
    let test = test.restart(Teardown::Drop).await?;
    for agent in [&absent, &empty] {
        assert_eq!(test.recorded_tools(agent).await?, Vec::new());
    }
    assert_eq!(
        test.service.tool_deployment_revision_lookups(),
        vec![(test.context.default_environment_id, empty_revision)],
        "absence must replay as None while an empty deployment must rehydrate its exact revision"
    );
    assert_eq!(
        test.service.tool_deployment_calls(),
        2,
        "neither replay may select the later populated deployment"
    );

    Ok(())
}

/// Dynamic discovery records the MCP observations in import order, with their exclusions, and
/// replay returns the recorded tools without resolving MCP again.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn dynamic_tool_discovery_records_ordered_observations_and_replays_without_resolution(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let test = DiscoveryTest::start(deps, last_unique_id, host_api_tests).await?;
    let agent_type = AgentTypeName("GolemHostApi".to_string());
    let mut deployment = deployment_state(
        &agent_type,
        20,
        test.component.revision,
        &[
            ("native-bound", ComponentId::new(), true),
            ("native-unbound", ComponentId::new(), false),
        ],
    );
    add_mcp_imports(&mut deployment, 3);
    test.service.deploy_tools(&test.component, deployment);
    let sources = (0..3)
        .map(|index| mcp_source(test.context.default_environment_id, 20, index))
        .collect::<Vec<_>>();
    test.service.set_mcp_observation(
        sources[0].clone(),
        Ok(mcp_observation(
            sources[0].clone(),
            &["first", "duplicate", "native-bound", "native-unbound"],
        )),
    );
    let mut empty = mcp_observation(sources[1].clone(), &[]);
    empty.diagnostics.push(Diagnostic {
        upstream_name: "excluded-upstream".to_string(),
        reason: "excluded by test policy".to_string(),
    });
    test.service
        .set_mcp_observation(sources[1].clone(), Ok(empty));
    test.service.set_mcp_observation(
        sources[2].clone(),
        Ok(mcp_observation(
            sources[2].clone(),
            &["duplicate", "later-only"],
        )),
    );
    let agent = test
        .start_agent(
            &test.component,
            agent_key!("GolemHostApi", "dynamic-discovery-replay"),
        )
        .await?;

    // The live discovery: the bound native tool, then the first definition of each MCP name.
    let recorded = test.record_all_tools(&agent).await?;
    assert_eq!(
        tool_names(&recorded),
        vec!["native-bound", "first", "duplicate", "later-only"]
    );
    let requests = test.service.mcp_observation_requests();
    assert_eq!(
        requests
            .iter()
            .map(|(source, _)| source)
            .collect::<Vec<_>>(),
        sources.iter().collect::<Vec<_>>(),
        "each import observed once, in order"
    );
    assert!(
        requests
            .iter()
            .all(|(_, auth)| matches!(auth, AuthCtx::Agent(_))),
        "observed as the agent"
    );

    // The recorded snapshot keeps every observation as it was, also the empty one.
    let snapshot = test.recorded_discovery(&agent, Some(20)).await?;
    assert_eq!(
        snapshot
            .dynamic_tools
            .iter()
            .map(|observation| observation.import_index)
            .collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    assert_eq!(snapshot.dynamic_tools[1].tools.0, Vec::new());
    assert_eq!(
        snapshot.dynamic_tools[1].exclusions,
        vec![(
            "excluded-upstream".to_string(),
            "excluded by test policy".to_string()
        )]
    );
    assert_eq!(
        snapshot
            .dynamic_tools
            .iter()
            .flat_map(|observation| observation.tools.0.iter())
            .filter_map(|tool| tool.definition.name())
            .collect::<Vec<_>>(),
        vec![
            "first",
            "duplicate",
            "native-bound",
            "native-unbound",
            "duplicate",
            "later-only"
        ]
    );

    // A newer deployment with another import: replay ignores it, a live call uses it.
    test.service.clear_mcp_observations();
    let mut newer = deployment_state(&agent_type, 21, test.component.revision, &[]);
    add_mcp_imports(&mut newer, 1);
    test.service.deploy_tools(&test.component, newer);
    let newer_source = mcp_source(test.context.default_environment_id, 21, 0);
    test.service.set_mcp_observation(
        newer_source.clone(),
        Ok(mcp_observation(newer_source, &["fresh"])),
    );
    let test = test.restart(Teardown::Drop).await?;
    let replayed = test.recorded_tools(&agent).await?;
    assert_eq!(tool_names(&replayed), tool_names(&recorded));
    assert_eq!(
        test.service.mcp_observation_requests().len(),
        3,
        "replay resolved MCP"
    );
    let fresh = test.all_tools(&agent).await?;
    assert_eq!(tool_names(&fresh), vec!["fresh"]);
    assert_eq!(test.service.mcp_observation_requests().len(), 4);
    Ok(())
}

/// A dynamic lookup observes the imports in order only until it finds the name, and a failed
/// earlier import fails the lookup instead of promoting a later definition.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn dynamic_tool_lookup_is_cold_ordered_and_fail_closed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let test = DiscoveryTest::start(deps, last_unique_id, host_api_tests).await?;
    let agent_type = AgentTypeName("GolemHostApi".to_string());
    let mut deployment = deployment_state(&agent_type, 30, test.component.revision, &[]);
    add_mcp_imports(&mut deployment, 2);
    test.service.deploy_tools(&test.component, deployment);
    let first = mcp_source(test.context.default_environment_id, 30, 0);
    let second = mcp_source(test.context.default_environment_id, 30, 1);
    test.service.set_mcp_observation(
        first.clone(),
        Ok(mcp_observation(first.clone(), &["winner"])),
    );
    test.service.set_mcp_observation(
        second.clone(),
        Ok(mcp_observation(second.clone(), &["winner", "later"])),
    );
    let agent = test
        .start_agent(
            &test.component,
            agent_key!("GolemHostApi", "dynamic-lookup-cold"),
        )
        .await?;

    let winner = test.tool(&agent, "winner").await?;
    assert_eq!(winner.as_ref().map(|tool| tool.0.as_str()), Some("winner"));
    assert_eq!(
        test.service
            .mcp_observation_requests()
            .iter()
            .map(|(source, _)| source.import_index)
            .collect::<Vec<_>>(),
        vec![0],
        "the lookup stops at the first import that has the name"
    );

    test.service.set_mcp_observation(
        first,
        Err(RegistryServiceError::NotFound(
            "first import unavailable".to_string(),
        )),
    );
    let requests_before = test.service.mcp_observation_requests().len();
    let error = test.tool(&agent, "later").await.unwrap_err();
    assert_worker_error!(
        error,
        WorkerExecutorError::InvocationFailed { error, .. } if error.message().contains("first import unavailable")
    );
    assert!(
        test.service.mcp_observation_requests()[requests_before..]
            .iter()
            .all(|(source, _)| source.import_index == 0),
        "a failed earlier import must not promote a later definition"
    );
    Ok(())
}

/// A discovery that runs out of HTTP quota suspends the agent and leaves its one discovery
/// call incomplete.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn dynamic_discovery_quota_exhaustion_suspends_without_completing_the_observation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let test = DiscoveryTest::start(deps, last_unique_id, host_api_tests).await?;
    let tool = DynamicTool::deploy(&test, 40, None);
    tool.observe_error(RegistryServiceError::LimitExceeded(
        "monthly HTTP budget".into(),
    ));
    let agent = test
        .start_agent(
            &test.component,
            agent_key!("GolemHostApi", "dynamic-discovery-quota"),
        )
        .await?;

    let invocation = test.executor.spawn_invoke_and_await(
        &agent.component,
        &agent.key,
        "record_all_tools",
        data_value!(),
    );
    test.executor
        .wait_for_status(&agent.id, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;

    let oplog = test
        .executor
        .get_oplog(&agent.id, OplogIndex::INITIAL)
        .await?;
    let discovery_starts = oplog.starts_of(GET_ALL_TOOLS);
    assert_eq!(
        discovery_starts.len(),
        1,
        "quota retry duplicated discovery Start"
    );
    assert!(
        oplog.call(discovery_starts[0].oplog_index).ends.is_empty(),
        "quota suspension must leave the discovery observation incomplete"
    );
    invocation.abort();
    Ok(())
}

/// A tool call that runs out of HTTP quota while it activates the dynamic tool suspends before
/// dispatch, and resumes to one dispatch once the quota is back.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn dynamic_tool_invocation_quota_exhaustion_during_activation_resumes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let calls = Arc::new(AtomicUsize::new(0));
    let server = mcp_server(post({
        let calls = calls.clone();
        move |axum::Json(body): axum::Json<Value>| {
            let calls = calls.clone();
            async move {
                assert_eq!(body["method"], "tools/call");
                calls.fetch_add(1, Ordering::SeqCst);
                axum::Json(json!({
                    "jsonrpc": "2.0",
                    "id": body["id"],
                    "result": {"content": []}
                }))
            }
        }
    }))
    .await?;

    let test = DiscoveryTest::start(deps, last_unique_id, host_api_tests).await?;
    let tool = DynamicTool::deploy(&test, 44, Some(&server));
    tool.observe_error(RegistryServiceError::LimitExceeded(
        "activation HTTP budget".into(),
    ));
    tool.grant(None);
    let agent = test
        .start_agent(
            &test.component,
            agent_key!("GolemHostApi", "dynamic-activation-quota"),
        )
        .await?;
    let invocation = test.spawn_call_tool(&agent, DYNAMIC_CALL);

    // Suspended before dispatch.
    test.executor
        .wait_for_status(&agent.id, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;
    assert_eq!(calls.load(Ordering::SeqCst), 0, "tools/call was dispatched");
    assert_eq!(test.service.mcp_observation_requests().len(), 1);
    let suspended = test
        .executor
        .get_oplog(&agent.id, OplogIndex::INITIAL)
        .await?;
    assert!(suspended.starts_of(ENTITY_INVOKE).is_empty());

    // Resumed with the quota back: one dispatch, one completed entity call.
    tool.observe(&[DYNAMIC_CALL]);
    test.executor.resume(&agent.id, false).await?;
    assert_eq!(
        invocation.await??.into_typed::<Result<(), String>>()?,
        Ok(())
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let completed = test
        .executor
        .get_oplog(&agent.id, OplogIndex::INITIAL)
        .await?;
    let starts = completed.starts_of(ENTITY_INVOKE);
    assert_eq!(starts.len(), 1);
    assert!(!completed.call(starts[0].oplog_index).ends.is_empty());
    Ok(())
}

/// An MCP server for `dynamic_tool_invocation_replays_committed_response_without_upstream_or_credentials`.
/// It records each call's idempotency key and counts one effect per key. The first call's
/// response body breaks after the effect, the second call hangs after the effect until the
/// crash, and the fifth call answers HTTP 401.
#[derive(Default)]
struct LossyMcp {
    requests: Arc<Mutex<Vec<(String, Value)>>>,
    effects: Arc<Mutex<BTreeMap<String, usize>>>,
    crash_after_effect: Arc<Notify>,
}

impl LossyMcp {
    fn handler(&self) -> MethodRouter {
        let requests = self.requests.clone();
        let effects = self.effects.clone();
        let crash_after_effect = self.crash_after_effect.clone();
        post(
            move |headers: http::HeaderMap, axum::Json(body): axum::Json<Value>| {
                let requests = requests.clone();
                let effects = effects.clone();
                let crash_after_effect = crash_after_effect.clone();
                async move {
                    let key = headers
                        .get("idempotency-key")
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .to_owned();
                    assert_eq!(body["method"], "tools/call");
                    assert_eq!(body["params"]["name"], DYNAMIC_CALL);
                    let count = {
                        let mut requests = requests.lock().unwrap();
                        requests.push((key.clone(), body.clone()));
                        requests.len()
                    };
                    if count == 5 {
                        return http::StatusCode::UNAUTHORIZED.into_response();
                    }
                    let effect = {
                        let mut effects = effects.lock().unwrap();
                        let next = effects.len() + 1;
                        *effects.entry(key).or_insert(next)
                    };
                    if count == 2 {
                        crash_after_effect.notify_one();
                        std::future::pending::<()>().await;
                    }
                    if count == 1 {
                        // The effect happened, but the HTTP body fails before its
                        // complete response reaches the executor.
                        return http::Response::builder()
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from_stream(futures::stream::iter([
                                Ok(bytes::Bytes::from_static(b"{\"jsonrpc\":\"2.0\",")),
                                Err(std::io::Error::other("lost MCP response")),
                            ])))
                            .unwrap();
                    }
                    axum::Json(json!({"jsonrpc":"2.0","id":body["id"],"result":{
                        "content":[{"type":"text","text":format!("effect {effect}")}],
                        "structuredContent":{"count":effect}
                    }}))
                    .into_response()
                }
            },
        )
    }

    fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    fn request_key(&self, index: usize) -> String {
        self.requests.lock().unwrap()[index].0.clone()
    }

    fn effect_count(&self) -> usize {
        self.effects.lock().unwrap().len()
    }
}

/// A dynamic tool call keeps one MCP idempotency key through a lost response and a crash, is
/// not repeated for the same invocation key, reports HTTP 401 once, and replays completely
/// without the upstream, credentials, metadata or a live deployment.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn dynamic_tool_invocation_replays_committed_response_without_upstream_or_credentials(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mcp = LossyMcp::default();
    let server = mcp_server(mcp.handler()).await?;
    let test = DiscoveryTest::start(deps, last_unique_id, host_api_tests).await?;
    let tool = DynamicTool::deploy(&test, 41, Some(&server));
    tool.observe(&[DYNAMIC_CALL]);
    let credential_generation = uuid::Uuid::new_v4();
    tool.grant(Some(credential_generation));
    let agent = test
        .start_agent(
            &test.component,
            agent_key!("GolemHostApi", "dynamic-invocation-admission"),
        )
        .await?;

    let test = recover_after_lost_response(test, &agent, &mcp).await?;
    check_later_dynamic_calls(&test, &agent, &mcp, &tool, credential_generation).await?;

    let oplog = test
        .executor
        .get_oplog(&agent.id, OplogIndex::INITIAL)
        .await?;
    let call = oplog
        .starts_of(MCP_CALL)
        .first()
        .copied()
        .expect("nested MCP Start");
    let response = oplog
        .call(call.oplog_index)
        .end_response::<RecordedMcpResponse>()?;
    let raw: Value = serde_json::from_slice(&response.result.unwrap())?;
    assert_eq!(
        raw["Ok"]["structuredContent"]["count"], 1,
        "the nested MCP call records the response of the first effect"
    );

    // A complete replay without the upstream, credentials or MCP metadata.
    let live_lookups = test.service.tool_deployment_calls();
    let exact_lookups = test.service.tool_deployment_revision_lookups().len();
    drop(server);
    test.service.clear_mcp_observations();
    test.service.clear_mcp_credentials();
    let test = test.restart(Teardown::Drop).await?;
    let recovered_agent_id = test
        .executor
        .invoke_and_await_agent(
            &agent.component,
            &agent.key,
            "get_self_metadata_result",
            data_value!(),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(recovered_agent_id, Ok(agent.id.agent_id.to_string()));
    assert_eq!(mcp.effect_count(), 2);
    assert_eq!(
        mcp.request_count(),
        5,
        "completed replay repeated MCP effect"
    );
    assert_eq!(
        test.service.mcp_credential_requests().len(),
        5,
        "replay acquired credentials"
    );
    assert_eq!(
        test.service.mcp_observation_requests().len(),
        3,
        "replay resolved metadata"
    );
    assert_eq!(
        test.service.mcp_unauthorized_reports(),
        vec![(tool.credential_source.clone(), Some(credential_generation))],
        "replay repeated authorization feedback"
    );
    assert_eq!(
        test.service.tool_deployment_calls(),
        live_lookups,
        "replay selected a live deployment"
    );
    assert_eq!(
        test.service.tool_deployment_revision_lookups().len(),
        exact_lookups,
        "bridge replay required registry access"
    );
    Ok(())
}

/// The first call loses its response and the second hangs; the executor crashes and the
/// invocation is retried with its key. The three MCP requests carry one key and make one
/// effect.
async fn recover_after_lost_response(
    test: DiscoveryTest,
    agent: &HostApiAgent,
    mcp: &LossyMcp,
) -> anyhow::Result<DiscoveryTest> {
    let invocation_key = IdempotencyKey::fresh();
    let invocation = test.spawn_call_tool_with_key(agent, &invocation_key, DYNAMIC_CALL);
    mcp.crash_after_effect.notified().await;
    let test = test.abort_and_restart(invocation, Teardown::Drop).await?;
    let result = test
        .call_tool_with_key(agent, &invocation_key, DYNAMIC_CALL)
        .await?;
    assert_eq!(result, Ok(()));

    let first_call_key = mcp.request_key(0);
    assert_eq!(mcp.request_count(), 3);
    assert_eq!(
        mcp.effect_count(),
        1,
        "response loss duplicated the logical effect"
    );
    assert!(
        mcp.requests
            .lock()
            .unwrap()
            .iter()
            .all(|(key, _)| key == &first_call_key),
        "inline retries and executor reconstruction must preserve the MCP idempotency key"
    );

    let duplicate = test
        .call_tool_with_key(agent, &invocation_key, DYNAMIC_CALL)
        .await?;
    assert_eq!(duplicate, Ok(()));
    assert_eq!(
        mcp.request_count(),
        3,
        "the same invocation key answers from the oplog"
    );
    Ok(test)
}

/// A new invocation key makes a new effect with a new MCP key, and HTTP 401 reaches the guest
/// as a tool failure, without a retry, with one unauthorized report. Every observation and
/// credential request was made as the agent.
async fn check_later_dynamic_calls(
    test: &DiscoveryTest,
    agent: &HostApiAgent,
    mcp: &LossyMcp,
    tool: &DynamicTool,
    credential_generation: uuid::Uuid,
) -> anyhow::Result<()> {
    let first_call_key = mcp.request_key(0);
    let next = test
        .call_tool_with_key(agent, &IdempotencyKey::fresh(), DYNAMIC_CALL)
        .await?;
    assert_eq!(next, Ok(()));
    assert_eq!(mcp.request_count(), 4);
    assert_ne!(mcp.request_key(3), first_call_key);
    assert_eq!(mcp.effect_count(), 2);

    let unauthorized = test
        .call_tool_with_key(agent, &IdempotencyKey::fresh(), DYNAMIC_CALL)
        .await?;
    assert!(
        unauthorized
            .as_ref()
            .is_err_and(|error| error.contains("RemoteInternalError") && error.contains("401")),
        "HTTP 401 must reach the guest as a categorized tool failure: {unauthorized:?}"
    );
    assert_eq!(mcp.request_count(), 5, "HTTP 401 was retried");
    assert_eq!(
        test.service.mcp_unauthorized_reports(),
        vec![(tool.credential_source.clone(), Some(credential_generation))],
        "HTTP 401 must report exactly one source and credential generation"
    );

    assert_eq!(
        test.service
            .mcp_observation_requests()
            .iter()
            .map(|(request, auth)| (request, matches!(auth, AuthCtx::Agent(_))))
            .collect::<Vec<_>>(),
        vec![
            (&tool.source, true),
            (&tool.source, true),
            (&tool.source, true)
        ]
    );
    let credential_requests = test.service.mcp_credential_requests();
    assert_eq!(credential_requests.len(), 5);
    assert_eq!(credential_requests[0].0, tool.credential_source);
    assert!(matches!(&credential_requests[0].1, AuthCtx::Agent(_)));
    Ok(())
}

/// An MCP server that answers each tools/call with JSON-RPC error -32602 (invalid params), but
/// only after the test releases that call.
struct HeldInvalidParamsMcp {
    server: LocalHttpServer,
    received: mpsc::UnboundedReceiver<()>,
    releases: Arc<Mutex<Vec<oneshot::Receiver<()>>>>,
    calls: Arc<AtomicUsize>,
}

impl HeldInvalidParamsMcp {
    async fn start() -> anyhow::Result<Self> {
        let (received_tx, received) = mpsc::unbounded_channel();
        let releases = Arc::new(Mutex::new(Vec::<oneshot::Receiver<()>>::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let server = mcp_server(post({
            let releases = releases.clone();
            let calls = calls.clone();
            move |axum::Json(body): axum::Json<Value>| {
                let release = releases.lock().unwrap().remove(0);
                let received_tx = received_tx.clone();
                calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert_eq!(body["method"], "tools/call");
                    received_tx.send(()).unwrap();
                    release.await.unwrap();
                    axum::Json(json!({
                        "jsonrpc": "2.0",
                        "id": body["id"],
                        "error": {"code": -32602, "message": "invalid parameters"}
                    }))
                    .into_response()
                }
            }
        }))
        .await?;
        Ok(Self {
            server,
            received,
            releases,
            calls,
        })
    }

    /// Holds the next call until the returned sender fires.
    fn hold_next_call(&self) -> oneshot::Sender<()> {
        let (release_tx, release_rx) = oneshot::channel();
        self.releases.lock().unwrap().push(release_rx);
        release_tx
    }

    async fn wait_for_call(&mut self) {
        self.received.recv().await.expect("tools/call received");
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

/// After an invalid-params answer, the executor refreshes the import to tell a removed tool
/// (`InvalidToolName`) from a tool that is present but excluded (`InvalidInput`). A completed
/// presence check replays without a refresh or credentials.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn dynamic_tool_invalid_params_forces_refresh_to_distinguish_removal_from_exclusion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut mcp = HeldInvalidParamsMcp::start().await?;
    let test = DiscoveryTest::start(deps, last_unique_id, host_api_tests).await?;
    let tool = DynamicTool::deploy(&test, 42, Some(&mcp.server));
    tool.observe(&[DYNAMIC_CALL]);
    tool.grant(None);
    let agent = test
        .start_agent(
            &test.component,
            agent_key!("GolemHostApi", "dynamic-invalid-params-presence"),
        )
        .await?;

    let test = removed_tool_case(test, &agent, &tool, &mut mcp).await?;
    tool.observe(&[DYNAMIC_CALL]);
    excluded_tool_case(&test, &agent, &tool, &mut mcp).await?;
    tool.observe(&[DYNAMIC_CALL]);

    // Both cases: the refresh sequence, and one completed call and presence check each.
    assert_eq!(
        test.service.mcp_observation_refreshes(),
        vec![false, true, true, false, true]
    );
    let requests = test.service.mcp_observation_requests();
    assert_eq!(requests.len(), 5);
    assert!(requests[1].0.upstream_tool_name.is_empty());
    assert!(requests[2].0.upstream_tool_name.is_empty());
    assert!(requests[4].0.upstream_tool_name.is_empty());
    let oplog = test
        .executor
        .get_oplog(&agent.id, OplogIndex::INITIAL)
        .await?;
    mcp_calls_ended_once(&oplog).check();
    assert_eq!(mcp.calls(), 2);

    // A complete replay without the upstream or MCP metadata.
    drop(mcp.server);
    test.service.clear_mcp_observations();
    test.service.clear_mcp_credentials();
    let test = test.restart(Teardown::Drop).await?;
    let recovered = test
        .executor
        .invoke_and_await_agent(
            &agent.component,
            &agent.key,
            "get_self_metadata_result",
            data_value!(),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(recovered, Ok(agent.id.agent_id.to_string()));
    assert_eq!(mcp.calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        test.service.mcp_observation_refreshes(),
        vec![false, true, true, false, true],
        "completed presence replay must not refresh"
    );
    assert_eq!(
        test.service.mcp_credential_requests().len(),
        2,
        "completed rejection replay acquired credentials"
    );
    Ok(())
}

/// Two `MCP_CALL` and two `MCP_PRESENCE` calls, each with exactly one `End`.
fn mcp_calls_ended_once(oplog: &[PublicOplogEntryWithIndex]) -> OplogRules<'_> {
    [MCP_CALL, MCP_PRESENCE]
        .into_iter()
        .fold(OplogRules::of(oplog), |rules, name| {
            rules
                .count(format!("{name} Start"), Count::exactly(2), move |entry| {
                    matches!(entry, PublicOplogEntry::Start(start) if start.function_name == name)
                })
                .calls(Calls::named(name))
                .each_has(Terminals::exactly(1).ends_only())
        })
}

/// The refresh after the invalid-params answer runs out of quota, so the agent suspends with
/// the call complete and the presence check incomplete. After a restart and resume, the
/// refreshed import does not list the tool: `InvalidToolName`.
async fn removed_tool_case(
    test: DiscoveryTest,
    agent: &HostApiAgent,
    tool: &DynamicTool,
    mcp: &mut HeldInvalidParamsMcp,
) -> anyhow::Result<DiscoveryTest> {
    let release = mcp.hold_next_call();
    let invocation_key = IdempotencyKey::fresh();
    let invocation = test.spawn_call_tool_with_key(agent, &invocation_key, DYNAMIC_CALL);
    mcp.wait_for_call().await;
    tool.observe_error(RegistryServiceError::LimitExceeded(
        "presence HTTP budget".into(),
    ));
    release.send(()).unwrap();

    test.executor
        .wait_for_status(&agent.id, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;
    let oplog = test
        .executor
        .get_oplog(&agent.id, OplogIndex::INITIAL)
        .await?;
    let remote = oplog
        .starts_of(MCP_CALL)
        .first()
        .copied()
        .expect("remote Start");
    let remote_end = oplog
        .call(remote.oplog_index)
        .ends
        .first()
        .copied()
        .expect("committed remote End");
    let presence = oplog
        .starts_of(MCP_PRESENCE)
        .first()
        .copied()
        .expect("presence Start");
    assert!(remote_end.oplog_index < presence.oplog_index);
    assert!(
        oplog.call(presence.oplog_index).ends.is_empty(),
        "quota must leave presence incomplete"
    );
    assert_eq!(mcp.calls(), 1);

    tool.observe(&[]);
    let test = test.abort_and_restart(invocation, Teardown::Drop).await?;
    test.executor.resume(&agent.id, false).await?;
    let error = test
        .call_tool_with_key(agent, &invocation_key, DYNAMIC_CALL)
        .await?
        .unwrap_err();
    assert!(
        error.contains("InvalidToolName"),
        "expected InvalidToolName: {error}"
    );
    Ok(test)
}

/// The refreshed import lists the tool as excluded by policy, so the tool is present:
/// `InvalidInput`.
async fn excluded_tool_case(
    test: &DiscoveryTest,
    agent: &HostApiAgent,
    tool: &DynamicTool,
    mcp: &mut HeldInvalidParamsMcp,
) -> anyhow::Result<()> {
    let release = mcp.hold_next_call();
    let invocation = test.spawn_call_tool_with_key(agent, &IdempotencyKey::fresh(), DYNAMIC_CALL);
    mcp.wait_for_call().await;
    let mut refreshed = mcp_observation(tool.source.clone(), &[]);
    refreshed.diagnostics.push(Diagnostic {
        upstream_name: DYNAMIC_CALL.into(),
        reason: "excluded by policy".into(),
    });
    test.service
        .set_mcp_observation(tool.source.clone(), Ok(refreshed));
    release.send(()).unwrap();

    let error = invocation
        .await??
        .into_typed::<Result<(), String>>()?
        .unwrap_err();
    assert!(
        error.contains("InvalidInput"),
        "expected InvalidInput: {error}"
    );
    Ok(())
}

/// An MCP server that records each call's idempotency key and effect, and hangs after the
/// first call's effect until the test crashes the executor.
#[derive(Default)]
struct CrashAfterFirstEffectMcp {
    requests: Arc<Mutex<Vec<String>>>,
    effects: Arc<Mutex<BTreeSet<String>>>,
    crash_after_effect: Arc<Notify>,
}

impl CrashAfterFirstEffectMcp {
    fn handler(&self) -> MethodRouter {
        let requests = self.requests.clone();
        let effects = self.effects.clone();
        let crash_after_effect = self.crash_after_effect.clone();
        post(
            move |headers: http::HeaderMap, axum::Json(body): axum::Json<Value>| {
                let requests = requests.clone();
                let effects = effects.clone();
                let crash_after_effect = crash_after_effect.clone();
                async move {
                    assert_eq!(body["method"], "tools/call");
                    let key = headers["idempotency-key"].to_str().unwrap().to_owned();
                    let first = {
                        let mut requests = requests.lock().unwrap();
                        requests.push(key.clone());
                        requests.len() == 1
                    };
                    effects.lock().unwrap().insert(key);
                    if first {
                        crash_after_effect.notify_one();
                        std::future::pending::<()>().await;
                    }
                    axum::Json(json!({"jsonrpc":"2.0","id":body["id"],"result":{"content":[]}}))
                }
            },
        )
    }
}

/// A crash during a dynamic tool call keeps the call's identity: recovery completes the
/// original MCP Start with the same child key and one upstream effect.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn dynamic_tool_crash_retains_call_identity(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mcp = CrashAfterFirstEffectMcp::default();
    let server = mcp_server(mcp.handler()).await?;
    let test = DiscoveryTest::start(deps, last_unique_id, host_api_tests).await?;
    let tool = DynamicTool::deploy(&test, 41, Some(&server));
    tool.observe(&[DYNAMIC_CALL]);
    tool.grant(None);
    let agent = test
        .start_agent(
            &test.component,
            agent_key!("GolemHostApi", "mcp-crash-recovery"),
        )
        .await?;
    let invocation_key = IdempotencyKey::fresh();
    let invocation = test.executor.spawn_invoke_and_await_with_key(
        &agent.component,
        &agent.key,
        &invocation_key,
        TOOL_RPC,
        data_value!(DYNAMIC_CALL, Vec::<String>::new(), "{}"),
    );
    mcp.crash_after_effect.notified().await;
    let before = test
        .executor
        .get_oplog(&agent.id, OplogIndex::INITIAL)
        .await?;
    let original = before
        .starts_of(MCP_CALL)
        .first()
        .expect("committed incomplete MCP Start")
        .oplog_index;
    assert!(before.call(original).ends.is_empty());

    let test = test.abort_and_restart(invocation, Teardown::Drop).await?;
    let result = test
        .executor
        .invoke_and_await_agent_with_key(
            &agent.component,
            &agent.key,
            &invocation_key,
            TOOL_RPC,
            data_value!(DYNAMIC_CALL, Vec::<String>::new(), "{}"),
        )
        .await;
    assert_eq!(result?.into_typed::<Result<(), String>>()?, Ok(()));

    {
        let requests = mcp.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0], requests[1],
            "call-local recovery changed the child key"
        );
    }
    let oplog = test
        .executor
        .get_oplog(&agent.id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        oplog.starts_of(MCP_CALL).len(),
        1,
        "recovery must retain the original MCP Start"
    );
    assert_eq!(
        oplog.call(original).ends.len(),
        1,
        "recovery must complete the original MCP Start"
    );
    assert_eq!(
        mcp.effects.lock().unwrap().len(),
        1,
        "recovery duplicated the upstream effect"
    );
    Ok(())
}

/// Resource limits that return one fixed entry for every account.
struct FixedLimits(Arc<AtomicResourceEntry>);

#[async_trait::async_trait]
impl ResourceLimits for FixedLimits {
    async fn initialize_account(
        &self,
        _account_id: AccountId,
    ) -> Result<Arc<AtomicResourceEntry>, WorkerExecutorError> {
        Ok(self.0.clone())
    }
}

/// With a per-invocation HTTP call limit of 0, the dynamic tool call traps before dispatch.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn dynamic_tool_per_invocation_http_limit_traps_before_dispatch(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    http_limit_case(last_unique_id, deps, host_api_tests, 0, 1).await
}

/// Within both HTTP limits, the dynamic tool call is dispatched once and uses one monthly call.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn dynamic_tool_within_http_limits_dispatches_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    http_limit_case(last_unique_id, deps, host_api_tests, 1, 1).await
}

/// With no monthly HTTP calls left, the dynamic tool call suspends before dispatch.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn dynamic_tool_monthly_http_limit_suspends_before_dispatch(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    http_limit_case(last_unique_id, deps, host_api_tests, 1, 0).await
}

/// Calls the dynamic tool once with a per-invocation HTTP call limit of `per_invocation` and
/// `monthly` HTTP calls left, and checks that the limits apply before dispatch.
async fn http_limit_case(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    per_invocation: u64,
    monthly: u64,
) -> anyhow::Result<()> {
    let requests = Arc::new(AtomicUsize::new(0));
    let server = mcp_server(post({
        let requests = requests.clone();
        move |axum::Json(body): axum::Json<Value>| {
            let requests = requests.clone();
            async move {
                requests.fetch_add(1, Ordering::SeqCst);
                axum::Json(json!({"jsonrpc":"2.0","id":body["id"],"result":{"content":[]}}))
            }
        }
    }))
    .await?;
    let entry = Arc::new(AtomicResourceEntry::new_with_all_limits(
        u64::MAX,
        usize::MAX,
        usize::MAX,
        u64::MAX,
        per_invocation,
        u64::MAX,
        monthly,
        u64::MAX,
        AtomicResourceEntry::UNLIMITED_CONCURRENT_AGENTS,
        AtomicResourceEntry::UNLIMITED_OPLOG_WRITES_PER_SECOND,
    ));
    let test = DiscoveryTest::start_with(
        deps,
        last_unique_id,
        host_api_tests,
        TestExecutorOverrides {
            resource_limits: Some(Arc::new(FixedLimits(entry.clone()))),
            ..Default::default()
        },
    )
    .await?;
    let tool = DynamicTool::deploy(&test, 43, Some(&server));
    tool.observe(&[DYNAMIC_CALL]);
    tool.grant(None);
    let agent = test
        .start_agent(
            &test.component,
            agent_key!(
                "GolemHostApi",
                format!("mcp-limits-{per_invocation}-{monthly}")
            ),
        )
        .await?;
    let invocation = test.spawn_call_tool(&agent, DYNAMIC_CALL);

    if monthly == 0 {
        test.executor
            .wait_for_status(&agent.id, AgentStatus::Suspended, SETTLE_TIMEOUT)
            .await?;
        let oplog = test
            .executor
            .get_oplog(&agent.id, OplogIndex::INITIAL)
            .await?;
        let starts = oplog.starts_of(MCP_CALL);
        assert_eq!(starts.len(), 1);
        let call = oplog.call(starts[0].oplog_index);
        assert!(
            call.ends.is_empty(),
            "quota suspension must leave the MCP call incomplete"
        );
        assert!(
            call.cancellations.is_empty(),
            "quota suspension must not invent cancellation"
        );
        invocation.abort();
        let _ = invocation.await;
    } else if per_invocation == 0 {
        let error = invocation
            .await?
            .expect_err("HTTP call limit must trap, not become a tool error");
        assert_worker_error!(
            error,
            WorkerExecutorError::InvocationFailed {
                error: AgentError::ExceededHttpCallLimit,
                ..
            }
        );
    } else {
        assert_eq!(
            invocation.await??.into_typed::<Result<(), String>>()?,
            Ok(())
        );
    }

    // Only a call within both limits reaches the upstream and uses a monthly call.
    let accepted = u64::from(per_invocation > 0 && monthly > 0);
    assert_eq!(requests.load(Ordering::SeqCst), accepted as usize);
    assert_eq!(entry.remaining_http_calls(), monthly - accepted);
    Ok(())
}

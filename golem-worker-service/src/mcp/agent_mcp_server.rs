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

use crate::mcp::agent_mcp_resource::McpResourceUri;
use crate::mcp::agent_mcp_tool::AgentMcpTool;
use crate::mcp::revision::SERVED_REVISIONS;
use crate::mcp::serving::StatelessServing;
use crate::mcp::{McpCapabilityLookup, McpDeployment, invoke};
use crate::service::worker::WorkerService;
use golem_service_base::mcp::CompiledMcp;
use poem::http;
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, model::*, service::RequestContext};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Serves the MCP requests of one deployment domain. It keeps no state between requests: every
/// request uses the authenticated deployment in its extensions.
#[derive(Clone)]
pub struct GolemAgentMcpServer {
    mcp_definitions_lookup: Arc<dyn McpCapabilityLookup>,
    worker_service: Arc<WorkerService>,
}

impl GolemAgentMcpServer {
    pub fn new(
        mcp_definitions_lookup: Arc<dyn McpCapabilityLookup>,
        worker_service: Arc<WorkerService>,
    ) -> Self {
        Self {
            mcp_definitions_lookup,
            worker_service,
        }
    }

    pub async fn invoke_tool(
        &self,
        args_map: JsonObject,
        mcp_tool: &AgentMcpTool,
    ) -> Result<CallToolResult, ErrorData> {
        invoke::tool::invoke_tool(args_map, mcp_tool, &self.worker_service, None).await
    }

    async fn run_tool(
        &self,
        request: CallToolRequestParams,
        deployment: Arc<McpDeployment>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let compiled = &deployment.compiled;
        if let Some(export) = compiled
            .tools
            .iter()
            .find(|tool| tool.mcp_name == request.name)
        {
            let (input, stdin) = export
                .parse_arguments(request.arguments.unwrap_or_default())
                .map_err(|error| ErrorData::invalid_params(error, None))?;
            let result = invoke::native_tool::invoke(
                &self.worker_service,
                compiled,
                export,
                input,
                stdin,
                // A closed response stream does not cancel the call.
                CancellationToken::new(),
                None,
            )
            .await;
            if result.is_err() {
                self.mcp_definitions_lookup
                    .invalidate(&compiled.domain)
                    .await;
                if let Ok(current) = self.mcp_definitions_lookup.get(&compiled.domain).await
                    && !same_deployment(compiled, &current.compiled)
                {
                    return Err(invoke::native_tool::changed_tool_set());
                }
            }
            return result.map(Into::into);
        }
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        deployment.capabilities()?.router.call(tcc).await
    }

    async fn run_resource(
        &self,
        uri: String,
        deployment: &McpDeployment,
    ) -> Result<ReadResourceResponse, McpError> {
        let resource_registry = &deployment.capabilities()?.resources;

        if let Some(resource) = resource_registry.get_static(&uri) {
            return invoke::resource::invoke_resource(
                &self.worker_service,
                resource,
                &uri,
                None,
                None,
            )
            .await
            .map(Into::into);
        }

        let parsed_resource_uri = McpResourceUri::parse(&uri)
            .map_err(|e| McpError::invalid_params(format!("Invalid resource URI: {e}"), None))?;

        if let Some((resource, params)) =
            resource_registry.extract_mcp_resource_with_input(&parsed_resource_uri)
        {
            return invoke::resource::invoke_resource(
                &self.worker_service,
                resource,
                &uri,
                Some(params),
                None,
            )
            .await
            .map(Into::into);
        }

        Err(McpError::invalid_params(
            format!("Resource not found for URI: {}", uri),
            None,
        ))
    }
}

fn authenticated_deployment(
    context: &RequestContext<RoleServer>,
) -> Result<&Arc<McpDeployment>, ErrorData> {
    context
        .extensions
        .get::<http::request::Parts>()
        .and_then(|parts| parts.extensions.get::<StatelessServing>())
        .map(|serving| &serving.0)
        .ok_or_else(|| {
            ErrorData::invalid_params("MCP request has no authenticated deployment", None)
        })
}

fn same_deployment(left: &CompiledMcp, right: &CompiledMcp) -> bool {
    left.domain == right.domain
        && left.environment_id == right.environment_id
        && left.deployment_revision == right.deployment_revision
}

#[allow(deprecated)]
impl ServerHandler for GolemAgentMcpServer {
    fn get_info(&self) -> ServerInfo {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_prompts()
                .enable_resources()
                .enable_tools()
                .build(),
        )
        .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
    }

    fn supported_protocol_versions(&self) -> std::borrow::Cow<'static, [ProtocolVersion]> {
        std::borrow::Cow::Borrowed(SERVED_REVISIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = authenticated_deployment(&context)?
            .capabilities()?
            .tools
            .to_vec();
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<CallToolResponse, rmcp::ErrorData> {
        let deployment = authenticated_deployment(&context)?.clone();
        self.run_tool(request, deployment, context).await
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let resource_list = authenticated_deployment(&context)?
            .capabilities()?
            .resources
            .list_static_resources();

        tracing::info!("Listing {} static resources", resource_list.len());

        Ok(ListResourcesResult::with_all_items(resource_list))
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        let resource_templates = authenticated_deployment(&context)?
            .capabilities()?
            .resources
            .list_resource_templates();

        tracing::info!("Listing {} resource templates", resource_templates.len());

        Ok(ListResourceTemplatesResult::with_all_items(
            resource_templates,
        ))
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        let prompt_list = authenticated_deployment(&context)?
            .capabilities()?
            .prompts
            .list_prompts();

        tracing::info!("Listing {} prompts", prompt_list.len());

        Ok(ListPromptsResult::with_all_items(prompt_list))
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, McpError> {
        authenticated_deployment(&context)?
            .capabilities()?
            .prompts
            .get_by_name(&request.name)
            .map(|p| p.get_prompt_result().into())
            .ok_or_else(|| {
                McpError::invalid_params(format!("Prompt not found: {}", request.name), None)
            })
    }

    async fn read_resource(
        &self,
        ReadResourceRequestParams { uri, .. }: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        self.run_resource(uri, authenticated_deployment(&context)?)
            .await
    }

    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, McpError> {
        authenticated_deployment(&context)?;
        self.negotiate_initialize(&request)
    }
}

#[cfg(test)]
mod tests {
    use crate::mcp::deployment::agent_capabilities_from_deployment;
    use golem_common::model::account::{AccountEmail, AccountId};
    use golem_common::model::agent::{
        AgentMode, AgentTypeName, RegisteredAgentTypeImplementer, Snapshotting,
    };
    use golem_common::model::application::ApplicationName;
    use golem_common::model::component::{ComponentId, ComponentRevision};
    use golem_common::model::deployment::DeploymentRevision;
    use golem_common::model::domain_registration::Domain;
    use golem_common::model::environment::{EnvironmentId, EnvironmentName};
    use golem_common::schema::{
        AgentConstructorSchema, AgentMethodSchema, AgentTypeKind, AgentTypeSchema, InputSchema,
        OutputSchema, RegisteredAgentTypeSchema, SchemaGraph,
    };
    use golem_schema::Empty;
    use golem_service_base::mcp::CompiledMcp;
    use test_r::test;

    fn agent_type(kind: AgentTypeKind, name: &str) -> RegisteredAgentTypeSchema {
        RegisteredAgentTypeSchema {
            agent_type: AgentTypeSchema {
                kind,
                type_name: AgentTypeName(name.to_string()),
                description: String::new(),
                source_language: String::new(),
                schema: SchemaGraph::empty(),
                constructor: AgentConstructorSchema {
                    name: None,
                    description: String::new(),
                    prompt_hint: Some("constructor prompt".to_string()),
                    input_schema: InputSchema::Parameters(vec![]),
                },
                methods: vec![AgentMethodSchema {
                    name: "call".to_string(),
                    description: String::new(),
                    prompt_hint: Some("method prompt".to_string()),
                    input_schema: InputSchema::Parameters(vec![]),
                    output_schema: OutputSchema::Unit,
                    http_endpoint: vec![],
                    read_only: None,
                }],
                dependencies: vec![],
                mode: AgentMode::Durable,
                serial: true,
                http_mount: None,
                snapshotting: Snapshotting::Disabled(Empty {}),
                config: vec![],
                a2a: None,
            },
            implemented_by: RegisteredAgentTypeImplementer {
                component_id: ComponentId::new(),
                component_revision: ComponentRevision::INITIAL,
                component_name: "component".to_string(),
                account_id: AccountId::new(),
                account_email: AccountEmail::new("owner@example.com"),
            },
        }
    }

    fn deployment(agent_type: RegisteredAgentTypeSchema) -> CompiledMcp {
        CompiledMcp {
            account_id: AccountId::new(),
            account_email: AccountEmail::new("owner@example.com"),
            environment_id: EnvironmentId::new(),
            application_name: ApplicationName("app".to_string()),
            environment_name: EnvironmentName("dev".to_string()),
            deployment_revision: DeploymentRevision::INITIAL,
            domain: Domain("mcp.example.com".to_string()),
            security_scheme_name: None,
            security_scheme: None,
            registered_agent_types: vec![agent_type],
            tools: vec![],
        }
    }

    #[test]
    fn tooling_corpus_controls_mcp_agent_discovery_by_kind() {
        let corpus: serde_json::Value = serde_json::from_str(include_str!(
            "../../../golem-service-base/tests/fixtures/http-handlers/corpus.json"
        ))
        .unwrap();

        for id in ["tooling-router-discovery", "tooling-name-not-kind"] {
            let case = corpus["cases"]
                .as_array()
                .unwrap()
                .iter()
                .find(|case| case["id"] == id)
                .unwrap();
            let kind = match case["input"]["kind"].as_str().unwrap() {
                "regular" => AgentTypeKind::Regular,
                "http-router" => AgentTypeKind::HttpRouter,
                other => panic!("{id}: unsupported agent kind {other}"),
            };
            let name = case["input"]["name"].as_str().unwrap_or("Router");
            let capabilities =
                agent_capabilities_from_deployment(&deployment(agent_type(kind, name)));
            let included = !capabilities.tools.is_empty()
                || !capabilities.resources.is_empty()
                || !capabilities.prompts.is_empty();

            assert_eq!(
                included,
                case["expect"]["included"].as_bool().unwrap(),
                "{id}"
            );
        }
    }

    mod serving {
        use super::super::GolemAgentMcpServer;
        use crate::config::McpConfig;
        use crate::mcp::invoke::test_support::{NativeSessions, streamed_messages};
        use crate::mcp::serving::StatelessServing;
        use crate::mcp::{
            InvocationHarness, McpCapabilitiesLookupError, McpCapabilityLookup, McpDeployment,
            mcp_http_transport_config,
        };
        use futures::StreamExt;
        use golem_common::model::agent::{AgentMode, InvocationFreshnessDisposition};
        use golem_common::model::deployment::DeploymentRevision;
        use golem_common::model::domain_registration::Domain;
        use poem::endpoint::{BoxEndpoint, TowerCompatExt};
        use poem::http::Method;
        use poem::{Endpoint, EndpointExt, Request};
        use rmcp::ServerHandler;
        use rmcp::model::ProtocolVersion;
        use rmcp::transport::StreamableHttpService;
        use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
        use serde_json::{Value, json};
        use std::sync::{Arc, Mutex};
        use test_r::test;

        #[derive(Default)]
        enum LookupPhase {
            #[default]
            Empty,
            Stale {
                cached: Arc<McpDeployment>,
                replacement: Arc<McpDeployment>,
            },
            Current(Arc<McpDeployment>),
        }

        impl LookupPhase {
            fn transition(&self, invalidated_domain: &Domain) -> Option<Self> {
                match self {
                    Self::Stale { replacement, .. }
                        if &replacement.compiled.domain == invalidated_domain =>
                    {
                        Some(Self::Current(replacement.clone()))
                    }
                    _ => None,
                }
            }
        }

        #[derive(Default)]
        struct Lookup {
            phase: Mutex<LookupPhase>,
        }

        impl Lookup {
            fn stale(cached: Arc<McpDeployment>, replacement: Arc<McpDeployment>) -> Self {
                Self {
                    phase: Mutex::new(LookupPhase::Stale {
                        cached,
                        replacement,
                    }),
                }
            }
        }

        #[async_trait::async_trait]
        impl McpCapabilityLookup for Lookup {
            async fn get(
                &self,
                domain: &Domain,
            ) -> Result<Arc<McpDeployment>, McpCapabilitiesLookupError> {
                let phase = self.phase.lock().unwrap();
                let deployment = match &*phase {
                    LookupPhase::Empty => None,
                    LookupPhase::Stale { cached, .. } | LookupPhase::Current(cached) => {
                        Some(cached)
                    }
                };
                deployment
                    .filter(|deployment| &deployment.compiled.domain == domain)
                    .cloned()
                    .ok_or_else(|| McpCapabilitiesLookupError::UnknownSite(domain.clone()))
            }
            async fn invalidate(&self, domain: &Domain) {
                let mut phase = self.phase.lock().unwrap();
                if let Some(next) = phase.transition(domain) {
                    *phase = next;
                }
            }
            async fn invalidate_all(&self) {}
        }

        fn server(harness: &InvocationHarness) -> GolemAgentMcpServer {
            GolemAgentMcpServer::new(Arc::new(Lookup::default()), harness.worker_service.clone())
        }

        /// The stateless rmcp service over Golem's handler, with no session layer in front.
        fn endpoint(harness: &InvocationHarness, lookup: Lookup) -> BoxEndpoint<'static> {
            let worker_service = harness.worker_service.clone();
            let lookup = Arc::new(lookup);
            StreamableHttpService::new(
                move || {
                    Ok(GolemAgentMcpServer::new(
                        lookup.clone(),
                        worker_service.clone(),
                    ))
                },
                Arc::new(NeverSessionManager::default()),
                mcp_http_transport_config(&McpConfig::default()),
            )
            .compat()
            .map_to_response()
            .boxed()
        }

        fn post(body: Value, serving: StatelessServing) -> Request {
            let mut request = Request::builder()
                .method(Method::POST)
                .uri_str("/mcp")
                .header("host", "tools.example.com")
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .body(serde_json::to_vec(&body).unwrap());
            request.extensions_mut().insert(serving);
            request
        }

        /// The JSON-RPC messages of the streamed response to `request`.
        async fn messages(endpoint: &BoxEndpoint<'static>, request: Request) -> Vec<Value> {
            streamed_messages(endpoint.call(request).await.unwrap()).await
        }

        fn list(id: i64) -> Value {
            json!({"jsonrpc": "2.0", "id": id, "method": "tools/list"})
        }

        fn call(id: i64, name: &str) -> Value {
            json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                   "params": {"name": name, "arguments": {}}})
        }

        fn initial_deployment(harness: &InvocationHarness, native: bool) -> Arc<McpDeployment> {
            Arc::new(McpDeployment::new(harness.compiled_mcp(
                "tools.example.com",
                DeploymentRevision::INITIAL,
                native,
            )))
        }

        fn stateless(harness: &InvocationHarness, native: bool) -> StatelessServing {
            StatelessServing(initial_deployment(harness, native))
        }

        #[test]
        async fn the_handler_serves_lists_and_calls_without_the_session_layer() {
            let harness = InvocationHarness::with_run_method(AgentMode::Durable);
            let endpoint = endpoint(&harness, Lookup::default());
            let serving = stateless(&harness, false);

            let listed = messages(&endpoint, post(list(1), serving.clone())).await;
            assert_eq!(listed[0]["result"]["tools"][0]["name"], "mcp-agent-run");
            let called = messages(&endpoint, post(call(2, "mcp-agent-run"), serving)).await;
            assert!(called[0].get("result").is_some(), "{called:?}");
        }

        #[test]
        async fn tool_set_changed_gives_the_error_and_no_notification() {
            let harness = InvocationHarness::with_run_method(AgentMode::Durable);
            let cached = initial_deployment(&harness, true);
            let replacement = Arc::new(McpDeployment::new(harness.compiled_mcp(
                "tools.example.com",
                DeploymentRevision::INITIAL.next().unwrap(),
                false,
            )));
            let lookup = Lookup::stale(cached.clone(), replacement);
            let refused = messages(
                &endpoint(&harness, lookup),
                post(call(1, "native"), StatelessServing(cached)),
            )
            .await;
            assert_eq!(harness.native_session_keys().len(), 1);
            assert_eq!(refused.len(), 1, "{refused:?}");
            assert_eq!(refused[0]["id"], 1);
            assert_eq!(refused[0]["error"]["code"], -32602);
            assert_eq!(
                refused[0]["error"]["message"],
                "tool set changed; list tools again"
            );
        }

        /// The executor selects a native tool from the deployment revision that the call names,
        /// so its rejection for another revision tells the client to list its tools again, also
        /// before the lookup sees the new deployment.
        #[test]
        async fn a_deployment_revision_rejection_gives_the_tool_set_changed_error() {
            let harness = InvocationHarness::with_run_method(AgentMode::Durable);
            harness.answer_native_sessions(NativeSessions::RejectDeploymentRevision);
            let refused = messages(
                &endpoint(&harness, Lookup::default()),
                post(call(1, "native"), stateless(&harness, true)),
            )
            .await;
            assert_eq!(refused.len(), 1, "{refused:?}");
            assert_eq!(refused[0]["error"]["code"], -32602);
            assert_eq!(
                refused[0]["error"]["message"],
                "tool set changed; list tools again"
            );
        }

        /// The worker service can find the other revision before it opens the session. The
        /// client gets the same answer, also when the lookup cannot refresh.
        #[test]
        async fn a_deployment_revision_refusal_before_the_session_gives_the_tool_set_changed_error()
        {
            let harness = InvocationHarness::with_run_method(AgentMode::Durable);
            harness.answer_native_sessions(NativeSessions::RefuseDeploymentRevision);
            let refused = messages(
                &endpoint(&harness, Lookup::default()),
                post(call(1, "native"), stateless(&harness, true)),
            )
            .await;
            assert_eq!(harness.native_session_keys().len(), 1);
            assert_eq!(refused.len(), 1, "{refused:?}");
            assert_eq!(refused[0]["error"]["code"], -32602);
            assert_eq!(
                refused[0]["error"]["message"],
                "tool set changed; list tools again"
            );
        }

        #[test]
        async fn a_call_without_a_key_keeps_todays_freshness() {
            let harness = InvocationHarness::with_run_method(AgentMode::Ephemeral);
            let endpoint = endpoint(&harness, Lookup::default());
            let serving = stateless(&harness, true);

            messages(&endpoint, post(call(1, "mcp-agent-run"), serving.clone())).await;
            messages(&endpoint, post(call(2, "mcp-agent-run"), serving.clone())).await;
            messages(&endpoint, post(call(3, "native"), serving.clone())).await;
            messages(&endpoint, post(call(4, "native"), serving)).await;

            let contexts = harness.contexts.lock().unwrap();
            assert_eq!(contexts.len(), 2);
            assert!(
                contexts
                    .iter()
                    .all(|context| context.freshness == InvocationFreshnessDisposition::KnownFresh),
                "an ephemeral call with no key is known to be fresh"
            );
            assert_ne!(contexts[0].idempotency_key, contexts[1].idempotency_key);
            let native_keys = harness.native_session_keys();
            assert_eq!(native_keys.len(), 2);
            assert!(native_keys.iter().all(|key| !key.is_empty()));
            assert_ne!(
                native_keys[0], native_keys[1],
                "each native call has a fresh key"
            );
        }

        #[test]
        fn get_tool_returns_none() {
            let harness = InvocationHarness::with_run_method(AgentMode::Durable);
            assert!(server(&harness).get_tool("mcp-agent-run").is_none());
        }

        #[test]
        fn supported_protocol_versions_are_the_served_revisions() {
            let harness = InvocationHarness::with_run_method(AgentMode::Durable);
            assert_eq!(
                server(&harness).supported_protocol_versions().as_ref(),
                [
                    ProtocolVersion::V_2025_03_26,
                    ProtocolVersion::V_2025_06_18,
                    ProtocolVersion::V_2025_11_25,
                    ProtocolVersion::V_2026_07_28,
                ]
            );
        }

        #[test]
        fn get_info_advertises_no_list_changed_and_no_logging() {
            let harness = InvocationHarness::with_run_method(AgentMode::Durable);
            let info = serde_json::to_value(server(&harness).get_info()).unwrap();
            let capabilities = &info["capabilities"];
            assert!(capabilities["tools"].is_object(), "{info}");
            assert!(capabilities["tools"].get("listChanged").is_none(), "{info}");
            assert!(capabilities.get("logging").is_none(), "{info}");
        }

        fn initialize(id: i64, revision: &str) -> Value {
            json!({"jsonrpc": "2.0", "id": id, "method": "initialize", "params": {
                "protocolVersion": revision, "capabilities": {},
                "clientInfo": {"name": "test", "version": "1"}
            }})
        }

        #[test]
        async fn initialize_echoes_a_served_revision_and_names_2025_11_25_for_others() {
            let harness = InvocationHarness::with_run_method(AgentMode::Durable);
            let endpoint = endpoint(&harness, Lookup::default());
            let negotiated =
                |messages: Vec<Value>| messages[0]["result"]["protocolVersion"].clone();
            let cases = [
                ("2025-03-26", "2025-03-26"),
                ("2025-06-18", "2025-06-18"),
                ("2025-11-25", "2025-11-25"),
                ("2024-11-05", "2025-11-25"),
                ("2026-07-28", "2025-11-25"),
            ];
            let answers: Vec<(Value, &str)> = futures::stream::iter(cases)
                .then(|(asked, expected)| {
                    let request = post(initialize(1, asked), stateless(&harness, false));
                    let endpoint = &endpoint;
                    async move { (negotiated(messages(endpoint, request).await), expected) }
                })
                .collect()
                .await;
            answers
                .iter()
                .for_each(|(negotiated, expected)| assert_eq!(negotiated, expected));
        }

        #[test]
        async fn initialize_advertises_tools_resources_and_prompts() {
            let harness = InvocationHarness::with_run_method(AgentMode::Durable);
            let answer = messages(
                &endpoint(&harness, Lookup::default()),
                post(initialize(1, "2025-06-18"), stateless(&harness, false)),
            )
            .await;
            let capabilities = &answer[0]["result"]["capabilities"];
            ["tools", "resources", "prompts"]
                .into_iter()
                .for_each(|capability| assert!(capabilities[capability].is_object(), "{answer:?}"));
        }
    }
}

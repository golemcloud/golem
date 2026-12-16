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

use crate::custom_api::http_test_context::{DomainEnvironment, per_database_test_context};
use golem_client::api::RegistryServiceClient;
use golem_common::base_model::agent::AgentTypeName;
use golem_common::base_model::domain_registration::Domain;
use golem_common::base_model::mcp_deployment::{McpDeploymentAgentOptions, McpDeploymentCreation};
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use http::HeaderValue;
use http::header::HOST;
use integration_tests::mcp_client::McpClient;
use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation, ProtocolVersion, Tool,
};
use rmcp::service::RunningService;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{ClientLifecycleMode, ClientServiceExt, RoleClient, ServiceExt};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Debug, Formatter};
use test_r::{define_matrix_dimension, tag};
use test_r::{inherit_test_dep, test};

inherit_test_dep!(EnvBasedTestDependencies);
inherit_test_dep!(
    #[tagged_as("postgres")]
    EnvBasedTestDependencies
);
inherit_test_dep!(
    #[tagged_as("sqlite")]
    EnvBasedTestDependencies
);

pub struct McpTestContext {
    pub domain: Domain,
    pub mcp_port: u16,
    pub custom_request_port: u16,
}

impl Debug for McpTestContext {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "McpTestContext")
    }
}

impl McpTestContext {
    async fn connect_mcp_client(&self) -> anyhow::Result<McpClient> {
        self.connect_mcp_client_on(self.mcp_port).await
    }

    async fn connect_mcp_client_on(&self, port: u16) -> anyhow::Result<McpClient> {
        McpClient::connect(reqwest::Client::new(), &self.mcp_url(port), &self.domain.0).await
    }

    fn mcp_url(&self, port: u16) -> String {
        format!("http://{}:{}/mcp", self.mcp_host(), port)
    }

    fn mcp_host(&self) -> &'static str {
        "127.0.0.1"
    }

    /// Calls the tool `name` and checks that the call did not fail.
    async fn successful_tool_call(&self, name: &str, arguments: Value) -> anyhow::Result<Value> {
        let client = self.connect_mcp_client().await?;
        let result = client.call_tool(name, arguments).await?;
        assert_eq!(
            result["isError"],
            json!(false),
            "Tool {name} returned an error: {result:?}"
        );
        Ok(result)
    }

    /// Reads the resource at `uri` and checks that it has `expected_count` contents.
    async fn resource_contents(
        &self,
        uri: &str,
        expected_count: usize,
    ) -> anyhow::Result<Vec<Value>> {
        let client = self.connect_mcp_client().await?;
        let result = client.read_resource(uri).await?;
        let contents = result["contents"].as_array().unwrap().clone();
        assert_eq!(
            contents.len(),
            expected_count,
            "Unexpected content count for {uri}: {contents:?}"
        );
        Ok(contents)
    }

    /// Gets the prompt `name`, checks that it is one user message, and returns its text.
    async fn user_prompt_text(&self, name: &str) -> anyhow::Result<String> {
        let client = self.connect_mcp_client().await?;
        let result = client.get_prompt(name).await?;
        let messages = result["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1, "Prompt {name} messages: {messages:?}");
        assert_eq!(
            messages[0]["role"].as_str(),
            Some("user"),
            "Prompt {name} messages: {messages:?}"
        );
        Ok(messages[0]["content"]["text"].as_str().unwrap().to_string())
    }
}

/// The agent types that the MCP deployment exposes.
const MCP_AGENTS: [&str; 4] = [
    "WeatherAgent",
    "WeatherAgentSingleton",
    "StaticResource",
    "DynamicResource",
];

/// Base64 of the `[1, 2, 3]` image bytes that the guest returns.
const SAMPLE_PNG_BASE64: &str = "AQID";

/// The string values of `item[key]` for the items that have one, sorted.
fn sorted_names(items: &[Value], key: &str) -> Vec<String> {
    let mut names: Vec<String> = items
        .iter()
        .filter_map(|item| item[key].as_str().map(String::from))
        .collect();
    names.sort();
    names
}

fn assert_listed(names: &[String], expected: &[&str], what: &str) {
    let missing: Vec<&str> = expected
        .iter()
        .copied()
        .filter(|name| !names.iter().any(|listed| listed == name))
        .collect();
    assert!(
        missing.is_empty(),
        "Expected {what} {missing:?} in {names:?}"
    );
}

fn assert_not_listed(names: &[String], rejected: &[&str], what: &str) {
    let unexpected: Vec<&str> = rejected
        .iter()
        .copied()
        .filter(|name| names.iter().any(|listed| listed == name))
        .collect();
    assert!(
        unexpected.is_empty(),
        "Unexpected {what} {unexpected:?} in {names:?}"
    );
}

/// Checks that `content` is JSON text that parses to `expected`.
fn assert_json_text(content: &Value, expected: Value) {
    assert_eq!(
        content["mimeType"].as_str(),
        Some("application/json"),
        "{content:?}"
    );
    let text = content["text"].as_str().unwrap();
    let json_value: Value = serde_json::from_str(text)
        .unwrap_or_else(|error| panic!("Content text {text:?} is not JSON: {error}"));
    assert_eq!(json_value, expected);
}

/// Checks that `content` is the sample PNG with its base64 data in `field`.
fn assert_sample_png(content: &Value, field: &str) {
    assert_eq!(content["mimeType"], "image/png", "{content:?}");
    assert_eq!(content[field], SAMPLE_PNG_BASE64, "{content:?}");
}

fn assert_unknown_location(value: &Value) {
    assert_eq!(value["lat"], json!(0.0));
    assert_eq!(value["long"], json!(0.0));
    assert_eq!(value["country"], "Unknown");
    assert_eq!(value["population"], "0");
}

async fn build_test_context(deps: &EnvBasedTestDependencies) -> McpTestContext {
    let DomainEnvironment {
        user,
        environment,
        domain,
        client,
        ..
    } = DomainEnvironment::create(deps).await.unwrap();

    user.component(&environment.id, "golem_it_mcp_release")
        .name("golem-it:mcp")
        .store()
        .await
        .unwrap();

    let mcp_deployment_creation = McpDeploymentCreation {
        domain: domain.clone(),
        tools: BTreeMap::new(),
        agents: BTreeMap::from_iter(MCP_AGENTS.map(|agent| {
            (
                AgentTypeName(agent.to_string()),
                McpDeploymentAgentOptions::default(),
            )
        })),
    };

    client
        .create_mcp_deployment(&environment.id.0, &mcp_deployment_creation)
        .await
        .unwrap();

    user.deploy_environment(environment.id).await.unwrap();

    McpTestContext {
        domain,
        mcp_port: deps.worker_service().mcp_port(),
        custom_request_port: deps.worker_service().custom_request_port(),
    }
}

per_database_test_context!(McpTestContext, build_test_context);

define_matrix_dimension!(db: McpTestContext -> "postgres", "sqlite");

#[test]
#[tracing::instrument]
async fn native_json_schema_and_structured_content(
    #[dimension(db)] ctx: &McpTestContext,
) -> anyhow::Result<()> {
    let client = ctx.connect_mcp_client().await?;
    let tools = client.list_tools().await?;
    let tool = tools
        .iter()
        .find(|tool| tool["name"] == "WeatherAgentSingleton-echo_json")
        .expect("JSON echo tool is exported");
    assert_eq!(tool["inputSchema"]["properties"]["value"], json!({}));
    let value = json!({"b": [1, null, {"x": "y"}], "a": 1.5});
    let result = client
        .call_tool("WeatherAgentSingleton-echo_json", json!({"value": value}))
        .await?;
    assert_ne!(result["isError"], json!(true));
    assert_eq!(result["structuredContent"]["value"], value);
    Ok(())
}

#[test]
#[tracing::instrument]
async fn list_tools(#[dimension(db)] ctx: &McpTestContext) -> anyhow::Result<()> {
    let client = ctx.connect_mcp_client().await?;
    let tools = client.list_tools().await?;

    let tool_names = sorted_names(&tools, "name");

    // WeatherAgent tools (with constructor param "name")
    assert_listed(
        &tool_names,
        &[
            "WeatherAgent-get_weather_report_for_city",
            "WeatherAgent-get_weather_report_for_city_with_images",
            "WeatherAgent-get_weather_report_for_city_text",
            "WeatherAgent-get_snow_fall_image_for_city",
            "WeatherAgent-get_lat_long_for_city",
        ],
        "WeatherAgent tools",
    );
    assert_not_listed(
        &tool_names,
        &["WeatherAgent-stream_weather_report_for_city"],
        "streaming methods exported as tools",
    );

    // WeatherAgentSingleton tools (no constructor params)
    assert_listed(
        &tool_names,
        &[
            "WeatherAgentSingleton-get_weather_report_for_city",
            "WeatherAgentSingleton-get_weather_report_for_city_with_images",
            "WeatherAgentSingleton-get_weather_report_for_city_text",
            "WeatherAgentSingleton-get_snow_fall_image_for_city",
            "WeatherAgentSingleton-get_lat_long_for_city",
        ],
        "WeatherAgentSingleton tools",
    );

    // StaticResource and DynamicResource methods are read-only and have no input params,
    // so they are exposed as resources, not tools.
    assert!(
        !tool_names.iter().any(|n| n.starts_with("StaticResource")),
        "StaticResource methods must not be tools: {tool_names:?}"
    );
    assert!(
        !tool_names.iter().any(|n| n.starts_with("DynamicResource")),
        "DynamicResource methods must not be tools: {tool_names:?}"
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn mcp_deployment_is_served_on_the_custom_request_port(
    #[dimension(db)] ctx: &McpTestContext,
) -> anyhow::Result<()> {
    let on_mcp_port = sorted_names(&ctx.connect_mcp_client().await?.list_tools().await?, "name");
    let on_custom_request_port = sorted_names(
        &ctx.connect_mcp_client_on(ctx.custom_request_port)
            .await?
            .list_tools()
            .await?,
        "name",
    );
    assert!(!on_mcp_port.is_empty());
    assert_eq!(on_custom_request_port, on_mcp_port);

    let http = reqwest::Client::new();

    // An MCP domain serves only the MCP routes, even on the shared port.
    let response = http
        .get(format!(
            "http://{}:{}/some/http/route",
            ctx.mcp_host(),
            ctx.custom_request_port
        ))
        .header("Host", &ctx.domain.0)
        .send()
        .await?;
    assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);

    // A client that is not a trusted ingress cannot reach the MCP domain with forwarded headers.
    let response = http
        .post(format!(
            "http://{}:{}/mcp",
            ctx.mcp_host(),
            ctx.custom_request_port
        ))
        .header("Host", "unknown.golem.test")
        .header("X-Forwarded-Host", &ctx.domain.0)
        .header("X-Forwarded-Proto", "https")
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .body("{}")
        .send()
        .await?;
    assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);

    Ok(())
}

/// Each port has its own MCP endpoint, and the endpoint keeps no session: `initialize` on one
/// port and the calls on the other port need nothing from each other.
#[test]
#[tag(db_postgres)]
#[tracing::instrument]
async fn any_port_serves_any_request(
    #[tagged_as("postgres")] ctx: &McpTestContext,
) -> anyhow::Result<()> {
    let on_mcp_port = McpClient::initialize(
        reqwest::Client::new(),
        &ctx.mcp_url(ctx.mcp_port),
        &ctx.domain.0,
        "2025-06-18",
    )
    .await?;
    assert_eq!(on_mcp_port.revision(), Some("2025-06-18"));

    let on_custom_request_port = on_mcp_port.at(&ctx.mcp_url(ctx.custom_request_port));
    on_custom_request_port
        .send_initialized_notification()
        .await?;
    let tools = on_custom_request_port.list_tools().await?;
    assert!(
        tools
            .iter()
            .any(|tool| tool["name"] == "WeatherAgent-get_weather_report_for_city"),
        "{tools:?}"
    );
    let result = on_custom_request_port
        .call_tool(
            "WeatherAgent-get_weather_report_for_city",
            json!({ "name": "across-ports", "city": "Sydney" }),
        )
        .await?;
    assert_eq!(
        result["structuredContent"]["value"],
        json!("Agent across-ports: This is a weather report for Sydney")
    );

    Ok(())
}

/// An rmcp client of the endpoint at `port` that uses `revision` and sends the deployment's domain
/// as `Host`. When `revision` has `initialize`, the client initializes. Otherwise, it discovers.
async fn rmcp_client(
    ctx: &McpTestContext,
    port: u16,
    revision: ProtocolVersion,
) -> anyhow::Result<RunningService<RoleClient, ClientConfig>> {
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(ctx.mcp_url(port))
            .custom_headers([(HOST, HeaderValue::from_str(&ctx.domain.0)?)].into()),
    );
    let config = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("golem-mcp-revision-test", "1"),
    );
    Ok(if revision.has_initialize() {
        config
            .with_protocol_version(revision)
            .serve(transport)
            .await?
    } else {
        config
            .serve_with_lifecycle(
                transport,
                ClientLifecycleMode::Discover {
                    preferred_versions: vec![revision],
                },
            )
            .await?
    })
}

/// A 2026-07-28 client and a 2025-06-18 client list and call the same tools.
#[test]
#[tracing::instrument]
async fn a_2026_client_and_a_2025_client_list_and_call_the_same_tools(
    #[dimension(db)] ctx: &McpTestContext,
) -> anyhow::Result<()> {
    let modern = rmcp_client(ctx, ctx.mcp_port, ProtocolVersion::V_2026_07_28).await?;
    let legacy = rmcp_client(ctx, ctx.custom_request_port, ProtocolVersion::V_2025_06_18).await?;
    let names = |tools: Vec<Tool>| {
        tools
            .into_iter()
            .map(|tool| tool.name.into_owned())
            .collect::<BTreeSet<_>>()
    };
    let modern_tools = names(modern.list_all_tools().await?);
    let legacy_tools = names(legacy.list_all_tools().await?);
    assert_eq!(modern_tools, legacy_tools);
    assert!(
        modern_tools.contains("WeatherAgent-get_weather_report_for_city"),
        "{modern_tools:?}"
    );

    let call = |name: &str| {
        CallToolRequestParams::new("WeatherAgent-get_weather_report_for_city".to_string())
            .with_arguments(
                json!({ "name": name, "city": "Sydney" })
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            )
    };
    let results = [
        modern.call_tool(call("revision-2026")).await?,
        legacy.call_tool(call("revision-2025")).await?,
    ];
    results
        .iter()
        .zip(["revision-2026", "revision-2025"])
        .for_each(|(result, name)| {
            assert_eq!(result.is_error, Some(false), "{result:?}");
            assert_eq!(
                result
                    .structured_content
                    .as_ref()
                    .map(|content| &content["value"]),
                Some(&json!(format!(
                    "Agent {name}: This is a weather report for Sydney"
                )))
            );
        });
    modern.cancel().await?;
    legacy.cancel().await?;
    Ok(())
}

/// `GET` and `DELETE` get `405`, an `initialize` that asks for 2024-11-05 gets a served revision,
/// and a `tools/list` that names 2024-11-05 gets `400`. None of them issues a session ID.
#[test]
#[tracing::instrument]
async fn session_methods_and_unserved_revisions_create_nothing(
    #[dimension(db)] ctx: &McpTestContext,
) -> anyhow::Result<()> {
    let http = reqwest::Client::new();
    let url = ctx.mcp_url(ctx.mcp_port);
    let request = |method: reqwest::Method| {
        http.request(method, &url)
            .header("Host", &ctx.domain.0)
            .header("Accept", "application/json, text/event-stream")
    };

    let session_methods = [
        request(reqwest::Method::GET).send().await?,
        request(reqwest::Method::GET)
            .header("Last-Event-ID", "0")
            .send()
            .await?,
        request(reqwest::Method::DELETE)
            .header("Mcp-Session-Id", "a-session")
            .send()
            .await?,
    ];
    session_methods.iter().for_each(|response| {
        assert_eq!(response.status(), reqwest::StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(response.headers()["Allow"], "POST");
        assert!(!response.headers().contains_key("mcp-session-id"));
    });

    let old = McpClient::initialize(http.clone(), &url, &ctx.domain.0, "2024-11-05").await?;
    assert_eq!(old.revision(), Some("2025-11-25"));

    let listed = request(reqwest::Method::POST)
        .header("Content-Type", "application/json")
        .header("MCP-Protocol-Version", "2024-11-05")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        .send()
        .await?;
    assert_eq!(listed.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(!listed.headers().contains_key("mcp-session-id"));
    Ok(())
}

#[test]
#[tracing::instrument]
async fn call_tool_weather_agent_string(
    #[dimension(db)] ctx: &McpTestContext,
) -> anyhow::Result<()> {
    let result = ctx
        .successful_tool_call(
            "WeatherAgent-get_weather_report_for_city",
            json!({ "name": "test-agent", "city": "Sydney" }),
        )
        .await?;

    assert_eq!(
        result["structuredContent"]["value"],
        json!("Agent test-agent: This is a weather report for Sydney")
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn call_tool_weather_agent_multimodal(
    #[dimension(db)] ctx: &McpTestContext,
) -> anyhow::Result<()> {
    let result = ctx
        .successful_tool_call(
            "WeatherAgent-get_weather_report_for_city_with_images",
            json!({ "name": "test-agent", "city": "Sydney" }),
        )
        .await?;

    let multimodal_array = &result["content"].as_array().unwrap();

    assert_eq!(multimodal_array.len(), 2);

    let unstructured_text_content = &multimodal_array[0];

    assert!(
        unstructured_text_content["text"]
            .as_str()
            .unwrap()
            .contains("snow fall in Sydney")
    );

    assert_sample_png(&multimodal_array[1], "data");

    Ok(())
}

#[test]
#[tracing::instrument]
async fn call_tool_weather_agent_unstructured_text(
    #[dimension(db)] ctx: &McpTestContext,
) -> anyhow::Result<()> {
    let result = ctx
        .successful_tool_call(
            "WeatherAgent-get_weather_report_for_city_text",
            json!({ "name": "test-agent", "city": "Sydney" }),
        )
        .await?;

    let unstructured_text = &result["content"].as_array().unwrap();

    assert!(
        unstructured_text[0]["text"]
            .as_str()
            .unwrap()
            .contains("unstructured weather report for Sydney"),
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn call_tool_weather_agent_unstructured_binary(
    #[dimension(db)] ctx: &McpTestContext,
) -> anyhow::Result<()> {
    let result = ctx
        .successful_tool_call(
            "WeatherAgent-get_snow_fall_image_for_city",
            json!({ "name": "test-agent", "city": "Sydney" }),
        )
        .await?;

    assert_sample_png(&result["content"][0], "data");

    Ok(())
}

#[test]
#[tracing::instrument]
async fn call_tool_weather_agent_component_model(
    #[dimension(db)] ctx: &McpTestContext,
) -> anyhow::Result<()> {
    let result = ctx
        .successful_tool_call(
            "WeatherAgent-get_lat_long_for_city",
            json!({ "name": "test-agent", "city": "Sydney" }),
        )
        .await?;

    assert_unknown_location(&result["structuredContent"]["value"]);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn call_tool_singleton_string(#[dimension(db)] ctx: &McpTestContext) -> anyhow::Result<()> {
    let result = ctx
        .successful_tool_call(
            "WeatherAgentSingleton-get_weather_report_for_city",
            json!({ "city": "Darwin" }),
        )
        .await?;

    assert_eq!(
        result["structuredContent"]["value"],
        json!("This is a weather report for Darwin.")
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn call_tool_singleton_component_model(
    #[dimension(db)] ctx: &McpTestContext,
) -> anyhow::Result<()> {
    let result = ctx
        .successful_tool_call(
            "WeatherAgentSingleton-get_lat_long_for_city",
            json!({ "city": "Darwin" }),
        )
        .await?;

    assert_unknown_location(&result["structuredContent"]["value"]);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn list_resources(#[dimension(db)] ctx: &McpTestContext) -> anyhow::Result<()> {
    let client = ctx.connect_mcp_client().await?;
    let resources = client.list_resources().await?;

    let resource_uris = sorted_names(&resources, "uri");

    assert_listed(
        &resource_uris,
        &[
            "golem://StaticResource/get_static_weather_report",
            "golem://StaticResource/get_static_weather_report_with_images",
            "golem://StaticResource/get_static_weather_report_text",
            "golem://StaticResource/get_static_now_fall_image",
        ],
        "static weather report resources",
    );
    assert_not_listed(
        &resource_uris,
        &["golem://WeatherAgent/stream_weather_report_for_city"],
        "streaming method resources",
    );

    assert!(
        !resource_uris
            .iter()
            .any(|u| u.starts_with("golem://DynamicResource")),
        "DynamicResource methods must be templates, not resources: {resource_uris:?}"
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn list_resource_templates(#[dimension(db)] ctx: &McpTestContext) -> anyhow::Result<()> {
    let client = ctx.connect_mcp_client().await?;
    let templates = client.list_resource_templates().await?;

    let template_uris = sorted_names(&templates, "uriTemplate");

    assert_listed(
        &template_uris,
        &[
            "golem://DynamicResource/get_weather_report/{name}",
            "golem://DynamicResource/get_weather_report_with_images/{name}",
            "golem://DynamicResource/get_weather_report_text/{name}",
            "golem://DynamicResource/get_snow_fall_image/{name}",
        ],
        "dynamic weather report templates",
    );
    assert_not_listed(
        &template_uris,
        &["golem://WeatherAgent/stream_weather_report_for_city/{name}"],
        "streaming method templates",
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn read_static_resource_string(#[dimension(db)] ctx: &McpTestContext) -> anyhow::Result<()> {
    let contents = ctx
        .resource_contents("golem://StaticResource/get_static_weather_report", 1)
        .await?;

    assert_json_text(
        &contents[0],
        json!("Sydney: Sunny, Darwin: Rainy, Hobart: Cloudy"),
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn read_static_resource_unstructured_text(
    #[dimension(db)] ctx: &McpTestContext,
) -> anyhow::Result<()> {
    let contents = ctx
        .resource_contents("golem://StaticResource/get_static_weather_report_text", 1)
        .await?;

    let text = contents[0]["text"].as_str().unwrap();
    assert!(
        text.contains("unstructured weather report")
            || text == "golem://StaticResource/get_static_weather_report_text",
        "Unexpected text content: {}",
        text
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn read_static_resource_binary(#[dimension(db)] ctx: &McpTestContext) -> anyhow::Result<()> {
    let contents = ctx
        .resource_contents("golem://StaticResource/get_static_now_fall_image", 1)
        .await?;

    assert_sample_png(&contents[0], "blob");

    Ok(())
}

#[test]
#[tracing::instrument]
async fn read_static_resource_multimodal(
    #[dimension(db)] ctx: &McpTestContext,
) -> anyhow::Result<()> {
    let contents = ctx
        .resource_contents(
            "golem://StaticResource/get_static_weather_report_with_images",
            2,
        )
        .await?;

    let text = contents[0]["text"].as_str().unwrap();
    assert!(
        text.contains("snow fall in Sydney")
            || text == "golem://StaticResource/get_static_weather_report_with_images",
        "Unexpected text: {}",
        text
    );

    assert_sample_png(&contents[1], "blob");

    Ok(())
}

#[test]
#[tracing::instrument]
async fn read_dynamic_resource_string(#[dimension(db)] ctx: &McpTestContext) -> anyhow::Result<()> {
    let contents = ctx
        .resource_contents("golem://DynamicResource/get_weather_report/test-city", 1)
        .await?;

    assert_json_text(
        &contents[0],
        json!("This is a dynamic weather report for test-city."),
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn read_dynamic_resource_binary(#[dimension(db)] ctx: &McpTestContext) -> anyhow::Result<()> {
    let contents = ctx
        .resource_contents("golem://DynamicResource/get_snow_fall_image/test-city", 1)
        .await?;

    assert_sample_png(&contents[0], "blob");

    Ok(())
}

#[test]
#[tracing::instrument]
async fn list_prompts(#[dimension(db)] ctx: &McpTestContext) -> anyhow::Result<()> {
    let client = ctx.connect_mcp_client().await?;
    let prompts = client.list_prompts().await?;

    let prompt_names = sorted_names(&prompts, "name");

    assert_listed(
        &prompt_names,
        &["WeatherAgent", "WeatherAgent-get_weather_report_for_city"],
        "WeatherAgent prompts",
    );
    assert_not_listed(
        &prompt_names,
        &["WeatherAgent-stream_weather_report_for_city"],
        "streaming method prompts",
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn get_prompt_agent_level(#[dimension(db)] ctx: &McpTestContext) -> anyhow::Result<()> {
    let text = ctx.user_prompt_text("WeatherAgent").await?;
    assert_eq!(
        text,
        "You are a weather agent. Help the user get weather information for cities."
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn get_prompt_method(#[dimension(db)] ctx: &McpTestContext) -> anyhow::Result<()> {
    let text = ctx
        .user_prompt_text("WeatherAgent-get_weather_report_for_city")
        .await?;
    let expected = "Get a weather report for a specific city\n\n\
                    Expected JSON input properties: name, city\n\n\
                    output hint: JSON";
    assert_eq!(
        text, expected,
        "Method prompt text mismatch.\nGot: {}\nExpected: {}",
        text, expected
    );

    Ok(())
}

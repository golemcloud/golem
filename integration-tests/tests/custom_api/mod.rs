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

mod agent_http_principal_ts;
mod agent_http_routes_rust;
mod agent_http_routes_ts;
mod durable_streams;
mod http_routes;
mod http_test_context;
mod live_files;
mod mcp;
mod oidc_pkce;
mod openapi_generation;
mod phantom_selection;
mod raw_http_router;
mod readonly_http;
mod sse_routes;
mod stream_requests;
mod tool_http_routes;

use golem_test_framework::config::EnvBasedTestDependencies;
use reqwest::header::{HeaderMap, VARY};
use std::fmt::Display;
use test_r::inherit_test_dep;

inherit_test_dep!(EnvBasedTestDependencies);
inherit_test_dep!(
    #[tagged_as("postgres")]
    EnvBasedTestDependencies
);
inherit_test_dep!(
    #[tagged_as("sqlite")]
    EnvBasedTestDependencies
);

/// A mount whose routes select an existing agent by its ID.
pub struct SelectorRoute {
    prefix: &'static str,
    binding: SelectorBinding,
}

/// Where a [`SelectorRoute`] takes the agent ID from.
pub enum SelectorBinding {
    /// The `instance` query parameter.
    Query,
    /// The path segment after the prefix.
    Path,
}

impl SelectorRoute {
    /// A mount at `/{prefix}` that takes the agent ID from the `instance` query parameter.
    pub fn query(prefix: &'static str) -> Self {
        Self {
            prefix,
            binding: SelectorBinding::Query,
        }
    }

    /// A mount at `/{prefix}` that takes the agent ID from the path segment after the prefix.
    pub fn path(prefix: &'static str) -> Self {
        Self {
            prefix,
            binding: SelectorBinding::Path,
        }
    }

    /// The path of the route `suffix` of the agent `id`.
    pub fn url(&self, id: impl Display, suffix: &str) -> String {
        let prefix = self.prefix;
        match self.binding {
            SelectorBinding::Query => format!("/{prefix}/{suffix}?instance={id}"),
            SelectorBinding::Path => format!("/{prefix}/{id}/{suffix}"),
        }
    }

    /// The path of the mount root of the agent `id`.
    pub fn root(&self, id: impl Display) -> String {
        let prefix = self.prefix;
        match self.binding {
            SelectorBinding::Query => format!("/{prefix}?instance={id}"),
            SelectorBinding::Path => format!("/{prefix}/{id}"),
        }
    }
}

fn assert_json_content_type(response: &reqwest::Response) {
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        content_type.starts_with("application/json"),
        "expected Content-Type: application/json, got: {content_type:?}"
    );
}

/// Checks the status and the JSON content type of `response`, then decodes its body.
async fn json_body(
    response: reqwest::Response,
    status: reqwest::StatusCode,
) -> anyhow::Result<serde_json::Value> {
    pretty_assertions::assert_eq!(response.status(), status);
    assert_json_content_type(&response);
    Ok(response.json().await?)
}

/// The request headers that carry a credential. A response whose content can depend on the caller
/// must vary on all of them.
pub const CREDENTIAL_HEADERS: [&str; 3] = ["Authorization", "Cookie", "Golem-Token"];

/// Asserts that the `Vary` headers of the response `what` name every [`CREDENTIAL_HEADERS`] entry.
///
/// Several `Vary` headers form one comma-separated list. Each credential must match a whole
/// entry of that list, case-insensitive, so an entry like `X-Authorization-Mode` does not
/// satisfy `Authorization`. A `Vary` value that is not UTF-8 panics.
pub fn assert_varies_on_credentials(headers: &HeaderMap, what: &str) {
    let values: Vec<&str> = headers
        .get_all(VARY)
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert!(!values.is_empty(), "{what}: missing Vary header");
    let tokens: Vec<&str> = values
        .iter()
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .collect();
    for credential in CREDENTIAL_HEADERS {
        assert!(
            tokens
                .iter()
                .any(|token| token.eq_ignore_ascii_case(credential)),
            "{what}: Vary does not name {credential}: {tokens:?}"
        );
    }
}

fn assert_no_invocation_receipt(response: &reqwest::Response) {
    for name in ["Golem-Invocation-Id", "Golem-Environment-Id"] {
        assert!(!response.headers().contains_key(name), "unexpected {name}");
    }
}

async fn assert_invocation_receipt(
    agent: &http_test_context::HttpTestContext,
    response: &reqwest::Response,
) -> anyhow::Result<golem_common::model::invocation_id::OwnedInvocationId> {
    use golem_client::api::InvocationClient;
    use golem_test_framework::config::TestDependencies;

    let id = response.headers()["Golem-Invocation-Id"].to_str()?;
    assert_eq!(
        response.headers()["Golem-Environment-Id"],
        agent.env_id.to_string()
    );
    let parsed = id.parse().map_err(anyhow::Error::msg)?;
    let client = agent
        .user
        .deps
        .worker_service()
        .invocation_http_client(&agent.user.token)
        .await;
    let receipt = client.get_invocation(&agent.env_id.0, id, None).await?;
    assert_eq!(receipt.summary.invocation_id, id);
    assert_eq!(receipt.summary.environment_id, agent.env_id.0);
    Ok(parsed)
}

async fn assert_query_bindings(agent: &http_test_context::HttpTestContext) -> anyhow::Result<()> {
    use pretty_assertions::assert_eq;
    use reqwest::{Method, StatusCode};
    use serde_json::{Value, json};

    let base = "/http-agents/query-agent";
    let collections = "values=7&values=2&labels%5B9%5D=true&labels%5B3%5D=false";
    let echo = json!(["values:7,2", "labels:3=false,9=true"]);
    let response = agent
        .client
        .get(
            agent
                .base_url
                .join(&format!("{base}/query/item-a?q=a+%2Fb&{collections}"))?,
        )
        .header("x-request-id", "trace-b")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await?,
        json!([
            "item-a",
            "a /b",
            "trace-b",
            "values:7,2",
            "labels:3=false,9=true"
        ])
    );

    let response = agent
        .client
        .post(
            agent
                .base_url
                .join(&format!("{base}/query-explicit?{collections}"))?,
        )
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.json::<Value>().await?, echo);

    for (query, expected) in [
        ("", json!(["values:none", "labels:none"])),
        ("?values=7&values=2", json!(["values:7,2", "labels:none"])),
        (
            "?labels[9]=true&labels[3]=false",
            json!(["values:none", "labels:3=false,9=true"]),
        ),
    ] {
        let response = agent
            .client
            .get(
                agent
                    .base_url
                    .join(&format!("{base}/query-optional{query}"))?,
            )
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.json::<Value>().await?, expected);
    }

    let body = json!({"values": [7, 2], "labels": [[9, true], [3, false]]});
    let response = agent
        .client
        .post(agent.base_url.join(&format!("{base}/query-body"))?)
        .json(&body)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.json::<Value>().await?, echo);

    for (method, path, query, input) in [
        (Method::GET, "query/item-a", "q=a&labels[3]=false", "values"),
        (Method::GET, "query/item-a", "q=a&values=7", "labels"),
        (
            Method::GET,
            "query/item-a",
            "q=a&q=b&values=7&labels[3]=false",
            "search",
        ),
        (
            Method::GET,
            "query/item-a",
            "q=a&values=-1&labels[3]=false",
            "values",
        ),
        (
            Method::GET,
            "query/item-a",
            "q=a&values=7&labels[1]=true&labels[01]=false",
            "labels",
        ),
        (
            Method::GET,
            "query/item-a",
            "q=a&values=7&labels[3]=true&labels[3]=false",
            "labels",
        ),
        (
            Method::GET,
            "query/item-a",
            "q=a&values=7&labels=true",
            "labels",
        ),
        (
            Method::GET,
            "query/item-a",
            "q=a&values=7&labels[]=true",
            "labels",
        ),
        (
            Method::GET,
            "query/item-a",
            "q=a&values=7&labels[3][4]=true",
            "labels",
        ),
        (
            Method::GET,
            "query/item-a",
            "q=a&values=7&labels[3]=true&search=b",
            "search",
        ),
        (Method::GET, "query-optional", "values=", "values"),
        (Method::POST, "query-explicit", "values=7", "labels"),
        (Method::POST, "query-body", "values=7", "values"),
    ] {
        let response = agent
            .client
            .request(
                method,
                agent.base_url.join(&format!("{base}/{path}?{query}"))?,
            )
            .header("x-request-id", "trace-b")
            .json(&body)
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}?{query}");
        let error = response.text().await?;
        assert!(error.contains(input), "expected {input} in {error}");
    }

    let response = agent
        .client
        .delete(
            agent
                .base_url
                .join(&format!("{base}/query-delete?value=23"))?,
        )
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.json::<Value>().await?, json!(23));
    for query in ["", "?value=23&value=24"] {
        let response = agent
            .client
            .delete(
                agent
                    .base_url
                    .join(&format!("{base}/query-delete{query}"))?,
            )
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    let file = agent
        .client
        .get(agent.base_url.join(&format!("{base}/query-file?v=3"))?)
        .send()
        .await?;
    assert_eq!(file.status(), StatusCode::OK);
    assert_eq!(file.text().await?, "query file");
    let typed = agent
        .client
        .get(agent.base_url.join(&format!("{base}/query-optional?v=3"))?)
        .send()
        .await?;
    assert_eq!(typed.status(), StatusCode::BAD_REQUEST);
    assert!(typed.text().await?.contains("v"));
    Ok(())
}

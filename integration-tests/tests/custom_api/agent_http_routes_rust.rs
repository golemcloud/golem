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

use super::http_routes;
use super::{assert_invocation_receipt, assert_json_content_type, assert_no_invocation_receipt};
use crate::custom_api::http_test_context::{HttpTestContext, per_database_test_context};
use axum::{Router, body::Bytes, extract::Query, routing::post};
use golem_test_framework::config::EnvBasedTestDependencies;
use golem_test_framework::local_http::LocalHttpServer;
use pretty_assertions::assert_eq;
use reqwest::{Client, StatusCode, Url, header};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use test_r::define_matrix_dimension;
use test_r::{inherit_test_dep, test};
use tokio::sync::Mutex;

inherit_test_dep!(EnvBasedTestDependencies);
inherit_test_dep!(
    #[tagged_as("postgres")]
    EnvBasedTestDependencies
);
inherit_test_dep!(
    #[tagged_as("sqlite")]
    EnvBasedTestDependencies
);

async fn build_test_context(deps: &EnvBasedTestDependencies) -> HttpTestContext {
    HttpTestContext::builder("golem_it_agent_sdk_rust_release", "golem-it:agent-sdk-rust")
        .agents(["HttpAgent", "CorsAgent", "WebhookAgent", "RichTypesAgent"])
        .build(deps)
        .await
        .unwrap()
}

per_database_test_context!(HttpTestContext, build_test_context);

define_matrix_dimension!(db: HttpTestContext -> "postgres", "sqlite");

#[test]
#[test_r::timeout("120s")]
async fn native_json_body_and_openapi(
    #[dimension(db)] ctx: &HttpTestContext,
) -> anyhow::Result<()> {
    let response = ctx
        .client
        .get(ctx.base_url.join("/openapi.json")?)
        .send()
        .await?;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let openapi: serde_json::Value = response.json().await?;
    let schema = &openapi["paths"]["/rich-types/{name}/json"]["post"]["requestBody"]["content"]["application/json"]
        ["schema"];
    assert_eq!(schema["properties"]["value"], json!({}), "{openapi}");
    for value in [
        json!({"b": [1, null, {"x": "y"}], "a": 1.5}),
        json!([false, 7]),
        json!("text"),
        json!(1.5),
        json!(true),
        json!(false),
        json!(null),
    ] {
        let response = ctx
            .client
            .post(ctx.base_url.join("/rich-types/json-http/json")?)
            .json(&json!({"value": value}))
            .send()
            .await?;
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(response.json::<serde_json::Value>().await?, value);
    }
    Ok(())
}

#[test]
#[test_r::timeout("120s")]
async fn query_binding_forms(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    super::assert_query_bindings(agent).await
}

#[test]
#[tracing::instrument]
async fn string_path_var(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    http_routes::string_path_var(agent).await
}

#[test]
#[tracing::instrument]
async fn multi_path_vars(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    http_routes::multi_path_vars(agent).await
}

#[test]
#[tracing::instrument]
async fn remaining_path_variable(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    http_routes::remaining_path_variable(agent).await
}

#[test]
#[tracing::instrument]
async fn remaining_path_missing(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    http_routes::remaining_path_missing(agent).await
}

#[test]
#[tracing::instrument]
async fn path_and_query(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .get("/http-agents/test-agent/path-and-query/item-123?limit=10")
        .send()
        .await?;

    let body = super::json_body(response, StatusCode::OK).await?;
    assert_eq!(
        body,
        json!({
            "id": "item-123",
            "limit": "10"
        })
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn path_and_header(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .get("/http-agents/test-agent/path-and-header/res-42")
        .header("x-request-id", "req-abc")
        .send()
        .await?;

    let body = super::json_body(response, StatusCode::OK).await?;
    assert_eq!(
        body,
        json!({
            "resource_id": "res-42",
            "request_id": "req-abc"
        })
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn json_body(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .post("/http-agents/test-agent/json-body/item-1")
        .json(&json!({
            "name": "test",
            "count": "42"
        }))
        .send()
        .await?;

    let body = super::json_body(response, StatusCode::OK).await?;
    assert_eq!(body, json!({ "ok": true }));

    Ok(())
}

#[test]
#[tracing::instrument]
async fn json_body_missing_field(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .post("/http-agents/test-agent/json-body/item-1")
        .json(&json!({
            "name": "test"
        }))
        .send()
        .await?;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_no_invocation_receipt(&response);
    Ok(())
}

#[test]
#[tracing::instrument]
async fn json_body_wrong_type(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    http_routes::json_body_wrong_type(agent).await
}

#[test]
#[tracing::instrument]
async fn unrestricted_unstructured_binary_inline(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let response = agent
        .post("/http-agents/test-agent/unrestricted-unstructured-binary/my-bucket")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(vec![1u8, 2, 3, 4, 5])
        .send()
        .await?;

    let body = super::json_body(response, StatusCode::OK).await?;
    assert_eq!(body, json!("5"));

    Ok(())
}

#[test]
#[tracing::instrument]
async fn unrestricted_unstructured_binary_missing_body(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let response = agent
        .post("/http-agents/test-agent/unrestricted-unstructured-binary/my-bucket")
        .send()
        .await?;

    let body = super::json_body(response, StatusCode::OK).await?;
    assert_eq!(body, json!("0"));

    Ok(())
}

#[test]
#[tracing::instrument]
async fn unrestricted_unstructured_binary_json_content_type(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let response = agent
        .post("/http-agents/test-agent/unrestricted-unstructured-binary/my-bucket")
        .json(&json!({ "oops": true }))
        .send()
        .await?;

    let body = super::json_body(response, StatusCode::OK).await?;
    assert_eq!(body, json!("13"));

    Ok(())
}

#[test]
#[tracing::instrument]
async fn restricted_unstructured_binary_inline(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let response = agent
        .post("/http-agents/test-agent/restricted-unstructured-binary/my-bucket")
        .header(header::CONTENT_TYPE, "image/gif")
        .body(vec![1u8, 2, 3, 4, 5])
        .send()
        .await?;

    let body = super::json_body(response, StatusCode::OK).await?;
    assert_eq!(body, json!("5"));

    Ok(())
}

#[test]
#[tracing::instrument]
async fn restricted_unstructured_binary_missing_body(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let response = agent
        .post("/http-agents/test-agent/restricted-unstructured-binary/my-bucket")
        .send()
        .await?;

    let body = super::json_body(response, StatusCode::OK).await?;
    assert_eq!(body, json!("0"));

    Ok(())
}

#[test]
#[tracing::instrument]
async fn restricted_unstructured_binary_unsupported_mime_type(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    http_routes::restricted_unstructured_binary_unsupported_mime_type(agent).await
}

#[test]
#[tracing::instrument]
async fn response_no_content(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .get("/http-agents/test-agent/resp/no-content")
        .send()
        .await?;

    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_invocation_receipt(agent, &response).await?;
    assert!(response.bytes().await?.is_empty());

    Ok(())
}

#[test]
#[tracing::instrument]
async fn response_json(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    http_routes::response_json(agent).await
}

#[test]
#[tracing::instrument]
async fn response_optional_found(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    http_routes::response_optional_found(agent).await
}

#[test]
#[tracing::instrument]
async fn response_optional_not_found(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let response = agent
        .get("/http-agents/test-agent/resp/optional/false")
        .send()
        .await?;

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_invocation_receipt(agent, &response).await?;
    assert!(response.bytes().await?.is_empty());

    Ok(())
}

#[test]
#[tracing::instrument]
async fn response_result_ok(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    http_routes::response_result_ok(agent).await
}

#[test]
#[tracing::instrument]
async fn response_result_err(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .get("/http-agents/test-agent/resp/result-json-json/false")
        .send()
        .await?;

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_invocation_receipt(agent, &response).await?;
    assert_json_content_type(&response);

    let body: serde_json::Value = response.json().await?;
    assert_eq!(body, json!({ "error": "boom" }));

    Ok(())
}

#[test]
#[tracing::instrument]
async fn response_result_void_err(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    http_routes::response_result_void_err(agent).await
}

#[test]
#[tracing::instrument]
async fn response_result_json_void(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    http_routes::response_result_json_void(agent).await
}

#[test]
#[tracing::instrument]
async fn response_binary(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    http_routes::response_binary(agent).await
}

async fn get_test_agent(agent: &HttpTestContext, path: &str) -> anyhow::Result<reqwest::Response> {
    Ok(agent
        .get(&format!("/http-agents/test-agent{path}"))
        .send()
        .await?)
}

async fn assert_raw_png(response: reqwest::Response, expected: &[u8]) -> anyhow::Result<()> {
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()?;
    assert_eq!(content_type, "image/png");
    assert_eq!(&response.bytes().await?[..], expected);
    Ok(())
}

#[test]
#[tracing::instrument]
async fn response_optional_binary_found(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let response = get_test_agent(agent, "/resp/optional-binary/true").await?;
    assert_raw_png(response, &[5, 6, 7]).await
}

#[test]
#[tracing::instrument]
async fn response_optional_binary_not_found(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let response = get_test_agent(agent, "/resp/optional-binary/false").await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(response.bytes().await?.is_empty());
    Ok(())
}

#[test]
#[tracing::instrument]
async fn response_guarded_binary_ready(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let response = get_test_agent(agent, "/resp/guarded-binary/ready").await?;
    assert_raw_png(response, &[8, 9]).await
}

#[test]
#[tracing::instrument]
async fn response_guarded_binary_missing(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let response = get_test_agent(agent, "/resp/guarded-binary/missing").await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(response.bytes().await?.is_empty());
    Ok(())
}

#[test]
#[tracing::instrument]
async fn response_guarded_text_ready(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let response = get_test_agent(agent, "/resp/guarded-text/ready").await?;
    assert_eq!(response.status(), StatusCode::OK);
    let content_language = response
        .headers()
        .get(header::CONTENT_LANGUAGE)
        .unwrap()
        .to_str()?;
    assert_eq!(content_language, "en");
    assert_eq!(response.text().await?, "hello");
    Ok(())
}

#[test]
#[tracing::instrument]
async fn response_guarded_text_missing(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let response = get_test_agent(agent, "/resp/guarded-text/missing").await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(response.headers().get(header::CONTENT_LANGUAGE).is_none());
    Ok(())
}

#[test]
#[tracing::instrument]
async fn response_guarded_binary_pending(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let response = get_test_agent(agent, "/resp/guarded-binary/pending").await?;
    let body = super::json_body(response, StatusCode::INTERNAL_SERVER_ERROR).await?;
    assert_eq!(body, json!({ "error": "pending" }));
    Ok(())
}

#[test]
#[tracing::instrument]
async fn negative_missing_path_var(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    http_routes::negative_missing_path_var(agent).await
}

#[test]
#[tracing::instrument]
async fn negative_extra_path_segment(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    http_routes::negative_extra_path_segment(agent).await
}

#[test]
#[tracing::instrument]
async fn negative_missing_query_param(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    http_routes::negative_missing_query_param(agent).await
}

#[test]
#[tracing::instrument]
async fn negative_invalid_query_param_type(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    http_routes::negative_invalid_query_param_type(agent).await
}

#[test]
#[tracing::instrument]
async fn negative_missing_header(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    http_routes::negative_missing_header(agent).await
}

#[test]
#[tracing::instrument]
async fn cors_preflight_wildcard(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    http_routes::cors_preflight_wildcard(agent).await
}

#[test]
#[tracing::instrument]
async fn cors_preflight_specific_origin(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    http_routes::cors_preflight_specific_origin(agent).await
}

#[test]
#[tracing::instrument]
async fn cors_get_with_origin_header(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    http_routes::cors_get_with_origin_header(agent).await
}

#[test]
#[tracing::instrument]
async fn cors_get_with_origin_header_invalid(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    http_routes::cors_get_with_origin_header_invalid(agent).await
}

#[test]
#[tracing::instrument]
async fn cors_get_wildcard_origin(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    http_routes::cors_get_wildcard_origin(agent).await
}

#[test]
#[tracing::instrument]
async fn webhook_callback(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    let host_header = agent.host_header.clone();
    let (agent_host, agent_port) = agent.base_url.authority().split_once(':').unwrap();
    let agent_host = agent_host.to_string();
    let agent_port = agent_port.parse::<u16>().unwrap();

    let received_webhook_request = Arc::new(Mutex::new(Vec::new()));
    let received_webhook_request_clone = received_webhook_request.clone();

    let route = Router::new().route(
        "/",
        post(move |body: Bytes| {
            let received_webhook_request_clone = received_webhook_request_clone.clone();
            async move {
                let body_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let webhook_url_str = body_json["webhookUrl"].as_str().unwrap();

                let mut lock = received_webhook_request_clone.lock().await;
                *lock = body.to_vec();

                let mut url: Url = webhook_url_str.parse().unwrap();
                url.set_host(Some(&agent_host)).unwrap();
                url.set_port(Some(agent_port)).unwrap();

                let client = Client::new();
                let payload = serde_json::to_vec(&"hello").unwrap();
                let callback = client
                    .post(url)
                    .header("Host", host_header.clone())
                    .body(payload.clone())
                    .send()
                    .await
                    .unwrap();
                assert_no_invocation_receipt(&callback);

                "ok"
            }
        }),
    );
    let server = LocalHttpServer::serve(route).await?;

    let test_server_url = server.url("/");
    agent
        .post("/webhook-agents/test-agent/set-test-server-url")
        .json(&json!({ "test_server_url": test_server_url }))
        .send()
        .await?
        .error_for_status()?;

    let response = agent
        .post("/webhook-agents/test-agent/test-webhook")
        .send()
        .await?;

    let body = super::json_body(response, StatusCode::OK).await?;
    assert_eq!(body, json!({ "payload_length": "5" }));

    drop(server);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn webhook_callback_accepts_query_only_test_server_url(
    agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let host_header = agent.host_header.clone();
    let (agent_host, agent_port) = agent.base_url.authority().split_once(':').unwrap();
    let agent_host = agent_host.to_string();
    let agent_port = agent_port.parse::<u16>().unwrap();

    let received_query = Arc::new(Mutex::new(None::<String>));
    let received_query_clone = received_query.clone();

    let route = Router::new().route(
        "/",
        post(
            move |Query(query): Query<HashMap<String, String>>, body: Bytes| {
                let received_query_clone = received_query_clone.clone();
                async move {
                    let body_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let webhook_url_str = body_json["webhookUrl"].as_str().unwrap();

                    let mut lock = received_query_clone.lock().await;
                    *lock = query.get("token").cloned();

                    let mut url: Url = webhook_url_str.parse().unwrap();
                    url.set_host(Some(&agent_host)).unwrap();
                    url.set_port(Some(agent_port)).unwrap();

                    let client = Client::new();
                    let payload = serde_json::to_vec(&"hello").unwrap();
                    client
                        .post(url)
                        .header("Host", host_header.clone())
                        .body(payload.clone())
                        .send()
                        .await
                        .unwrap();

                    "ok"
                }
            },
        ),
    );
    let server = LocalHttpServer::serve(route).await?;

    let test_server_url = format!("http://127.0.0.1:{}?token=query-only", server.port());
    agent
        .post("/webhook-agents/test-agent/set-test-server-url")
        .json(&json!({ "test_server_url": test_server_url }))
        .send()
        .await?
        .error_for_status()?;

    let response = agent
        .post("/webhook-agents/test-agent/test-webhook")
        .send()
        .await?;

    let body = super::json_body(response, StatusCode::OK).await?;
    assert_eq!(body, json!({ "payload_length": "5" }));
    assert_eq!(received_query.lock().await.as_deref(), Some("query-only"));

    drop(server);

    Ok(())
}

// PATCH method tests

#[test]
#[tracing::instrument]
async fn patch_resource_success(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    http_routes::patch_resource_success(agent).await
}

#[test]
#[tracing::instrument]
async fn patch_partial_success(#[dimension(db)] agent: &HttpTestContext) -> anyhow::Result<()> {
    http_routes::patch_partial_success(agent).await
}

#[test]
#[tracing::instrument]
async fn patch_resource_missing_body(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    http_routes::patch_resource_missing_body(agent).await
}

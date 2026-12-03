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

//! HTTP route scenarios that the Rust and the TypeScript SDK test agents must both pass.

use super::http_test_context::HttpTestContext;
use super::json_body;
use pretty_assertions::assert_eq;
use reqwest::{Method, StatusCode, header};
use serde_json::json;

pub async fn string_path_var(agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .get("/http-agents/test-agent/string-path-var/foo")
        .send()
        .await?;
    let body = json_body(response, StatusCode::OK).await?;
    assert_eq!(body, json!({ "value": "foo" }));
    Ok(())
}

pub async fn multi_path_vars(agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .get("/http-agents/test-agent/multi-path-vars/foo/bar")
        .send()
        .await?;
    let body = json_body(response, StatusCode::OK).await?;
    assert_eq!(body, json!({ "joined": "foo:bar" }));
    Ok(())
}

pub async fn remaining_path_variable(agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .get("/http-agents/test-agent/rest/a/b/c/d")
        .send()
        .await?;
    let body = json_body(response, StatusCode::OK).await?;
    assert_eq!(body, json!({ "tail": "a/b/c/d" }));
    Ok(())
}

pub async fn remaining_path_missing(agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent.get("/http-agents/test-agent/rest").send().await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    Ok(())
}

pub async fn json_body_wrong_type(agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .post("/http-agents/test-agent/json-body/item-1")
        .json(&json!({
            "name": "test",
            "count": "not-a-number"
        }))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    Ok(())
}

pub async fn restricted_unstructured_binary_unsupported_mime_type(
    agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let response = agent
        .post("/http-agents/test-agent/restricted-unstructured-binary/my-bucket")
        .json(&json!({ "oops": true }))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    Ok(())
}

pub async fn response_json(agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .get("/http-agents/test-agent/resp/json")
        .send()
        .await?;
    let body = json_body(response, StatusCode::OK).await?;
    assert_eq!(body, json!({ "value": "ok" }));
    Ok(())
}

pub async fn response_optional_found(agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .get("/http-agents/test-agent/resp/optional/true")
        .send()
        .await?;
    let body = json_body(response, StatusCode::OK).await?;
    assert_eq!(body, json!({ "value": "yes" }));
    Ok(())
}

pub async fn response_result_ok(agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .get("/http-agents/test-agent/resp/result-json-json/true")
        .send()
        .await?;
    let body = json_body(response, StatusCode::OK).await?;
    assert_eq!(body, json!({ "value": "ok" }));
    Ok(())
}

pub async fn response_result_void_err(agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .post("/http-agents/test-agent/resp/result-void-json")
        .send()
        .await?;
    let body = json_body(response, StatusCode::INTERNAL_SERVER_ERROR).await?;
    assert_eq!(body, json!({ "error": "fail" }));
    Ok(())
}

pub async fn response_result_json_void(agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .get("/http-agents/test-agent/resp/result-json-void")
        .send()
        .await?;
    let body = json_body(response, StatusCode::OK).await?;
    assert_eq!(body, json!({ "value": "ok" }));
    Ok(())
}

pub async fn response_binary(agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .get("/http-agents/test-agent/resp/binary")
        .send()
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()?;
    assert_eq!(content_type, "application/octet-stream");
    let body = response.bytes().await?;
    assert_eq!(&body[..], &[1, 2, 3, 4]);
    Ok(())
}

pub async fn negative_missing_path_var(agent: &HttpTestContext) -> anyhow::Result<()> {
    // second path variable missing
    let response = agent
        .get("/http-agents/test-agent/multi-path-vars/foo")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    Ok(())
}

pub async fn negative_extra_path_segment(agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .get("/http-agents/test-agent/string-path-var/foo/bar")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    Ok(())
}

pub async fn negative_missing_query_param(agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .get("/http-agents/test-agent/path-and-query/item-123")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    Ok(())
}

pub async fn negative_invalid_query_param_type(agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .get("/http-agents/test-agent/path-and-query/item-123?limit=not-a-number")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    Ok(())
}

pub async fn negative_missing_header(agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .get("/http-agents/test-agent/path-and-header/res-42")
        // no x-request-id header
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    Ok(())
}

pub async fn cors_preflight_wildcard(agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .request(Method::OPTIONS, "/cors-agents/test-agent/wildcard")
        .header("Origin", "https://any-origin.com")
        .header("Access-Control-Request-Method", "GET")
        .send()
        .await?;

    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let allow_origin = response
        .headers()
        .get("access-control-allow-origin")
        .unwrap()
        .to_str()?;
    assert_eq!(allow_origin, "https://any-origin.com");
    let vary = response.headers().get("vary").unwrap().to_str()?;
    assert_eq!(
        vary,
        "Origin, Access-Control-Request-Method, Access-Control-Request-Headers"
    );
    Ok(())
}

pub async fn cors_preflight_specific_origin(agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .request(
            Method::OPTIONS,
            "/cors-agents/test-agent/preflight-required",
        )
        .header("Origin", "https://app.example.com")
        .header("Access-Control-Request-Method", "POST")
        .send()
        .await?;

    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let allow_origin = response
        .headers()
        .get("access-control-allow-origin")
        .unwrap()
        .to_str()?;
    assert_eq!(allow_origin, "https://app.example.com");
    let allow_methods = response
        .headers()
        .get("access-control-allow-methods")
        .unwrap()
        .to_str()?;
    assert!(allow_methods.contains("POST"));
    let vary = response.headers().get("vary").unwrap().to_str()?;
    assert_eq!(
        vary,
        "Origin, Access-Control-Request-Method, Access-Control-Request-Headers"
    );
    Ok(())
}

pub async fn cors_get_with_origin_header(agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .get("/cors-agents/test-agent/inherited")
        .header("Origin", "https://mount.example.com")
        .send()
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    let allow_origin = response
        .headers()
        .get("access-control-allow-origin")
        .unwrap()
        .to_str()?;
    assert_eq!(allow_origin, "https://mount.example.com");
    let vary = response.headers().get("vary").unwrap().to_str()?;
    assert_eq!(vary, "Origin, Authorization, Cookie, Golem-Token");
    Ok(())
}

pub async fn cors_get_with_origin_header_invalid(agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .get("/cors-agents/test-agent/inherited")
        .header("Origin", "https://not-allowed.com")
        .send()
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .get("access-control-allow-origin")
            .is_none()
    );
    Ok(())
}

pub async fn cors_get_wildcard_origin(agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .get("/cors-agents/test-agent/wildcard")
        .header("Origin", "https://random-origin.com")
        .send()
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    let allow_origin = response
        .headers()
        .get("access-control-allow-origin")
        .unwrap()
        .to_str()?;
    assert_eq!(allow_origin, "https://random-origin.com");
    let vary = response.headers().get("vary").unwrap().to_str()?;
    assert_eq!(vary, "Origin, Authorization, Cookie, Golem-Token");
    Ok(())
}

pub async fn patch_resource_success(agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .request(Method::PATCH, "/http-agents/test-agent/resource/item-123")
        .json(&json!({
            "update": {
                "name": "Updated Item",
                "description": "Updated description",
                "enabled": true
            }
        }))
        .send()
        .await?;
    let body = json_body(response, StatusCode::OK).await?;
    assert_eq!(
        body,
        json!({
            "id": "item-123",
            "updated": true,
            "method": "PATCH"
        })
    );
    Ok(())
}

pub async fn patch_partial_success(agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .request(
            Method::PATCH,
            "/http-agents/test-agent/resource/item-456/partial",
        )
        .send()
        .await?;
    let body = json_body(response, StatusCode::OK).await?;
    assert_eq!(
        body,
        json!({
            "id": "item-456",
            "updated": true,
            "method": "PATCH"
        })
    );
    Ok(())
}

pub async fn patch_resource_missing_body(agent: &HttpTestContext) -> anyhow::Result<()> {
    let response = agent
        .request(Method::PATCH, "/http-agents/test-agent/resource/item-123")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    Ok(())
}

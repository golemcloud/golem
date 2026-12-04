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

use crate::custom_api::http_test_context::{HttpTestContext, per_database_test_context};
use bytes::Bytes;
use goldenfile::Mint;
use golem_client::api::RegistryServiceClient;
use golem_common::model::AgentId;
use golem_common::model::component::{AgentFilePermissions, CanonicalFilePath, ComponentDto};
use golem_common::model::environment::EnvironmentId;
use golem_test_framework::config::EnvBasedTestDependencies;
use golem_test_framework::dsl::{TestDsl, TestDslExtended, poll_until, within};
use golem_test_framework::model::IFSEntry;
use pretty_assertions::assert_eq;
use reqwest::StatusCode;
use reqwest::header::CONTENT_TYPE;
use serde_json::{Value, json};
use std::io::Write;
use std::time::Duration;
use test_r::define_matrix_dimension;
use test_r::{inherit_test_dep, test};

/// How long the provider of a newly deployed broken revision may take to fail.
const PROVIDER_DEADLINE: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Normalizes server URLs in OpenAPI spec strings by replacing dynamic domains with placeholders
fn normalize_server_servers_urls_in_openapi_spec(spec_str: &str, env: &EnvironmentId) -> String {
    let dynamic_domain = format!("{}.golem.cloud", env.0);
    spec_str.replace(&dynamic_domain, "<ENV_ID>.golem.cloud")
}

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
        .agents(["HttpAgent", "CorsAgent", "WebhookAgent"])
        .build(deps)
        .await
        .unwrap()
}

per_database_test_context!(HttpTestContext, build_test_context);

define_matrix_dimension!(db: HttpTestContext -> "postgres", "sqlite");

/// The body of a GET of `path`, after checking that the status is 200 and the `Content-Type`
/// starts with `content_type`.
async fn fetch_document(
    agent: &HttpTestContext,
    path: &str,
    content_type: &str,
) -> anyhow::Result<Bytes> {
    let response = agent.get(path).send().await?;
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    let actual = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    assert!(
        actual.is_some_and(|value| value.starts_with(content_type)),
        "{path}: expected Content-Type {content_type}, got {actual:?}"
    );
    Ok(response.bytes().await?)
}

/// Writes `text` with normalized server URLs as the goldenfile `name`. The goldenfile is
/// compared when the returned mint drops, so the caller keeps it until the end of the test.
fn write_golden(name: &str, text: &str, env_id: &EnvironmentId) -> anyhow::Result<Mint> {
    let mut mint = Mint::new("tests/goldenfiles");
    let mut goldenfile = mint.new_goldenfile(name)?;
    let normalized = normalize_server_servers_urls_in_openapi_spec(text, env_id);
    let _ = goldenfile.write(normalized.as_bytes())?;
    Ok(mint)
}

#[test]
#[tracing::instrument]
async fn test_open_api_yaml_generation(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let yaml = fetch_document(agent, "/openapi.yaml", "application/yaml").await?;
    let yaml_value: serde_yaml::Value = serde_yaml::from_slice(&yaml)?;
    let encoded_yaml = serde_yaml::to_string(&yaml_value)?;
    let _mint = write_golden("expected_openapi_yaml.yaml", &encoded_yaml, &agent.env_id)?;

    let json = fetch_document(agent, "/openapi.json", "application/json").await?;
    let json_value: Value = serde_json::from_slice(&json)?;
    let yaml_as_json = serde_json::to_value(&yaml_value)?;

    assert_eq!(json_value, yaml_as_json);
    let operation = &json_value["paths"]["/http-agents/{agent-name}/json-body/{id}"]["post"];
    let key = operation["parameters"]
        .as_array()
        .unwrap()
        .iter()
        .find(|parameter| parameter["name"] == "Idempotency-Key")
        .unwrap();
    assert_eq!(key["in"], "header");
    assert_eq!(key["required"], false);
    assert_eq!(key["schema"]["type"], "string");
    for response in operation["responses"].as_object().unwrap().values() {
        for name in ["Golem-Invocation-Id", "Golem-Environment-Id"] {
            assert_eq!(response["headers"][name]["schema"]["type"], "string");
        }
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn test_open_api_custom_prefix_json_generation(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let agent =
        HttpTestContext::builder("golem_it_agent_sdk_rust_release", "golem-it:agent-sdk-rust")
            .agents(["HttpAgent", "CorsAgent", "WebhookAgent"])
            .openapi_endpoint("/docs")
            .build(deps)
            .await?;

    let json = fetch_document(&agent, "/docs/openapi.json", "application/json").await?;
    let json_value: Value = serde_json::from_slice(&json)?;
    let encoded_json = serde_json::to_string_pretty(&json_value)?;
    let _mint = write_golden("expected_openapi_json.json", &encoded_json, &agent.env_id)?;

    let yaml = fetch_document(&agent, "/docs/openapi.yaml", "application/yaml").await?;
    let yaml_value: serde_yaml::Value = serde_yaml::from_slice(&yaml)?;
    let yaml_as_json = serde_json::to_value(&yaml_value)?;

    assert_eq!(json_value, yaml_as_json);

    let root_yaml_response = agent.get("/openapi.yaml").send().await?;
    let root_json_response = agent.get("/openapi.json").send().await?;

    assert_eq!(root_yaml_response.status(), StatusCode::NOT_FOUND);
    assert_eq!(root_json_response.status(), StatusCode::NOT_FOUND);

    Ok(())
}

/// The case `id` of the HTTP handler corpus.
fn corpus_case<'a>(corpus: &'a Value, id: &str) -> &'a Value {
    corpus["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == id)
        .unwrap()
}

/// Uploads new revisions of `component` until it reaches `revision`, and returns the last one.
async fn advance_to_revision(
    context: &HttpTestContext,
    component: &str,
    revision: u64,
) -> anyhow::Result<ComponentDto> {
    let mut current = context
        .user
        .get_latest_component_revision(&context.component_id)
        .await?;
    while current.revision.get() < revision {
        // Distinct provision configuration makes each upload a deployable change.
        current = context
            .user
            .update_component_with_env(
                &context.component_id,
                "StaticHttpRouter",
                component,
                &[(
                    "TEST_OPENAPI_REVISION".into(),
                    current.revision.next()?.to_string(),
                )],
            )
            .await?;
    }
    Ok(current)
}

#[test]
#[test_r::timeout("180s")]
async fn openapi_provider_context_cache_and_failure_corpus(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../golem-service-base/tests/fixtures/http-handlers/corpus.json"
    ))?;
    let fixed = corpus_case(&corpus, "cache-fixed-provider-context");
    let isolated = corpus_case(&corpus, "cache-provider-failure-isolated");
    let component = "golem_it_agent_rpc_rust_release";
    let context = HttpTestContext::builder(component, "golem-it:agent-rpc-rust")
        .agents(["StaticHttpRouter"])
        .openapi_endpoint("")
        .files(
            "StaticHttpRouter",
            vec![IFSEntry {
                source_path: "initial-file-system/files/foo.txt".into(),
                target_path: CanonicalFilePath::from_abs_str("/assets/asset.txt")
                    .map_err(anyhow::Error::msg)?,
                permissions: AgentFilePermissions::ReadOnly,
            }],
        )
        .build(deps)
        .await?;
    let selected = fixed["input"]["component_revision"].as_u64().unwrap();
    let current = advance_to_revision(&context, component, selected).await?;
    assert_eq!(current.revision.get(), selected);
    context.user.deploy_environment(context.env_id).await?;
    let latest = context
        .user
        .update_component_with_env(
            &context.component_id,
            "StaticHttpRouter",
            component,
            &[("TEST_OPENAPI_INVALID".into(), "true".into())],
        )
        .await?;
    assert_eq!(
        json!(latest.revision),
        fixed["input"]["latest_component_revision"]
    );

    check_cached_provider_context(&context, fixed).await?;
    check_failure_isolation(&context, isolated).await?;
    Ok(())
}

async fn check_cached_provider_context(
    context: &HttpTestContext,
    fixed: &Value,
) -> anyhow::Result<()> {
    // The uploaded revision deliberately has a broken provider. The provider
    // must still run on the deployed revision.
    for path in ["/raw/empty", "/raw/favicon"] {
        let response = context.get(path).send().await?;
        assert_eq!(response.status(), StatusCode::OK);
    }
    let json_response = context
        .get("/openapi.json")
        .header("x-end-user", "alice")
        .header("cookie", "untrusted=alice")
        .send()
        .await?;
    let status = json_response.status();
    let body = json_response.text().await?;
    assert_eq!(status, StatusCode::OK, "{}: {body}", fixed["id"]);
    let json: Value = serde_json::from_str(&body)?;
    assert_eq!(
        json["x-provider-revision"],
        fixed["expect"]["component_revision"]
    );
    let provider_agent_id = AgentId(json["x-provider-agent"].as_str().unwrap().parse()?);
    let registry = context.user.registry_service_client().await;
    let deployment = registry
        .get_environment(&context.env_id.0, None)
        .await?
        .current_deployment
        .expect("the provider's environment is deployed");
    let provider_type = registry
        .get_deployment_agent_type(
            &context.env_id.0,
            deployment.deployment_revision.into(),
            "StaticHttpRouter",
        )
        .await?;
    assert_eq!(provider_agent_id.type_tag(), provider_type.type_id.get());
    assert_eq!(
        json["paths"]["/raw/echo/"]["post"]["operationId"],
        "rawEcho"
    );
    assert!(json["paths"]["/raw"]["get"].is_object());
    let yaml_response = context
        .get("/openapi.yaml")
        .header("x-end-user", "bob")
        .header("cookie", "untrusted=bob")
        .send()
        .await?;
    assert_eq!(yaml_response.status(), StatusCode::OK);
    let yaml: Value = serde_yaml::from_slice(&yaml_response.bytes().await?)?;
    assert_eq!(
        json, yaml,
        "{}: cached provider identity must be shared",
        fixed["id"]
    );
    Ok(())
}

async fn check_failure_isolation(
    context: &HttpTestContext,
    isolated: &Value,
) -> anyhow::Result<()> {
    context.user.deploy_environment(context.env_id).await?;
    let response = within(
        PROVIDER_DEADLINE,
        "the broken provider to fail",
        poll_until(
            PROVIDER_DEADLINE,
            POLL_INTERVAL,
            "a BAD_GATEWAY OpenAPI response",
            || async move {
                let response = context.get("/openapi.json").send().await?;
                if response.status() == StatusCode::BAD_GATEWAY {
                    return Ok(Ok(response));
                }
                anyhow::ensure!(
                    response.status().is_success()
                        || response.status() == StatusCode::GATEWAY_TIMEOUT,
                    "unexpected OpenAPI status: {}",
                    response.status()
                );
                Ok(Err(format!("OpenAPI status {}", response.status())))
            },
        ),
    )
    .await??;
    let mut statuses = vec![response.status().as_u16()];
    let error = response.text().await?;
    assert!(error.contains("provider-json"));
    assert!(!error.contains("invalid-provider-document"));
    for path in ["/raw/empty", "/raw/favicon"] {
        statuses.push(context.get(path).send().await?.status().as_u16());
    }
    assert_eq!(
        json!(statuses),
        isolated["expect"]["statuses"],
        "{}",
        isolated["id"]
    );
    Ok(())
}

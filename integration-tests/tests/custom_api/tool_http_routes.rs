use super::http_test_context::{HttpTestContext, per_database_test_context};
use super::{assert_json_content_type, assert_no_invocation_receipt};
use golem_api_grpc::proto::golem::registry::v1::{
    ResolveToolTypeIdRequest, registry_service_client::RegistryServiceClient as RegistryGrpcClient,
    resolve_tool_type_id_response,
};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    GetWorkersMetadataRequest, get_workers_metadata_response,
    worker_executor_client::WorkerExecutorClient,
};
use golem_client::api::RegistryServiceClient;
use golem_common::model::http_api_deployment::HttpApiDeploymentToolOptions;
use golem_common::model::security_scheme::{
    AuthorizationCodePkceConfig, Provider, SecuritySchemeCreation, SecuritySchemeLogin,
    SecuritySchemeName,
};
use golem_common::model::tool::ToolName;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::oidc::OidcFixture;
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use test_r::{define_matrix_dimension, inherit_test_dep, test, timeout};

inherit_test_dep!(EnvBasedTestDependencies);
inherit_test_dep!(
    #[tagged_as("postgres")]
    EnvBasedTestDependencies
);
inherit_test_dep!(
    #[tagged_as("sqlite")]
    EnvBasedTestDependencies
);

async fn build_context(deps: &EnvBasedTestDependencies) -> HttpTestContext {
    HttpTestContext::builder(
        "golem_it_tool_http_routes_release",
        "golem-it:tool-http-routes",
    )
    .tools(BTreeMap::from([(
        ToolName::try_from("ledger").unwrap(),
        Default::default(),
    )]))
    .build(deps)
    .await
    .unwrap()
}

per_database_test_context!(HttpTestContext, build_context);
define_matrix_dimension!(db: HttpTestContext -> "postgres", "sqlite");

async fn tool_invocation_count(ctx: &HttpTestContext) -> anyhow::Result<usize> {
    let registry = ctx.user.deps.registry_service();
    let mut registry = RegistryGrpcClient::connect(format!(
        "http://{}:{}",
        registry.grpc_host(),
        registry.grpc_port()
    ))
    .await?;
    let response = registry
        .resolve_tool_type_id(ResolveToolTypeIdRequest {
            environment_id: Some(ctx.env_id.into()),
            tool_name: "ledger".into(),
        })
        .await?
        .into_inner();
    let Some(resolve_tool_type_id_response::Result::Success(response)) = response.result else {
        anyhow::bail!("failed to resolve ledger type: {response:?}");
    };
    let type_id = response.type_id.expect("deployed ledger has a type ID");
    let executor = ctx.user.deps.worker_executor_cluster().to_vec()[0].clone();
    let mut executor = WorkerExecutorClient::connect(format!(
        "http://{}:{}",
        executor.grpc_host(),
        executor.grpc_port()
    ))
    .await?;
    let mut cursor = None;
    let mut count = 0;
    loop {
        let response = executor
            .get_workers_metadata(GetWorkersMetadataRequest {
                type_id,
                environment_id: Some(ctx.env_id.into()),
                count: 10,
                cursor,
                ..Default::default()
            })
            .await?
            .into_inner();
        let Some(get_workers_metadata_response::Result::Success(response)) = response.result else {
            anyhow::bail!("failed to list ledger invocations: {response:?}");
        };
        count += response.workers.len();
        cursor = response.cursor;
        if cursor.is_none() {
            return Ok(count);
        }
    }
}

#[test]
#[timeout("120s")]
async fn tool_http_body_result_and_fresh_invocations(
    #[dimension(db)] ctx: &HttpTestContext,
) -> anyhow::Result<()> {
    let ctx = build_context(&ctx.user.deps).await;
    assert_eq!(tool_invocation_count(&ctx).await?, 0);
    for (index, (name, amount)) in [("first", 17), ("second", 23), ("first", 17)]
        .into_iter()
        .enumerate()
    {
        let response = ctx
            .post("/ledger/post")
            .header("Idempotency-Key", "not-supported-by-tool-http-yet")
            .json(&json!({"original-name": name, "amount": amount}))
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_json_content_type(&response);
        assert_no_invocation_receipt(&response);
        assert_eq!(response.headers()["x-ledger"], "posted");
        assert!(!response.headers().contains_key("cache-control"));
        assert_eq!(
            response.json::<Value>().await?,
            json!(format!("{name}:{amount}:1"))
        );
        assert_eq!(tool_invocation_count(&ctx).await?, index + 1);
    }
    let response = ctx
        .post("/ledger/close")
        .json(&json!({"reason": "done"}))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.json::<Value>().await?, json!("done"));
    for path in ["/ledger/unmatched", "/ledger/post/"] {
        let response = ctx.post(path).json(&json!({})).send().await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    assert_eq!(
        ctx.get("/ledger/post").send().await?.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(tool_invocation_count(&ctx).await?, 4);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn tool_http_zero_input_routes_accept_bodyless_requests(
    #[dimension(db)] ctx: &HttpTestContext,
) -> anyhow::Result<()> {
    let ctx = build_context(&ctx.user.deps).await;
    assert_eq!(tool_invocation_count(&ctx).await?, 0);
    let response = ctx.get("/ledger/health").send().await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_json_content_type(&response);
    assert_eq!(response.json::<Value>().await?, json!("healthy"));
    let response = ctx.head("/ledger/health").send().await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_json_content_type(&response);
    assert!(response.bytes().await?.is_empty());
    assert_eq!(tool_invocation_count(&ctx).await?, 2);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn tool_http_rejects_bad_inputs_and_maps_tool_failures(
    #[dimension(db)] ctx: &HttpTestContext,
) -> anyhow::Result<()> {
    for body in [
        json!({"original-name": "missing amount"}),
        json!({"original-name": "bad", "amount": "not a number"}),
        json!({"original_name": "MCP spelling is not an HTTP input", "amount": 17}),
        json!([]),
    ] {
        assert_eq!(
            ctx.post("/ledger/post").json(&body).send().await?.status(),
            StatusCode::BAD_REQUEST
        );
    }
    for reason in ["reject", "trap"] {
        assert_eq!(
            ctx.post("/ledger/close")
                .json(&json!({"reason": reason}))
                .send()
                .await?
                .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }
    let spec = ctx
        .get("/openapi.json")
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert!(spec["paths"].get("/ledger/post").is_none());
    Ok(())
}

#[test]
#[timeout("120s")]
async fn tool_http_authenticates_before_reading_inputs(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let fixture = OidcFixture::start().await?;
    let issuer = fixture.issuer.to_string();
    let scheme_name = SecuritySchemeName("tool-login".into());
    let ctx = HttpTestContext::builder(
        "golem_it_tool_http_routes_release",
        "golem-it:tool-http-routes",
    )
    .tools(BTreeMap::from([(
        ToolName::try_from("ledger").unwrap(),
        HttpApiDeploymentToolOptions {
            security_scheme: Some(scheme_name.clone()),
            ..Default::default()
        },
    )]))
    .before_component(move |user, env_id, domain| async move {
        let client = user.deps.registry_service().client(&user.token).await;
        client
            .create_security_scheme(
                &env_id.0,
                &SecuritySchemeCreation {
                    name: scheme_name,
                    provider_type: Provider::custom("fixture".into(), issuer)
                        .map_err(anyhow::Error::msg)?,
                    client_id: "fixture-client".into(),
                    client_secret: "fixture-secret".into(),
                    redirect_url: format!("https://{}/oidc/callback", domain.0),
                    scopes: vec![],
                    login: SecuritySchemeLogin::AuthorizationCodePkce(
                        AuthorizationCodePkceConfig {
                            redirect_uris: vec!["https://frontend.example/callback".into()],
                            origins: vec!["https://frontend.example".into()],
                        },
                    ),
                },
            )
            .await?;
        Ok(())
    })
    .build(deps)
    .await?;
    assert_eq!(tool_invocation_count(&ctx).await?, 0);
    for path in ["/ledger/post", "/ledger/close"] {
        // This body cannot be parsed or admitted to either command.
        let response = ctx.post(path).body("invalid JSON").send().await?;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_no_invocation_receipt(&response);
    }
    for (path, input) in [
        (
            "/ledger/post",
            json!({"original-name": "denied", "amount": 37}),
        ),
        ("/ledger/close", json!({"reason": "done"})),
    ] {
        assert_eq!(
            ctx.post(path).json(&input).send().await?.status(),
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        tool_invocation_count(&ctx).await?,
        0,
        "denied requests must not create standalone invocation owners"
    );
    Ok(())
}

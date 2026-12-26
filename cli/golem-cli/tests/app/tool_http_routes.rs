use crate::app::{TestContext, cmd, flag};
use golem_cli::{fs, versions};
use indoc::formatdoc;
use serde_json::{Value, json};
use test_r::{test, timeout};

#[test]
#[timeout("15 minutes")]
async fn tool_http_routes_deploy_from_manifest() {
    let mut ctx = TestContext::new();
    ctx.start_server().await;
    assert!(
        ctx.cli([flag::YES, cmd::NEW, "tool-http", flag::TEMPLATE, "rust"])
            .await
            .success_or_dump()
    );
    ctx.cd("tool-http");
    fs::write_str(
        ctx.cwd_path_join("src/counter_agent.rs"),
        include_str!("../../../../test-components/tool-http-routes/src/lib.rs"),
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("golem.yaml"), formatdoc! {r#"
        manifestVersion: {version}
        app: tool-http
        tools:
          bash:
            release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: "{bash_version}" }}
            filesystemAccess: allowed
          ledger:
            component: tool-http:rust-main
        environments:
          local:
            server: local
            componentPresets: debug
        components:
          tool-http:rust-main:
            dir: "."
            templates: rust
        httpApi:
          deployments:
            local:
              - domain: localhost:9006
                scheme: http
                tools:
                  ledger:
                    include: [post, close]
                    routes:
                      post: {{}}
    "#, version = versions::sdk::MANIFEST, bash_version = golem_common::model::tool::BUILTIN_BASH_TOOL_VERSION}).unwrap();
    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());
    let client = reqwest::Client::new();
    let base = format!("http://localhost:{}", ctx.custom_request_port());
    let response = client
        .post(format!("{base}/ledger/post"))
        .json(&json!({"original-name": "cli", "amount": 31}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.json::<Value>().await.unwrap(), json!("cli:31:1"));
    let response = client
        .post(format!("{base}/ledger/close"))
        .json(&json!({"reason": "done"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.json::<Value>().await.unwrap(), json!("done"));
}

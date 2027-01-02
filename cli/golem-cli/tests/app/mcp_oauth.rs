use crate::app::{Output, TestContext, cmd, flag};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use golem_cli::{fs, versions};
use golem_common::model::invocation_session_public::PublicTypedValue;
use golem_common::schema::{TypedSchemaValue, render::to_json_value};
use indoc::{formatdoc, indoc};
use poem::listener::{Acceptor, Listener, RustlsCertificate, RustlsConfig};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use test_r::{test, timeout};
use url::Url;

#[derive(Default)]
struct Calls {
    paths: Vec<String>,
    mcp_authorizations: Vec<Option<String>>,
    token_forms: Vec<HashMap<String, String>>,
    token_authorizations: Vec<Option<String>>,
    tool_calls: usize,
    code_grants: usize,
    reject_initial_token: bool,
    expire_during_discovery: bool,
    discovery_exchanges: Vec<(usize, usize)>,
    rejected_calls: Vec<(Value, usize)>,
}

fn authorization_query(output: &Output) -> HashMap<String, String> {
    let url = output
        .stdout()
        .flat_map(|line| line.split_whitespace())
        .find(|part| part.starts_with("https://127.0.0.1:") && part.contains("/authorize?"))
        .unwrap();
    Url::parse(url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

#[test]
#[timeout("15 minutes")]
async fn rust_mcp_oauth_consent_invokes_over_tls_and_replays_offline() {
    let tls = || {
        RustlsConfig::new().fallback(
            RustlsCertificate::new()
                .cert(include_bytes!(
                    "../../../../golem-registry-service/src/services/mcp_import/tls/server-cert.pem"
                ))
                .key(include_bytes!(
                    "../../../../golem-registry-service/src/services/mcp_import/tls/server-key.pem"
                )),
        )
    };
    let acceptor = poem::listener::TcpListener::bind("127.0.0.1:0")
        .rustls(tls())
        .into_acceptor()
        .await
        .unwrap();
    let port = acceptor.local_addr()[0].as_socket_addr().unwrap().port();
    let origin = format!("https://127.0.0.1:{port}");
    let provider_acceptor = poem::listener::TcpListener::bind("127.0.0.1:0")
        .rustls(tls())
        .into_acceptor()
        .await
        .unwrap();
    let provider_port = provider_acceptor.local_addr()[0]
        .as_socket_addr()
        .unwrap()
        .port();
    assert_ne!(port, provider_port);
    let provider_origin = format!("https://127.0.0.1:{provider_port}");
    let calls = Arc::new(Mutex::new(Calls::default()));
    let handler = poem::endpoint::make({
        let calls = calls.clone();
        let origin = origin.clone();
        let provider_origin = provider_origin.clone();
        move |mut request: poem::Request| {
            let calls = calls.clone();
            let origin = origin.clone();
            let provider_origin = provider_origin.clone();
            async move {
                let path = request.uri().path().to_string();
                calls.lock().unwrap().paths.push(path.clone());
                match path.as_str() {
                    "/.well-known/oauth-protected-resource/mcp" => poem::Response::builder()
                        .header("content-type", "application/json")
                        .body(json!({"resource":format!("{origin}/mcp"),"authorization_servers":[provider_origin]}).to_string()),
                    "/.well-known/oauth-authorization-server" => poem::Response::builder()
                        .header("content-type", "application/json")
                        .body(json!({"issuer":provider_origin,"authorization_endpoint":format!("{provider_origin}/authorize"),"token_endpoint":format!("{provider_origin}/token"),"response_types_supported":["code"],"code_challenge_methods_supported":["S256"],"authorization_response_iss_parameter_supported":true}).to_string()),
                    "/token" => {
                        let authorization = request.headers().get("authorization").and_then(|v| v.to_str().ok()).map(str::to_owned);
                        let body = request.take_body().into_bytes().await.unwrap();
                        let form: HashMap<String, String> = url::form_urlencoded::parse(&body).into_owned().collect();
                        let mut calls = calls.lock().unwrap();
                        let token = match form.get("grant_type").map(String::as_str) {
                            Some("authorization_code") => {
                                calls.code_grants += 1;
                                if calls.code_grants == 1 || form.get("code").is_some_and(|code| code.starts_with("standalone-")) { "consented-token" } else { "reconsented-token" }
                            }
                            Some("refresh_token") => "rotated-token",
                            _ => return poem::Response::builder().status(poem::http::StatusCode::BAD_REQUEST).body(""),
                        };
                        calls.token_authorizations.push(authorization);
                        calls.token_forms.push(form);
                        let expires_in = if calls.expire_during_discovery { 5 } else { 3600 };
                        poem::Response::builder().header("content-type", "application/json").body(
                            json!({"access_token":token,"refresh_token":"refresh-token","token_type":"Bearer","expires_in":expires_in}).to_string(),
                        )
                    }
                    "/mcp" => {
                        let authorization = request.headers().get("authorization").and_then(|v| v.to_str().ok()).map(str::to_owned);
                        let body: Value = request.take_body().into_json().await.unwrap();
                        let expire = calls.lock().unwrap().expire_during_discovery && body["method"] == "tools/list";
                        if expire {
                            // The administrative discovery receives a valid token; only the
                            // later runtime credential acquisition needs to refresh it.
                            tokio::time::sleep(std::time::Duration::from_secs(6)).await;
                        }
                        let mut calls = calls.lock().unwrap();
                        calls.mcp_authorizations.push(authorization.clone());
                        if authorization.as_deref() == Some("Bearer consented-token") && calls.reject_initial_token && body["method"] == "tools/call" {
                            let token_requests = calls.token_forms.len();
                            calls.rejected_calls.push((body, token_requests));
                            return poem::Response::builder().status(poem::http::StatusCode::UNAUTHORIZED).body("");
                        }
                        if !matches!(authorization.as_deref(), Some("Bearer consented-token" | "Bearer rotated-token" | "Bearer reconsented-token")) {
                            return poem::Response::builder()
                                .status(poem::http::StatusCode::UNAUTHORIZED)
                                .header("www-authenticate", format!("Bearer resource_metadata=\"{origin}/.well-known/oauth-protected-resource/mcp\""))
                                .body("");
                        }
                        let result = if body["method"] == "tools/list" {
                            let exchanges = calls.token_forms.len();
                            let provider_requests = calls.paths.iter().filter(|path| matches!(path.as_str(), "/token" | "/.well-known/oauth-authorization-server")).count();
                            calls.discovery_exchanges.push((exchanges, provider_requests));
                            json!({"tools":[{"name":"lookup","inputSchema":{"type":"object","properties":{"query":{"type":"string"}},"required":["query"],"additionalProperties":false},"outputSchema":{"type":"object","properties":{"answer":{"type":"string"},"score":{"type":"integer"}},"required":["answer","score"],"additionalProperties":false}}]})
                        } else {
                            if body["method"] != "tools/call" || body["params"]["name"] != "lookup" || body["params"]["arguments"]["query"] != "asymmetric" {
                                return poem::Response::builder().status(poem::http::StatusCode::BAD_REQUEST).body("");
                            }
                            calls.tool_calls += 1;
                            let score = match authorization.as_deref() {
                                Some("Bearer rotated-token") => 31,
                                Some("Bearer reconsented-token") => 37,
                                _ => 29,
                            };
                            json!({"structuredContent":{"answer":"oauth-answer","score":score},"content":[{"type":"text","text":"oauth-stdout"}]})
                        };
                        poem::Response::builder().header("content-type", "application/json").body(json!({"jsonrpc":"2.0","id":body["id"],"result":result}).to_string())
                    }
                    _ => poem::Response::builder().status(poem::http::StatusCode::NOT_FOUND).body(""),
                }
            }
        }
    });
    let handler = Arc::new(handler);
    let resource_handler = handler.clone();
    let resource = tokio::spawn(async move {
        poem::Server::new_with_acceptor(acceptor)
            .run(poem::Route::new().at("/mcp", resource_handler.clone()).at(
                "/.well-known/oauth-protected-resource/mcp",
                resource_handler,
            ))
            .await
            .unwrap();
    });
    let provider = tokio::spawn(async move {
        poem::Server::new_with_acceptor(provider_acceptor)
            .run(
                poem::Route::new()
                    .at("/token", handler.clone())
                    .at("/.well-known/oauth-authorization-server", handler),
            )
            .await
            .unwrap();
    });

    let trust = tempfile::NamedTempFile::new().unwrap();
    let system_ca_path = std::env::var_os("SSL_CERT_FILE").unwrap_or_else(|| {
        [
            "/etc/ssl/certs/ca-certificates.crt",
            "/etc/pki/tls/certs/ca-bundle.crt",
        ]
        .into_iter()
        .find(|path| std::path::Path::new(path).is_file())
        .expect("a system CA bundle or SSL_CERT_FILE is required")
        .into()
    });
    let system_ca = std::fs::read(system_ca_path).unwrap();
    let fixture_ca =
        include_bytes!("../../../../golem-registry-service/src/services/mcp_import/tls/ca.pem");
    std::fs::write(trust.path(), [system_ca.as_slice(), fixture_ca].concat()).unwrap();

    let mut ctx = TestContext::new();
    ctx.add_env_var("SSL_CERT_FILE", trust.path().to_str().unwrap());
    ctx.start_server().await;
    let created = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            "oauth-client",
            flag::TEMPLATE,
            "rust",
            flag::COMPONENT_NAME,
            "oauth-client:consumer",
        ])
        .await;
    assert!(created.success_or_dump());
    ctx.cd("oauth-client");
    let scheme = ctx
        .cli([
            "api",
            "security-scheme",
            "create",
            "test-oauth",
            "--provider-type",
            "custom",
            "--custom-provider-name",
            "Test OAuth",
            "--custom-issuer-url",
            &provider_origin,
            "--client-id",
            "client",
            "--client-secret",
            "secret",
            "--scope",
            "tools",
            "--redirect-url",
            "https://callback.example/complete",
        ])
        .await;
    assert!(scheme.success_or_dump());
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
        manifestVersion: {version}
        app: oauth-client
        environments:
          local:
            server: local
            componentPresets: debug
            tools:
              defaults: []
        components:
          oauth-client:consumer:
            dir: .
            templates: rust
            dependencies:
              tools: [oauth-lookup]
        mcp:
          imports:
            local:
              - name: oauth
                url: {origin}/mcp
                securityScheme: test-oauth
                prefix: oauth
        bridge:
          rust:
            internal:
              tools: [oauth-lookup]
    "#, version = versions::sdk::MANIFEST},
    )
    .unwrap();
    let authorized = ctx
        .cli(["api", "mcp-import", "authorize", "oauth", "--manifest"])
        .await;
    assert!(authorized.success_or_dump());
    assert!(authorized.stdout_contains("Authorization URL"));
    assert!(authorized.stdout_contains("mcp-import complete oauth --manifest"));
    let query = authorization_query(&authorized);
    assert_eq!(query["response_type"], "code");
    assert_eq!(query["client_id"], "client");
    assert_eq!(query["redirect_uri"], "https://callback.example/complete");
    assert_eq!(query["scope"], "tools");
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(query["resource"], format!("{origin}/mcp"));
    let state = &query["state"];
    assert!(!state.is_empty());
    let callback = format!(
        "https://callback.example/complete?code=accepted&state={state}&iss={}",
        url::form_urlencoded::byte_serialize(provider_origin.as_bytes()).collect::<String>()
    );
    let manifest_path = ctx.cwd_path_join("golem.yaml");
    let manifest_source = fs::read_to_string(&manifest_path).unwrap();
    fs::write_str(
        &manifest_path,
        manifest_source.replace("prefix: oauth", "prefix: wrong"),
    )
    .unwrap();
    let wrong_target = ctx
        .cli([
            "api",
            "mcp-import",
            "complete",
            "oauth",
            "--manifest",
            &callback,
        ])
        .await;
    assert!(!wrong_target.success());
    assert!(
        calls.lock().unwrap().token_forms.is_empty(),
        "a wrong target must not exchange a token"
    );
    fs::write_str(&manifest_path, &manifest_source).unwrap();
    // An invalid completion consumes state, so use a fresh flow for the valid target.
    let authorized = ctx
        .cli(["api", "mcp-import", "authorize", "oauth", "--manifest"])
        .await;
    assert!(authorized.success_or_dump());
    let query = authorization_query(&authorized);
    let callback = format!(
        "https://callback.example/complete?code=accepted&state={}&iss={}",
        query["state"],
        url::form_urlencoded::byte_serialize(provider_origin.as_bytes()).collect::<String>()
    );
    let completed = ctx
        .cli([
            "api",
            "mcp-import",
            "complete",
            &format!("{origin}/mcp"),
            "--manifest",
            &callback,
        ])
        .await;
    assert!(completed.success_or_dump());
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.token_forms.len(), 1);
        assert_eq!(
            calls.token_authorizations,
            [Some("Basic Y2xpZW50OnNlY3JldA==".into())]
        );
        let form = &calls.token_forms[0];
        assert_eq!(form["grant_type"], "authorization_code");
        assert_eq!(form["code"], "accepted");
        assert_eq!(form["redirect_uri"], "https://callback.example/complete");
        assert_eq!(form["resource"], format!("{origin}/mcp"));
        assert_eq!(
            URL_SAFE_NO_PAD.encode(Sha256::digest(form["code_verifier"].as_bytes())),
            query["code_challenge"]
        );
        assert!(
            calls
                .paths
                .iter()
                .any(|path| path == "/.well-known/oauth-protected-resource/mcp")
        );
        assert!(
            calls
                .paths
                .iter()
                .any(|path| path == "/.well-known/oauth-authorization-server")
        );
    }

    fs::write_str(ctx.cwd_path_join("src/counter_agent.rs"), indoc! {r#"
        use oauth_lookup_tool_guest_client::OauthLookupClient;
        use golem_rust::{agent_definition, agent_implementation};
        #[agent_definition(serial = true)]
        pub trait OAuthConsumer { fn new(name: String) -> Self; async fn run(&mut self) -> String; fn status(&self) -> String; }
        struct Consumer { result: String }
        #[agent_implementation]
        impl OAuthConsumer for Consumer {
            fn new(_name: String) -> Self { Self { result: String::new() } }
            async fn run(&mut self) -> String {
                let collected = OauthLookupClient::new().oauth_lookup("asymmetric".into()).await.unwrap().collect().await;
                let outcome = match collected.result {
                    Ok(result) => {
                        let stdout = String::from_utf8(collected.stdout.unwrap().unwrap_or_default()).unwrap();
                        format!("{}:{}:{stdout}", result.structured.answer, result.structured.score)
                    }
                    Err(error) => format!("error:{error:?}"),
                };
                self.result.push_str(&outcome);
                self.result.push('|');
                outcome
            }
            fn status(&self) -> String { self.result.clone() }
        }
    "#}).unwrap();
    let manifest = ctx.cwd_path_join("Cargo.toml");
    let source = fs::read_to_string(&manifest).unwrap();
    fs::write_str(&manifest, source.replace("[dependencies]", "[dependencies]\noauth-lookup-tool-guest-client = { path = \"golem-temp/bridge-sdk/rust/internal/oauth-lookup-tool-guest-client\" }")).unwrap();
    assert!(ctx.cli([flag::YES, cmd::BUILD]).await.success_or_dump());
    let deployed = ctx.cli([flag::YES, cmd::DEPLOY]).await;
    assert!(deployed.success_or_dump());
    assert!(!deployed.stderr_contains("Deployment discovery unavailable"));
    let status = ctx
        .cli(["--format", "json", "api", "mcp-import", "status", "oauth"])
        .await;
    assert!(status.success_or_dump());
    let status = &status.stdout_json::<Value>()[0];
    assert_eq!(status["status"], "granted");
    let agent = "OAuthConsumer(\"replay\")";
    let invoked = ctx
        .cli([flag::YES, cmd::AGENT, cmd::INVOKE, agent, "run"])
        .await;
    assert!(invoked.success_or_dump());
    assert!(invoked.stdout_contains("oauth-answer:29:oauth-stdout"));
    {
        let mut calls = calls.lock().unwrap();
        assert_eq!(calls.tool_calls, 1);
        assert!(calls.mcp_authorizations.len() >= 4);
        assert_eq!(calls.mcp_authorizations[0], None);
        assert_eq!(calls.mcp_authorizations[1], None);
        assert!(
            calls.mcp_authorizations[2..]
                .iter()
                .all(|auth| auth.as_deref() == Some("Bearer consented-token"))
        );
        assert_eq!(calls.token_forms.len(), 1);
        calls.reject_initial_token = true;
    }

    let rejected = ctx
        .cli([flag::YES, cmd::AGENT, cmd::INVOKE, agent, "run"])
        .await;
    assert!(rejected.success_or_dump());
    assert!(
        rejected.stdout_contains("Rpc(RemoteInternal("),
        "{}",
        rejected.stdout_text()
    );
    assert!(rejected.stdout_contains("MCP upstream authorization required (HTTP 401)"));
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.rejected_calls.len(), 1);
        assert_eq!(calls.rejected_calls[0].0["method"], "tools/call");
        assert_eq!(calls.tool_calls, 1);
        assert_eq!(
            calls.rejected_calls[0].1, 1,
            "the rejected call must use the original token"
        );
    }
    let refreshed = ctx
        .cli([flag::YES, cmd::AGENT, cmd::INVOKE, agent, "run"])
        .await;
    assert!(refreshed.success_or_dump());
    assert!(refreshed.stdout_contains("oauth-answer:31:oauth-stdout"));
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.rejected_calls.len(), 1);
        assert_eq!(calls.tool_calls, 2);
        assert_eq!(calls.token_forms.len(), 2);
        assert_eq!(
            calls.token_authorizations[1].as_deref(),
            Some("Basic Y2xpZW50OnNlY3JldA==")
        );
        assert_eq!(calls.token_forms[1]["grant_type"], "refresh_token");
        assert_eq!(calls.token_forms[1]["refresh_token"], "refresh-token");
        assert_eq!(calls.token_forms[1]["resource"], format!("{origin}/mcp"));
        assert!(
            calls
                .mcp_authorizations
                .iter()
                .any(|auth| auth.as_deref() == Some("Bearer rotated-token"))
        );
    }

    let disconnected = ctx
        .cli(["api", "mcp-import", "disconnect", "oauth", "--manifest"])
        .await;
    assert!(disconnected.success_or_dump());
    let (tool_calls_after_disconnect, token_exchanges_after_disconnect) = {
        let calls = calls.lock().unwrap();
        (calls.tool_calls, calls.token_forms.len())
    };
    let revoked = ctx
        .cli([flag::YES, cmd::AGENT, cmd::INVOKE, agent, "run"])
        .await;
    assert!(revoked.success_or_dump());
    assert!(
        revoked.stdout_contains("Rpc(RemoteInternal("),
        "{}",
        revoked.stdout_text()
    );
    assert!(
        revoked.stdout_contains("test-oauth"),
        "{}",
        revoked.stdout_text()
    );
    assert!(
        revoked.stdout_contains("Authorize the MCP import"),
        "{}",
        revoked.stdout_text()
    );
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.tool_calls, tool_calls_after_disconnect);
        assert_eq!(calls.token_forms.len(), token_exchanges_after_disconnect);
    }

    let reauthorized = ctx
        .cli(["api", "mcp-import", "authorize", "oauth", "--manifest"])
        .await;
    assert!(reauthorized.success_or_dump());
    let reauthorization_query = authorization_query(&reauthorized);
    assert_eq!(reauthorization_query["code_challenge_method"], "S256");
    assert_ne!(reauthorization_query["state"], query["state"]);
    assert_ne!(
        reauthorization_query["code_challenge"],
        query["code_challenge"]
    );
    let reauthorization_callback = format!(
        "https://callback.example/complete?code=reaccepted&state={}&iss={}",
        reauthorization_query["state"],
        url::form_urlencoded::byte_serialize(provider_origin.as_bytes()).collect::<String>()
    );
    let recompleted = ctx
        .cli([
            "api",
            "mcp-import",
            "complete",
            "oauth",
            "--manifest",
            &reauthorization_callback,
        ])
        .await;
    assert!(recompleted.success_or_dump());
    {
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.token_forms.len(),
            token_exchanges_after_disconnect + 1
        );
        let form = calls.token_forms.last().unwrap();
        assert_eq!(form["grant_type"], "authorization_code");
        assert_eq!(form["code"], "reaccepted");
        assert_eq!(
            URL_SAFE_NO_PAD.encode(Sha256::digest(form["code_verifier"].as_bytes())),
            reauthorization_query["code_challenge"]
        );
    }
    let reinvoked = ctx
        .cli([flag::YES, cmd::AGENT, cmd::INVOKE, agent, "run"])
        .await;
    assert!(reinvoked.success_or_dump());
    assert!(reinvoked.stdout_contains("oauth-answer:37:oauth-stdout"));
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.tool_calls, tool_calls_after_disconnect + 1);
        assert_eq!(
            calls.token_forms.len(),
            token_exchanges_after_disconnect + 1
        );
    }

    // Standalone imports need the provider destination as well as the resource destination.
    ctx.cd("..");
    fs::create_dir_all(ctx.cwd_path_join("standalone-oauth")).unwrap();
    ctx.cd("standalone-oauth");
    for allow_provider in [true, false] {
        let label = if allow_provider {
            "both"
        } else {
            "resource-only"
        };
        let provider_permission = if allow_provider {
            format!("- 'network() @ * : connect : 127.0.0.1:{provider_port}'")
        } else {
            String::new()
        };
        fs::write_str(
            ctx.cwd_path_join("golem.yaml"),
            formatdoc! {r#"
                manifestVersion: {version}
                app: standalone-oauth
                environments:
                  local:
                    server: local
                    tools:
                      defaults: []
                mcp:
                  imports:
                    local:
                      - name: standalone
                        url: {origin}/mcp
                        securityScheme: test-oauth
                        prefix: legacy
                        initialCard:
                          lowerBound:
                            positive:
                              - 'network() @ * : connect : 127.0.0.1:{port}'
                              {provider_permission}
                          upperBound:
                            positive: []
                "#, version = versions::sdk::MANIFEST},
        )
        .unwrap();
        if allow_provider {
            let scheme = ctx
                .cli([
                    "api",
                    "security-scheme",
                    "create",
                    "test-oauth",
                    "--provider-type",
                    "custom",
                    "--custom-provider-name",
                    "Test OAuth",
                    "--custom-issuer-url",
                    &provider_origin,
                    "--client-id",
                    "client",
                    "--client-secret",
                    "secret",
                    "--scope",
                    "tools",
                    "--redirect-url",
                    "https://callback.example/complete",
                ])
                .await;
            assert!(scheme.success_or_dump());
        }
        assert!(ctx.cli([flag::YES, cmd::DEPLOY]).await.success_or_dump());
        let consent = ctx
            .cli(["api", "mcp-import", "authorize", "standalone", "--manifest"])
            .await;
        assert!(consent.success_or_dump());
        let query = authorization_query(&consent);
        assert_eq!(query["resource"], format!("{origin}/mcp"));
        let callback = format!(
            "https://callback.example/complete?code=standalone-{label}&state={}&iss={}",
            query["state"],
            url::form_urlencoded::byte_serialize(provider_origin.as_bytes()).collect::<String>()
        );
        calls.lock().unwrap().expire_during_discovery = true;
        assert!(
            ctx.cli([
                "api",
                "mcp-import",
                "complete",
                "standalone",
                "--manifest",
                &callback
            ])
            .await
            .success_or_dump()
        );
        let (effects, discoveries) = {
            let calls = calls.lock().unwrap();
            (calls.tool_calls, calls.discovery_exchanges.len())
        };
        let refresh_key = format!("standalone-{label}-refresh");
        // Discovery lets this token expire before the tool's runtime boundary.
        let environment = golem_client::bridge::environment_id(
            &Url::parse(&ctx.worker_service_url()).unwrap(),
            &golem_client::Security::Bearer(golem_client::LOCAL_WELL_KNOWN_TOKEN.into()),
            "standalone-oauth",
            "local",
        )
        .await
        .unwrap();
        #[derive(golem_common::schema::IntoSchema)]
        struct Input {
            query: String,
        }
        use golem_common::schema::IntoTypedSchemaValue;
        let input: golem_common::schema::ExternalTypedSchemaValue = Input {
            query: "asymmetric".into(),
        }
        .into_typed_schema_value()
        .unwrap()
        .try_into()
        .unwrap();
        let response = reqwest::Client::new()
            .post(format!(
                "{}/v1/runtime/envs/{environment}/tools/legacy-lookup/invocations",
                ctx.worker_service_url()
            ))
            .bearer_auth(golem_client::LOCAL_WELL_KNOWN_TOKEN)
            .header("Idempotency-Key", &refresh_key)
            .json(&json!({
                "commandPath": [],
                "input": input,
                "mode": "await"
            }))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let invocation_id = response.headers()["Golem-Invocation-Id"]
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(
            response.headers()["Golem-Environment-Id"],
            environment.to_string()
        );
        let body = response.text().await.unwrap();
        assert!(status.is_success(), "{body}");
        let receipt: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(receipt["invocationId"], invocation_id);
        assert_eq!(
            status.as_u16(),
            if receipt["result"].is_null() {
                202
            } else {
                200
            }
        );
        let completed = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let found: Value = reqwest::Client::new()
                    .get(format!(
                        "{}/v1/runtime/envs/{environment}/invocations/{invocation_id}",
                        ctx.worker_service_url()
                    ))
                    .bearer_auth(golem_client::LOCAL_WELL_KNOWN_TOKEN)
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                if found["summary"]["state"] == "completed" {
                    break found;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("the accepted OAuth tool invocation did not complete");
        assert_eq!(completed["summary"]["invocationId"], invocation_id);
        let document = &completed["result"];
        if !receipt["result"].is_null() {
            assert_eq!(document["result"], receipt["result"]);
        }
        let mut calls = calls.lock().unwrap();
        calls.expire_during_discovery = false;
        assert!(calls.discovery_exchanges.len() > discoveries);
        let (exchanges, provider_requests) = *calls.discovery_exchanges.last().unwrap();
        if allow_provider {
            assert_eq!(document["result"]["type"], "Success");
            let result: PublicTypedValue =
                serde_json::from_value(document["result"]["result"].clone()).unwrap();
            let result: TypedSchemaValue = result.try_into().unwrap();
            let result = to_json_value(result.graph(), result.root_type(), result.value()).unwrap();
            assert_eq!(result["structured"]["answer"], "oauth-answer");
            assert_eq!(result["structured"]["score"], "31");
            assert_eq!(calls.tool_calls, effects + 1);
            assert_eq!(calls.token_forms.len(), exchanges + 1);
            let form = calls.token_forms.last().unwrap();
            assert_eq!(form["grant_type"], "refresh_token");
            assert_eq!(form["refresh_token"], "refresh-token");
            assert_eq!(form["resource"], format!("{origin}/mcp"));
            assert_eq!(
                calls.token_authorizations.last().unwrap().as_deref(),
                Some("Basic Y2xpZW50OnNlY3JldA==")
            );
            assert_eq!(
                calls.mcp_authorizations.last().unwrap().as_deref(),
                Some("Bearer rotated-token")
            );
        } else {
            assert_eq!(document["result"]["type"], "Failure", "{body}");
            assert_eq!(document["result"]["error"]["type"], "Denied", "{body}");
            assert_eq!(
                document["result"]["error"]["value"], "Unauthorized: MCP network access denied",
                "{body}"
            );
            assert_eq!(calls.tool_calls, effects);
            assert_eq!(calls.token_forms.len(), exchanges);
            assert_eq!(
                calls
                    .paths
                    .iter()
                    .filter(|path| matches!(
                        path.as_str(),
                        "/token" | "/.well-known/oauth-authorization-server"
                    ))
                    .count(),
                provider_requests
            );
        }
    }

    // A separate component-free application exercises consent across reordered deployments.
    ctx.cd("..");
    fs::create_dir_all(ctx.cwd_path_join("selector-targets")).unwrap();
    ctx.cd("selector-targets");
    let first = format!(
        "- name: first\n        url: {origin}/mcp\n        securityScheme: test-oauth\n        prefix: first"
    );
    let second = format!(
        "- name: second\n        url: {origin}/mcp\n        securityScheme: test-oauth\n        prefix: second"
    );
    let write_manifest = |imports: &str| {
        fs::write_str(ctx.cwd_path_join("golem.yaml"), format!(
            "manifestVersion: {}\napp: oauth-selector-targets\nenvironments:\n  local:\n    server: local\n    tools:\n      defaults: []\nmcp:\n  imports:\n    local:\n      {imports}\n",
            versions::sdk::MANIFEST
        )).unwrap();
    };
    write_manifest(&format!("{first}\n      {second}"));
    let scheme = ctx
        .cli([
            "api",
            "security-scheme",
            "create",
            "test-oauth",
            "--provider-type",
            "custom",
            "--custom-provider-name",
            "Test OAuth",
            "--custom-issuer-url",
            &provider_origin,
            "--client-id",
            "client",
            "--client-secret",
            "secret",
            "--scope",
            "tools",
            "--redirect-url",
            "https://callback.example/complete",
        ])
        .await;
    assert!(scheme.success_or_dump());
    assert!(ctx.cli([flag::YES, cmd::DEPLOY]).await.success_or_dump());
    let initial = ctx
        .cli(["--format", "json", "api", "mcp-import", "status", "first"])
        .await;
    assert!(initial.success_or_dump());
    let revision = initial.stdout_json::<Value>()[0]["deploymentRevision"]
        .as_u64()
        .unwrap()
        .to_string();
    let consent = ctx
        .cli([
            "api",
            "mcp-import",
            "authorize",
            "first",
            "--revision",
            &revision,
        ])
        .await;
    assert!(consent.success_or_dump());
    assert!(consent.stdout_contains(format!("mcp-import complete first --revision {revision}")));
    let query = authorization_query(&consent);
    let callback = format!(
        "https://callback.example/complete?code=pinned&state={}&iss={}",
        query["state"],
        url::form_urlencoded::byte_serialize(provider_origin.as_bytes()).collect::<String>()
    );
    write_manifest(&format!("{second}\n      {first}"));
    assert!(ctx.cli([flag::YES, cmd::DEPLOY]).await.success_or_dump());
    let pinned = ctx
        .cli([
            "api",
            "mcp-import",
            "complete",
            "first",
            "--revision",
            &revision,
            &callback,
        ])
        .await;
    assert!(pinned.success_or_dump());
    let latest = ctx
        .cli(["--format", "json", "api", "mcp-import", "status", "first"])
        .await;
    assert!(latest.success_or_dump());
    let latest = &latest.stdout_json::<Value>()[0];
    assert_eq!(latest["status"], "granted");
    assert_ne!(
        latest["deploymentRevision"].as_u64().unwrap().to_string(),
        revision
    );
    // Removing CLI names does not change the server target or grant identity.
    write_manifest(&first.replace("- name: first\n        url:", "- url:"));
    let by_url = ctx
        .cli([
            "--format",
            "json",
            "api",
            "mcp-import",
            "status",
            &format!("{origin}/mcp"),
        ])
        .await;
    assert!(by_url.success_or_dump());
    assert_eq!(by_url.stdout_json::<Value>()[0]["status"], "granted");
    assert_eq!(by_url.stdout_json::<Value>()[0]["import"], Value::Null);
    let disconnected = ctx
        .cli([
            "--format",
            "json",
            "api",
            "mcp-import",
            "disconnect",
            &format!("{origin}/mcp"),
        ])
        .await;
    assert!(disconnected.success_or_dump());
    write_manifest(&format!("{second}\n      {first}"));
    let revoked = ctx
        .cli(["--format", "json", "api", "mcp-import", "status", "first"])
        .await;
    assert!(revoked.success_or_dump());
    assert_eq!(revoked.stdout_json::<Value>()[0]["status"], "revoked");
    let consent = ctx
        .cli([
            "api",
            "mcp-import",
            "authorize",
            "first",
            "--revision",
            &revision,
        ])
        .await;
    assert!(consent.success_or_dump());
    let query = authorization_query(&consent);
    let callback = format!(
        "https://callback.example/complete?code=wrong-revision&state={}&iss={}",
        query["state"],
        url::form_urlencoded::byte_serialize(provider_origin.as_bytes()).collect::<String>()
    );
    let exchanges = calls.lock().unwrap().token_forms.len();
    let wrong_revision = ctx
        .cli(["api", "mcp-import", "complete", "first", &callback])
        .await;
    assert!(!wrong_revision.success());
    assert_eq!(calls.lock().unwrap().token_forms.len(), exchanges);
    ctx.cd("../oauth-client");

    resource.abort();
    let _ = resource.await;
    provider.abort();
    let _ = provider.await;
    ctx.server_process.take().unwrap().kill().await.unwrap();
    ctx.startup_ports = None;
    ctx.start_server().await;
    let replayed = ctx
        .cli([flag::YES, cmd::AGENT, cmd::INVOKE, agent, "status"])
        .await;
    assert!(replayed.success_or_dump());
    assert!(replayed.stdout_contains("oauth-answer:29:oauth-stdout"));
    assert!(
        replayed.stdout_contains("Rpc(RemoteInternal("),
        "{}",
        replayed.stdout_text()
    );
    assert!(replayed.stdout_contains("MCP upstream authorization required (HTTP 401)"));
    assert!(replayed.stdout_contains("oauth-answer:31:oauth-stdout"));
    assert!(replayed.stdout_contains("test-oauth"));
    assert!(replayed.stdout_contains("Authorize the MCP import"));
    assert!(replayed.stdout_contains("oauth-answer:37:oauth-stdout"));
}

use crate::api::make_open_api_service;
use crate::bootstrap::Services;
use crate::config::{ComponentCompilationConfig, LoginConfig, RegistryServiceConfig};
use golem_common::model::api::error_code;
use golem_common::model::application::{ApplicationCreation, ApplicationName};
use golem_common::model::environment::{EnvironmentCreation, EnvironmentName};
use golem_common::schema::{SchemaGraph, SchemaType};
use golem_schema::Empty;
use golem_service_base::config::BlobStorageConfig;
use golem_service_base::model::auth::AuthCtx;
use golem_service_support::config::{DbConfig, DbSqliteConfig};
use poem::http::StatusCode;
use poem::listener::{Acceptor, Listener, RustlsCertificate, RustlsConfig};
use poem::test::TestClient;
use serde_json::{Value, json};
use std::collections::HashMap;
use test_r::{test, timeout};
use tokio::task::JoinSet;

/// Starts an authorization server that accepts the code `private-code`, and returns its issuer.
async fn authorization_server(tasks: &mut JoinSet<anyhow::Result<()>>) -> String {
    let certificate = RustlsCertificate::new()
        .cert(include_bytes!(
            "../../services/mcp_import/tls/server-cert.pem"
        ))
        .key(include_bytes!(
            "../../services/mcp_import/tls/server-key.pem"
        ));
    let acceptor = poem::listener::TcpListener::bind("127.0.0.1:0")
        .rustls(RustlsConfig::new().fallback(certificate))
        .into_acceptor()
        .await
        .unwrap();
    let port = acceptor.local_addr()[0].as_socket_addr().unwrap().port();
    let issuer = format!("https://127.0.0.1:{port}");
    let metadata = json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/authorize"),
        "token_endpoint": format!("{issuer}/token"),
        "response_types_supported": ["code"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"]
    });
    let handler = poem::endpoint::make(move |mut request: poem::Request| {
        let metadata = metadata.clone();
        async move {
            let (status, body) = match request.uri().path() {
                "/.well-known/oauth-authorization-server" => (StatusCode::OK, metadata),
                "/token" => {
                    let body = request.take_body().into_bytes().await.unwrap();
                    let form: HashMap<_, _> = url::form_urlencoded::parse(&body).collect();
                    if form["code"] == "private-code" {
                        let token = json!({
                            "access_token": "private-access",
                            "refresh_token": "private-refresh",
                            "token_type": "Bearer",
                            "expires_in": 3600
                        });
                        (StatusCode::OK, token)
                    } else {
                        let error = json!({"error": "invalid_grant"});
                        (StatusCode::BAD_REQUEST, error)
                    }
                }
                _ => (StatusCode::NOT_FOUND, json!({})),
            };
            poem::Response::builder()
                .status(status)
                .header("content-type", "application/json")
                .body(body.to_string())
        }
    });
    tasks.spawn(async move {
        let server = poem::Server::new_with_acceptor(acceptor);
        Ok(server.run(handler).await?)
    });
    issuer
}

#[test]
#[timeout("120s")]
async fn oauth_backed_secret_goes_through_consent_and_disconnect() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("registry.db");
    let mut config = RegistryServiceConfig {
        db: DbConfig::Sqlite(DbSqliteConfig {
            database: database.to_string_lossy().into_owned(),
            max_connections: 4,
            foreign_keys: true,
        }),
        login: LoginConfig::Disabled(Empty {}),
        blob_storage: BlobStorageConfig::default_in_memory(),
        component_compilation: ComponentCompilationConfig::Disabled(Empty {}),
        ..Default::default()
    };
    config.oauth_secrets.allow_loopback = true;
    let mut tasks = JoinSet::new();
    let services = Services::new_without_component_builtins(&config, &mut tasks)
        .await
        .unwrap();
    let ca = include_bytes!("../../services/mcp_import/tls/ca.pem");
    let ca = reqwest::Certificate::from_pem(ca).unwrap();
    services.oauth_secret_service.trust_certificate(ca);
    let issuer = authorization_server(&mut tasks).await;

    let root = &config.initial_accounts["root"];
    let application = ApplicationCreation {
        name: ApplicationName("oauth-secret-routes".into()),
    };
    let application = services
        .application_service
        .create(root.id, application, &AuthCtx::System)
        .await
        .unwrap();
    let environment = EnvironmentCreation {
        name: EnvironmentName("test".into()),
        compatibility_check: false,
        tool_compatibility_mode: Default::default(),
        version_check: false,
        security_overrides: false,
    };
    let environment = services
        .environment_service
        .create(application.id, environment, &AuthCtx::System)
        .await
        .unwrap();

    let api = TestClient::new(make_open_api_service(&services));
    let bearer = format!("Bearer {}", root.token.as_ref().unwrap().secret());
    // Every response is checked for tokens.
    let send = async |method: &str, path: String, body: Value, status: StatusCode| -> Value {
        let response = api
            .request(method.parse().unwrap(), path)
            .header("Authorization", &bearer)
            .body_json(&body)
            .send()
            .await;
        response.assert_status(status);
        let body = response.0.into_body().into_string().await.unwrap();
        assert!(!body.contains("private-"), "response contains a token");
        serde_json::from_str(&body).unwrap()
    };
    let definition = json!({
        "authorizationServer": issuer,
        "clientId": "client",
        "scopes": ["read"],
        "resource": "https://api.example.com/v1"
    });
    let creation = json!({
        "path": ["github"],
        "secretType": SchemaGraph::anonymous(SchemaType::string()),
        "oauth": definition
    });
    let secrets = format!("/v1/envs/{}/agent-secrets", environment.id);
    let created = send("POST", secrets.clone(), creation.clone(), StatusCode::OK).await;
    assert_eq!(created["hasValue"], true);
    assert_eq!(created["oauth"]["definition"], definition);
    assert_eq!(created["oauth"]["status"], "pending-consent");
    let secret = format!("/v1/agent-secrets/{}", created["id"].as_str().unwrap());
    let oauth = format!("{secret}/oauth");

    let redirect = json!({"redirectUrl": "http://127.0.0.1:8765/callback"});
    let plain =
        json!({"path": ["plain"], "secretType": SchemaGraph::anonymous(SchemaType::string())});
    // Nothing listens at this authorization server.
    let mut unreachable = creation.clone();
    unreachable["path"] = json!(["unreachable"]);
    unreachable["oauth"]["authorizationServer"] = json!("https://127.0.0.1:1");
    for (creation, status, code) in [
        (
            plain,
            StatusCode::BAD_REQUEST,
            error_code::AGENT_SECRET_INVALID_OAUTH,
        ),
        (
            unreachable,
            StatusCode::INTERNAL_SERVER_ERROR,
            error_code::OAUTH_SERVER_REQUEST_FAILED,
        ),
    ] {
        let created = send("POST", secrets.clone(), creation, StatusCode::OK).await;
        let id = created["id"].as_str().unwrap();
        let path = format!("/v1/agent-secrets/{id}/oauth/authorize");
        let failed = send("POST", path, redirect.clone(), status).await;
        assert_eq!(failed["code"], code);
    }
    let callback = json!({"state": "state", "code": "private-code"});
    for (route, body) in [
        ("authorize", &redirect),
        ("complete", &callback),
        ("disconnect", &json!({})),
    ] {
        let request = api.post(format!("{oauth}/{route}")).body_json(body);
        let response = request.send().await;
        response.assert_status(StatusCode::UNAUTHORIZED);
    }

    let authorize = async || -> String {
        let path = format!("{oauth}/authorize");
        let started = send("POST", path, redirect.clone(), StatusCode::OK).await;
        let url = started["authorizationUrl"].as_str().unwrap();
        let url = url::Url::parse(url).unwrap();
        assert!(url.as_str().starts_with(&format!("{issuer}/authorize?")));
        let mut pairs = url.query_pairs();
        pairs.find(|(key, _)| key == "state").unwrap().1.into()
    };
    let complete = async |state: &str, code: &str, status| {
        let body = json!({"state": state, "issuer": issuer, "code": code});
        send("POST", format!("{oauth}/complete"), body, status).await
    };
    for (state, code) in [
        ("unknown".to_string(), "private-code"),
        (authorize().await, "rejected"),
    ] {
        let rejected = complete(&state, code, StatusCode::BAD_REQUEST).await;
        assert_eq!(rejected["code"], error_code::INVALID_OAUTH_SESSION);
    }
    let state = authorize().await;
    let granted = complete(&state, "private-code", StatusCode::OK).await;
    assert_eq!(granted["oauth"]["status"], "granted");
    assert!(granted["oauth"]["accessExpiresAt"].is_string());
    let read = send("GET", secret.clone(), Value::Null, StatusCode::OK).await;
    assert_eq!(read, granted);

    let value = json!({
        "currentRevision": granted["revision"],
        "secretValue": {"op": "set", "value": {"kind": "string", "value": "typed"}}
    });
    let rejected = send("PATCH", secret.clone(), value, StatusCode::BAD_REQUEST).await;
    assert_eq!(rejected["code"], error_code::AGENT_SECRET_INVALID_OAUTH);

    let path = format!("{oauth}/disconnect");
    let disconnected = send("POST", path, json!({}), StatusCode::OK).await;
    assert_eq!(disconnected["oauth"]["status"], "disconnected");
    assert_eq!(disconnected["oauth"]["accessExpiresAt"], Value::Null);

    let mut changed = definition.clone();
    changed["clientId"] = json!("other-client");
    let update = json!({"currentRevision": disconnected["revision"], "oauth": changed});
    let updated = send("PATCH", secret, update, StatusCode::OK).await;
    assert_eq!(updated["oauth"]["definition"], changed);
    assert_eq!(updated["oauth"]["status"], "pending-consent");
}

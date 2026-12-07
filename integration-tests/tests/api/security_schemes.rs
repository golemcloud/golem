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

use golem_client::api::RegistryServiceClient;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::api::error_code;
use golem_common::model::http_api_deployment::{
    HttpApiDeploymentAgentOptions, HttpApiDeploymentAgentSecurity, HttpApiDeploymentCreation,
    SecuritySchemeAgentSecurity,
};
use golem_common::model::security_scheme::{
    AuthorizationCodePkceConfig, Provider, SecuritySchemeCreation, SecuritySchemeLogin,
    SecuritySchemeName, SecuritySchemeUpdate,
};
use golem_schema::Empty;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use integration_tests::api_error::assert_api_error;
use integration_tests::registry::{
    ManualDeployEnv, RegistryEnv, env_path, http_api_deployment_creation, share_permissions,
};
use pretty_assertions::{assert_eq, assert_ne};
use std::collections::BTreeMap;
use test_r::{inherit_test_dep, test};

inherit_test_dep!(EnvBasedTestDependencies);

fn cookie_login() -> SecuritySchemeLogin {
    SecuritySchemeLogin::Cookie(Empty {})
}

/// A Google security scheme `name` with cookie login, the scopes `user` and `admin`, and a
/// callback on `localhost:9006`.
fn google_scheme(name: &str) -> SecuritySchemeCreation {
    SecuritySchemeCreation {
        name: SecuritySchemeName(name.to_string()),
        provider_type: Provider::Google(Empty {}),
        client_id: "client_id".to_string(),
        client_secret: "client_secret".to_string(),
        redirect_url: "http://localhost:9006/auth/callback".to_string(),
        scopes: vec!["user".to_string(), "admin".to_string()],
        login: cookie_login(),
    }
}

#[test]
#[tracing::instrument]
async fn create_and_fetch_security_scheme(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let security_scheme_creation = SecuritySchemeCreation {
        login: SecuritySchemeLogin::AuthorizationCodePkce(AuthorizationCodePkceConfig {
            redirect_uris: vec![
                "https://frontend.example/callback".to_string(),
                "http://127.0.0.1:3000/callback".to_string(),
            ],
            origins: vec![
                "https://frontend.example".to_string(),
                "http://127.0.0.1:3000".to_string(),
            ],
        }),
        ..google_scheme("test-scheme")
    };

    let security_scheme = client
        .create_security_scheme(&env.id.0, &security_scheme_creation)
        .await?;

    assert_eq!(security_scheme.name, security_scheme_creation.name);

    {
        let fetched_security_scheme = client.get_security_scheme(&security_scheme.id.0).await?;
        assert_eq!(fetched_security_scheme, security_scheme);
    }

    {
        let fetched_security_scheme = client
            .get_environment_security_scheme(&env.id.0, &security_scheme.name.0)
            .await?;
        assert_eq!(fetched_security_scheme, security_scheme);
    }

    {
        let result = client.list_environment_security_schemes(&env.id.0).await?;
        assert_eq!(result.values, vec![security_scheme]);
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn granted_security_scheme_view_works_without_environment_view(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv {
        user: owner,
        client: owner_client,
        env,
    } = RegistryEnv::new(deps).await?;

    let security_scheme_creation = google_scheme("test-scheme");
    let security_scheme = owner_client
        .create_security_scheme(&env.id.0, &security_scheme_creation)
        .await?;

    let grantee = deps.user().await?;
    let grantee_client = grantee.registry_service_client().await;

    // Before any grant the by-name lookup is not visible to the grantee.
    let before = grantee_client
        .get_environment_security_scheme(&env.id.0, &security_scheme.name.0)
        .await;
    assert_api_error(&before, 404, error_code::SECURITY_SCHEME_NOT_FOUND);

    // Grant view on this ONE security scheme only — no environment-view permission.
    share_permissions(
        &owner,
        &grantee,
        "security-scheme-view",
        vec![format!(
            "environment.security-scheme({}) @ {} : view : {}",
            env_path(&owner, &env),
            grantee.account_email.as_str(),
            security_scheme.name.0,
        )],
    )
    .await?;

    // With only the resource grant the by-name lookup now succeeds, matching the by-id lookup.
    let fetched = grantee_client
        .get_environment_security_scheme(&env.id.0, &security_scheme.name.0)
        .await?;
    assert_eq!(fetched, security_scheme);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn delete_security_scheme(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let security_scheme_creation = google_scheme("test-scheme");

    let security_scheme = client
        .create_security_scheme(&env.id.0, &security_scheme_creation)
        .await?;

    client
        .delete_security_scheme(&security_scheme.id.0, security_scheme.revision.into())
        .await?;

    {
        let result = client.get_security_scheme(&security_scheme.id.0).await;
        assert_api_error(&result, 404, error_code::SECURITY_SCHEME_NOT_FOUND);
    }

    {
        let result = client.list_environment_security_schemes(&env.id.0).await?;
        assert!(result.values.is_empty())
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn invalid_redirect_url_fails_with_bad_request(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let security_scheme_creation = SecuritySchemeCreation {
        redirect_url: "http//example.com".to_string(),
        ..google_scheme("test-scheme")
    };

    let result = client
        .create_security_scheme(&env.id.0, &security_scheme_creation)
        .await;

    assert_api_error(&result, 400, error_code::INVALID_REDIRECT_URL);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn localhost_subdomain_http_redirect_url_is_accepted(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let logins = [
        cookie_login(),
        SecuritySchemeLogin::AuthorizationCodePkce(AuthorizationCodePkceConfig {
            redirect_uris: vec!["http://example.localhost:9006/app/callback".to_string()],
            origins: vec!["http://example.localhost:9006".to_string()],
        }),
    ];

    for (index, login) in logins.into_iter().enumerate() {
        let security_scheme_creation = SecuritySchemeCreation {
            redirect_url: "http://example.localhost:9006/auth/callback".to_string(),
            scopes: vec!["openid".to_string()],
            login,
            ..google_scheme(&format!("localhost-subdomain-{index}"))
        };

        let security_scheme = client
            .create_security_scheme(&env.id.0, &security_scheme_creation)
            .await?;

        assert_eq!(
            security_scheme.redirect_url,
            security_scheme_creation.redirect_url
        );
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn localhost_lookalike_http_redirect_url_fails_with_bad_request(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let security_scheme_creation = SecuritySchemeCreation {
        redirect_url: "http://localhost.attacker.example/auth/callback".to_string(),
        scopes: vec!["openid".to_string()],
        ..google_scheme("test-scheme")
    };

    let result = client
        .create_security_scheme(&env.id.0, &security_scheme_creation)
        .await;

    assert_api_error(&result, 400, error_code::INVALID_REDIRECT_URL);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn invalid_pkce_login_configuration_fails_with_bad_request(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let cases = [
        AuthorizationCodePkceConfig {
            redirect_uris: vec![],
            origins: vec!["https://frontend.example".into()],
        },
        AuthorizationCodePkceConfig {
            redirect_uris: vec!["https://frontend.example/callback".into()],
            origins: vec![],
        },
        AuthorizationCodePkceConfig {
            redirect_uris: vec!["http://frontend.example/callback".into()],
            origins: vec!["http://frontend.example".into()],
        },
        AuthorizationCodePkceConfig {
            redirect_uris: vec!["https://user@frontend.example/callback".into()],
            origins: vec!["https://frontend.example".into()],
        },
        AuthorizationCodePkceConfig {
            redirect_uris: vec!["https://frontend.example/callback#fragment".into()],
            origins: vec!["https://frontend.example".into()],
        },
        AuthorizationCodePkceConfig {
            redirect_uris: vec!["https://frontend.example/callback?state=preseeded".into()],
            origins: vec!["https://frontend.example".into()],
        },
        AuthorizationCodePkceConfig {
            redirect_uris: vec!["https://other.example/callback".into()],
            origins: vec!["https://frontend.example".into()],
        },
        AuthorizationCodePkceConfig {
            redirect_uris: vec!["https://frontend.example/callback".into()],
            origins: vec!["https://frontend.example/path".into()],
        },
    ];

    for (index, config) in cases.into_iter().enumerate() {
        let result = client
            .create_security_scheme(
                &env.id.0,
                &SecuritySchemeCreation {
                    scopes: vec!["openid".into()],
                    login: SecuritySchemeLogin::AuthorizationCodePkce(config),
                    ..google_scheme(&format!("invalid-pkce-{index}"))
                },
            )
            .await;
        assert_api_error(&result, 400, error_code::INVALID_SECURITY_SCHEME_LOGIN);
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn cookie_login_rejects_pkce_fields_in_raw_create_and_update_json(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { user, env, .. } = RegistryEnv::new(deps).await?;
    let service = deps.registry_service();
    let raw_client = service.base_http_client().await;
    let base_url = format!("http://{}:{}", service.http_host(), service.http_port());
    let malformed_login = serde_json::json!({
        "type": "Cookie",
        "redirectUris": ["https://frontend.example/callback"],
        "origins": ["https://frontend.example"]
    });

    let create_response = raw_client
        .post(format!("{base_url}/v1/envs/{}/security-schemes", env.id.0))
        .bearer_auth(user.token.secret())
        .json(&serde_json::json!({
            "name": "malformed-cookie",
            "providerType": { "type": "Google" },
            "clientId": "client_id",
            "clientSecret": "client_secret",
            "redirectUrl": "http://localhost:9006/auth/callback",
            "scopes": ["openid"],
            "login": malformed_login.clone()
        }))
        .send()
        .await?;
    assert_eq!(create_response.status(), reqwest::StatusCode::BAD_REQUEST);

    let typed_client = user.registry_service_client().await;
    let scheme = typed_client
        .create_security_scheme(
            &env.id.0,
            &SecuritySchemeCreation {
                scopes: vec!["openid".into()],
                ..google_scheme("cookie-to-keep")
            },
        )
        .await?;
    let update_response = raw_client
        .patch(format!("{base_url}/v1/security-schemes/{}", scheme.id.0))
        .bearer_auth(user.token.secret())
        .json(&serde_json::json!({
            "currentRevision": scheme.revision,
            "login": malformed_login
        }))
        .send()
        .await?;
    assert_eq!(update_response.status(), reqwest::StatusCode::BAD_REQUEST);

    let unchanged = typed_client.get_security_scheme(&scheme.id.0).await?;
    assert_eq!(unchanged.revision, scheme.revision);
    assert_eq!(unchanged.login, cookie_login());

    Ok(())
}

#[test]
#[tracing::instrument]
async fn other_users_cannot_see_security_scheme(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv {
        client: client_1,
        env,
        ..
    } = RegistryEnv::new(deps).await?;
    let user_2 = deps.user().await?;
    let client_2 = user_2.registry_service_client().await;

    let security_scheme_creation = google_scheme("test-scheme");

    let security_scheme = client_1
        .create_security_scheme(&env.id.0, &security_scheme_creation)
        .await?;

    {
        let result = client_2.get_security_scheme(&security_scheme.id.0).await;
        assert_api_error(&result, 404, error_code::SECURITY_SCHEME_NOT_FOUND);
    }

    {
        let result = client_2
            .get_environment_security_scheme(&env.id.0, &security_scheme.name.0)
            .await;
        assert_api_error(&result, 404, error_code::SECURITY_SCHEME_NOT_FOUND);
    }

    {
        let result = client_2.list_environment_security_schemes(&env.id.0).await;
        assert_api_error(&result, 404, error_code::ENVIRONMENT_NOT_FOUND);
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn creating_two_security_schemes_with_same_name_fails(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let security_scheme_creation = google_scheme("test-scheme");

    client
        .create_security_scheme(&env.id.0, &security_scheme_creation)
        .await?;

    let result = client
        .create_security_scheme(&env.id.0, &security_scheme_creation)
        .await;

    assert_api_error(&result, 409, error_code::SECURITY_SCHEME_ALREADY_EXISTS);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn security_scheme_name_can_be_reused_after_deletion(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let security_scheme_creation = google_scheme("test-scheme");

    let security_scheme = client
        .create_security_scheme(&env.id.0, &security_scheme_creation)
        .await?;

    client
        .delete_security_scheme(&security_scheme.id.0, security_scheme.revision.into())
        .await?;

    let recreated_security_scheme = client
        .create_security_scheme(&env.id.0, &security_scheme_creation)
        .await?;

    assert_eq!(recreated_security_scheme.name, security_scheme.name);
    assert_ne!(recreated_security_scheme.id, security_scheme.id);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn security_scheme_update(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let security_scheme_creation = google_scheme("test-scheme");

    let security_scheme = client
        .create_security_scheme(&env.id.0, &security_scheme_creation)
        .await?;

    let security_scheme_update = SecuritySchemeUpdate {
        current_revision: security_scheme.revision,
        provider_type: Some(Provider::Gitlab(Empty {})),
        client_id: Some("client_id_1".to_string()),
        client_secret: Some("client_secret_1".to_string()),
        redirect_url: Some("http://localhost:9006/auth/callback_1".to_string()),
        scopes: Some(vec!["user_1".to_string(), "admin_1".to_string()]),
        login: Some(SecuritySchemeLogin::AuthorizationCodePkce(
            AuthorizationCodePkceConfig {
                redirect_uris: vec!["https://frontend.example/callback".to_string()],
                origins: vec!["https://frontend.example".to_string()],
            },
        )),
    };

    let updated_security_scheme = client
        .update_security_scheme(&security_scheme.id.0, &security_scheme_update)
        .await?;

    let fetched_updated_security_scheme = client.get_security_scheme(&security_scheme.id.0).await?;

    assert_eq!(fetched_updated_security_scheme, updated_security_scheme);
    assert_eq!(updated_security_scheme.id, security_scheme.id);
    assert_eq!(
        updated_security_scheme.provider_type,
        security_scheme_update.provider_type.unwrap()
    );
    assert_eq!(
        updated_security_scheme.client_id,
        security_scheme_update.client_id.unwrap()
    );
    assert_eq!(
        updated_security_scheme.redirect_url,
        security_scheme_update.redirect_url.unwrap()
    );
    assert_eq!(
        updated_security_scheme.scopes,
        security_scheme_update.scopes.unwrap()
    );
    assert_eq!(
        updated_security_scheme.login,
        security_scheme_update.login.unwrap()
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn security_scheme_update_rejects_collision_with_active_deployment(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let ManualDeployEnv {
        user, client, env, ..
    } = ManualDeployEnv::new(deps).await?;
    let domain = user.register_domain(&env.id).await?;
    let scheme_name = SecuritySchemeName("active-login".into());
    let security_scheme = client
        .create_security_scheme(
            &env.id.0,
            &SecuritySchemeCreation {
                redirect_url: format!("https://{}/auth/callback", domain.0),
                scopes: vec!["openid".into()],
                ..google_scheme(&scheme_name.0)
            },
        )
        .await?;
    user.component(&env.id, "golem_it_agent_sdk_ts")
        .name("golem-it:agent-sdk-ts")
        .store()
        .await?;
    client
        .create_http_api_deployment(
            &env.id.0,
            &HttpApiDeploymentCreation {
                agents: BTreeMap::from([(
                    AgentTypeName("PrincipalAgent".into()),
                    HttpApiDeploymentAgentOptions {
                        security: Some(HttpApiDeploymentAgentSecurity::SecurityScheme(
                            SecuritySchemeAgentSecurity {
                                security_scheme: scheme_name,
                            },
                        )),
                    },
                )]),
                ..http_api_deployment_creation(domain.clone(), &[])
            },
        )
        .await?;
    user.deploy_environment_with(env.id, |deployment| {
        deployment.agent_secret_defaults =
            golem_test_framework::config::dsl_impl::fixture_agent_secret_defaults(
                "golem_it_agent_sdk_ts",
            );
    })
    .await?;

    let result = client
        .update_security_scheme(
            &security_scheme.id.0,
            &SecuritySchemeUpdate {
                current_revision: security_scheme.revision,
                provider_type: None,
                client_id: None,
                client_secret: None,
                redirect_url: Some(format!("https://{}/openapi.json", domain.0)),
                scopes: None,
                login: None,
            },
        )
        .await;
    assert_api_error(&result, 400, error_code::INVALID_SECURITY_SCHEME_LOGIN);
    assert_eq!(
        client
            .get_security_scheme(&security_scheme.id.0)
            .await?
            .revision,
        security_scheme.revision,
        "failed validation must not persist a new revision"
    );

    Ok(())
}

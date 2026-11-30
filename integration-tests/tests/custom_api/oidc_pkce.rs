// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

use crate::custom_api::http_test_context::{
    HttpTestContext, make_test_context_with_files_and_setup,
};
use golem_client::api::RegistryServiceClient;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::http_api_deployment::{
    HttpApiDeploymentAgentOptions, HttpApiDeploymentAgentSecurity, SecuritySchemeAgentSecurity,
};
use golem_common::model::security_scheme::{
    AuthorizationCodePkceConfig, Provider, SecuritySchemeCreation, SecuritySchemeId,
    SecuritySchemeLogin, SecuritySchemeName,
};
use golem_service_base::custom_api::{pkce_authorization_path, pkce_token_path};
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::oidc::{OidcFixture, OidcTokenFailure};
use serde_json::Value;
use std::sync::{Arc, Mutex};
use test_r::{inherit_test_dep, test, timeout};
use url::Url;

inherit_test_dep!(EnvBasedTestDependencies);

const FRONTEND_ORIGIN: &str = "https://frontend.example";
const FRONTEND_REDIRECT: &str = "https://frontend.example/callback?existing=1";
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

struct PkceContext {
    gateway: HttpTestContext,
    fixture: OidcFixture,
    scheme_id: SecuritySchemeId,
}

async fn context(
    deps: &EnvBasedTestDependencies,
    cookie_login: bool,
) -> anyhow::Result<PkceContext> {
    let fixture = OidcFixture::start().await?;
    let scheme_id = Arc::new(Mutex::new(None));
    let captured_id = scheme_id.clone();
    let issuer = fixture.issuer.to_string();
    let gateway = make_test_context_with_files_and_setup(
        deps,
        vec![(
            AgentTypeName("PrincipalAgent".into()),
            HttpApiDeploymentAgentOptions {
                security: Some(HttpApiDeploymentAgentSecurity::SecurityScheme(
                    SecuritySchemeAgentSecurity {
                        security_scheme: SecuritySchemeName("pkce-fixture".into()),
                    },
                )),
            },
        )],
        "golem_it_agent_sdk_ts",
        "golem-it:agent-sdk-ts",
        golem_common::model::http_api_deployment::HttpApiDeploymentCreation::default_openapi_endpoint_prefix(),
        &[],
        move |user, env_id, domain| async move {
            let client = user.deps.registry_service().client(&user.token).await;
            let scheme = client
                .create_security_scheme(
                    &env_id.0,
                    &SecuritySchemeCreation {
                        name: SecuritySchemeName("pkce-fixture".into()),
                        provider_type: Provider::custom("fixture".into(), issuer)
                            .map_err(anyhow::Error::msg)?,
                        client_id: "fixture-client".into(),
                        client_secret: "fixture-secret".into(),
                        redirect_url: format!("https://{}/oidc/callback", domain.0),
                        scopes: vec!["email".into(), "profile".into()],
                        login: if cookie_login {
                            SecuritySchemeLogin::Cookie(golem_schema::Empty {})
                        } else {
                            SecuritySchemeLogin::AuthorizationCodePkce(
                                AuthorizationCodePkceConfig {
                                    redirect_uris: vec![FRONTEND_REDIRECT.into()],
                                    origins: vec![FRONTEND_ORIGIN.into()],
                                },
                            )
                        },
                    },
                )
                .await?;
            *captured_id.lock().unwrap() = Some(scheme.id);
            Ok(())
        },
    )
    .await?;
    let scheme_id = scheme_id.lock().unwrap().unwrap();
    Ok(PkceContext {
        gateway,
        fixture,
        scheme_id,
    })
}

fn gateway_url(context: &PkceContext, location: &Url) -> anyhow::Result<Url> {
    Ok(context.gateway.base_url.join(&format!(
        "{}{}",
        location.path(),
        location
            .query()
            .map(|query| format!("?{query}"))
            .unwrap_or_default()
    ))?)
}

fn token_body(code: &str) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("code", code)
        .append_pair("code_verifier", VERIFIER)
        .append_pair("redirect_uri", FRONTEND_REDIRECT)
        .finish()
}

#[test]
#[timeout("180s")]
async fn authorization_code_pkce_full_flow(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let context = context(deps, false).await?;
    let mut authorize = context
        .gateway
        .base_url
        .join(&pkce_authorization_path(&context.scheme_id))?;
    authorize
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", FRONTEND_REDIRECT)
        .append_pair("state", "frontend-state")
        .append_pair("code_challenge", CHALLENGE)
        .append_pair("code_challenge_method", "S256");
    let start = context.gateway.client.get(authorize.clone()).send().await?;
    assert_eq!(start.status(), reqwest::StatusCode::FOUND);
    assert!(start.headers().get(reqwest::header::SET_COOKIE).is_none());
    let provider_url = Url::parse(start.headers()[reqwest::header::LOCATION].to_str()?)?;

    let provider = OidcFixture::client_without_redirects()
        .get(provider_url)
        .send()
        .await?;
    assert_eq!(provider.status(), reqwest::StatusCode::TEMPORARY_REDIRECT);
    let callback = Url::parse(provider.headers()[reqwest::header::LOCATION].to_str()?)?;
    let callback_url = gateway_url(&context, &callback)?;
    let callback = context
        .gateway
        .client
        .get(callback_url.clone())
        .send()
        .await?;
    assert_eq!(callback.status(), reqwest::StatusCode::FOUND);
    assert_eq!(
        callback.headers()[reqwest::header::CACHE_CONTROL],
        "private, no-store"
    );
    assert!(
        callback
            .headers()
            .get(reqwest::header::SET_COOKIE)
            .is_none()
    );
    let frontend = Url::parse(callback.headers()[reqwest::header::LOCATION].to_str()?)?;
    assert_eq!(frontend.origin().ascii_serialization(), FRONTEND_ORIGIN);
    assert_eq!(
        frontend
            .query_pairs()
            .find(|(name, _)| name == "state")
            .unwrap()
            .1,
        "frontend-state"
    );
    let code = frontend
        .query_pairs()
        .find(|(name, _)| name == "code")
        .unwrap()
        .1
        .into_owned();
    let callback_replay = context.gateway.client.get(callback_url).send().await?;
    assert_eq!(callback_replay.status(), reqwest::StatusCode::BAD_REQUEST);

    let token_url = context
        .gateway
        .base_url
        .join(&pkce_token_path(&context.scheme_id))?;
    let token = context
        .gateway
        .client
        .post(token_url.clone())
        .header(reqwest::header::ORIGIN, FRONTEND_ORIGIN)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(token_body(&code))
        .send()
        .await?;
    assert_eq!(token.status(), reqwest::StatusCode::OK);
    assert_eq!(
        token.headers()[reqwest::header::CACHE_CONTROL],
        "private, no-store"
    );
    assert_eq!(token.headers()[reqwest::header::PRAGMA], "no-cache");
    assert_eq!(
        token.headers()[reqwest::header::ACCESS_CONTROL_ALLOW_ORIGIN],
        FRONTEND_ORIGIN
    );
    assert!(token.headers().get(reqwest::header::SET_COOKIE).is_none());
    let token: Value = token.json().await?;
    let bearer = token["access_token"].as_str().unwrap();

    let protected = context
        .gateway
        .base_url
        .join("/principal-agent/pkce-user/authed-principal")?;
    let unauthorized = context.gateway.client.get(protected.clone()).send().await?;
    assert_eq!(unauthorized.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(
        unauthorized.headers()[reqwest::header::CACHE_CONTROL],
        "no-cache"
    );
    let authenticated = context
        .gateway
        .client
        .get(protected)
        .bearer_auth(bearer)
        .send()
        .await?;
    assert_eq!(authenticated.status(), reqwest::StatusCode::OK);
    assert_eq!(
        authenticated.headers()[reqwest::header::CACHE_CONTROL],
        "private, no-cache"
    );
    let principal: Value = authenticated.json().await?;
    assert_eq!(principal["value"]["kind"], "user");
    assert_eq!(principal["value"]["ref"]["subject"], "fixture-user");
    assert!(
        !principal.to_string().contains("fixture-user@example.com"),
        "the email must not be part of the caller's reference: {principal}"
    );

    let readonly_url = context
        .gateway
        .base_url
        .join("/principal-agent/pkce-user/authed-readonly")?;
    let readonly = context
        .gateway
        .client
        .get(readonly_url.clone())
        .bearer_auth(bearer)
        .send()
        .await?;
    assert_eq!(readonly.status(), reqwest::StatusCode::OK);
    assert_eq!(
        readonly.headers()[reqwest::header::CACHE_CONTROL],
        "private, no-cache"
    );
    let etag = readonly.headers()[reqwest::header::ETAG].clone();
    assert_eq!(readonly.json::<String>().await?, "pkce-user");
    let denied = context
        .gateway
        .client
        .get(readonly_url.clone())
        .bearer_auth("invalid-credential")
        .header(reqwest::header::IF_NONE_MATCH, &etag)
        .send()
        .await?;
    assert_eq!(denied.status(), reqwest::StatusCode::UNAUTHORIZED);
    let cached = context
        .gateway
        .client
        .get(readonly_url)
        .bearer_auth(bearer)
        .header(reqwest::header::IF_NONE_MATCH, &etag)
        .send()
        .await?;
    assert_eq!(cached.status(), reqwest::StatusCode::NOT_MODIFIED);
    assert_eq!(
        cached.headers()[reqwest::header::CACHE_CONTROL],
        "private, no-cache"
    );
    assert_eq!(cached.headers()[reqwest::header::ETAG], etag);
    assert!(cached.bytes().await?.is_empty());

    let replay = context
        .gateway
        .client
        .post(token_url)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(token_body(&code))
        .send()
        .await?;
    assert_eq!(replay.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(replay.headers()[reqwest::header::CACHE_CONTROL], "no-store");
    assert_eq!(replay.headers()[reqwest::header::PRAGMA], "no-cache");

    let rejected_start = context.gateway.client.get(authorize).send().await?;
    let provider_url = Url::parse(rejected_start.headers()[reqwest::header::LOCATION].to_str()?)?;
    let provider = OidcFixture::client_without_redirects()
        .get(provider_url)
        .send()
        .await?;
    let callback = Url::parse(provider.headers()[reqwest::header::LOCATION].to_str()?)?;
    context
        .fixture
        .fail_next_token(OidcTokenFailure::InvalidSignature);
    let rejected = context
        .gateway
        .client
        .get(gateway_url(&context, &callback)?)
        .send()
        .await?;
    assert_eq!(rejected.status(), reqwest::StatusCode::FORBIDDEN);
    assert!(rejected.headers().get(reqwest::header::LOCATION).is_none());
    drop(context.fixture);
    Ok(())
}

#[test]
#[timeout("180s")]
async fn cookie_callback_credentials_are_private_and_not_stored(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let context = context(deps, true).await?;
    let protected = context
        .gateway
        .base_url
        .join("/principal-agent/cookie-user/authed-principal")?;
    let start = context.gateway.client.get(protected.clone()).send().await?;
    assert_eq!(start.status(), reqwest::StatusCode::FOUND);
    let provider_url = Url::parse(start.headers()[reqwest::header::LOCATION].to_str()?)?;
    let provider = OidcFixture::client_without_redirects()
        .get(provider_url)
        .send()
        .await?;
    let callback = Url::parse(provider.headers()[reqwest::header::LOCATION].to_str()?)?;
    let callback = context
        .gateway
        .client
        .get(gateway_url(&context, &callback)?)
        .send()
        .await?;
    assert_eq!(callback.status(), reqwest::StatusCode::FOUND);
    assert_eq!(
        callback.headers()[reqwest::header::CACHE_CONTROL],
        "private, no-store"
    );
    let cookie = callback.headers()[reqwest::header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .unwrap();
    let authenticated = context
        .gateway
        .client
        .get(protected)
        .header(reqwest::header::COOKIE, cookie)
        .send()
        .await?;
    assert_eq!(authenticated.status(), reqwest::StatusCode::OK);
    assert_eq!(
        authenticated.headers()[reqwest::header::CACHE_CONTROL],
        "private, no-cache"
    );
    assert_eq!(
        authenticated.json::<Value>().await?["value"]["ref"]["subject"],
        "fixture-user"
    );
    Ok(())
}

#[test]
#[timeout("180s")]
async fn readonly_cache_varies_when_valid_bearer_principal_changes(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let context = context(deps, false).await?;
    let url = context
        .gateway
        .base_url
        .join("/principal-agent/principal-switch/authed-readonly-principal")?;
    let mut first_etag = None;
    for subject in ["alice", "bob"] {
        context.fixture.set_subject(subject);
        let mut authorize = context
            .gateway
            .base_url
            .join(&pkce_authorization_path(&context.scheme_id))?;
        authorize
            .query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("redirect_uri", FRONTEND_REDIRECT)
            .append_pair("state", subject)
            .append_pair("code_challenge", CHALLENGE)
            .append_pair("code_challenge_method", "S256");
        let start = context.gateway.client.get(authorize).send().await?;
        assert_eq!(start.status(), reqwest::StatusCode::FOUND);
        let provider_url = Url::parse(start.headers()[reqwest::header::LOCATION].to_str()?)?;
        let provider = OidcFixture::client_without_redirects()
            .get(provider_url)
            .send()
            .await?;
        assert_eq!(provider.status(), reqwest::StatusCode::TEMPORARY_REDIRECT);
        let callback = Url::parse(provider.headers()[reqwest::header::LOCATION].to_str()?)?;
        let callback = context
            .gateway
            .client
            .get(gateway_url(&context, &callback)?)
            .send()
            .await?;
        assert_eq!(callback.status(), reqwest::StatusCode::FOUND);
        let frontend = Url::parse(callback.headers()[reqwest::header::LOCATION].to_str()?)?;
        let code = frontend
            .query_pairs()
            .find(|(name, _)| name == "code")
            .unwrap()
            .1
            .into_owned();
        let token = context
            .gateway
            .client
            .post(
                context
                    .gateway
                    .base_url
                    .join(&pkce_token_path(&context.scheme_id))?,
            )
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(token_body(&code))
            .send()
            .await?;
        assert_eq!(token.status(), reqwest::StatusCode::OK);
        let token: Value = token.json().await?;
        let bearer = token["access_token"].as_str().unwrap();

        if let Some(first_etag) = &first_etag {
            // Alice's validator names Alice as the caller, so it never revalidates
            // Bob's request: Bob gets his own body under his own validator.
            let cross_principal = context
                .gateway
                .client
                .get(url.clone())
                .bearer_auth(bearer)
                .header(reqwest::header::IF_NONE_MATCH, first_etag)
                .send()
                .await?;
            assert_eq!(cross_principal.status(), reqwest::StatusCode::OK);
            assert_ne!(
                cross_principal.headers()[reqwest::header::ETAG],
                *first_etag
            );
            assert_credential_vary(cross_principal.headers());
            assert_eq!(
                cross_principal.json::<Value>().await?["value"]["ref"]["subject"],
                subject
            );
        }

        // A cache must select a different variant for the new Authorization value,
        // rather than revalidating Alice's body using Bob's valid credential.
        let response = context
            .gateway
            .client
            .get(url.clone())
            .bearer_auth(bearer)
            .send()
            .await?;
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(
            response.headers()[reqwest::header::CACHE_CONTROL],
            "private, no-cache"
        );
        let etag = response.headers()[reqwest::header::ETAG].clone();
        let headers = response.headers().clone();
        assert_eq!(
            response.json::<Value>().await?["value"]["ref"]["subject"],
            subject
        );
        let cached = context
            .gateway
            .client
            .get(url.clone())
            .bearer_auth(bearer)
            .header(reqwest::header::IF_NONE_MATCH, &etag)
            .send()
            .await?;
        assert_eq!(cached.status(), reqwest::StatusCode::NOT_MODIFIED);
        assert_eq!(cached.headers()[reqwest::header::ETAG], etag);
        assert_eq!(
            cached.headers()[reqwest::header::CACHE_CONTROL],
            "private, no-cache"
        );
        for headers in [&headers, cached.headers()] {
            assert_credential_vary(headers);
        }
        assert!(cached.bytes().await?.is_empty());
        if first_etag.is_none() {
            first_etag = Some(etag);
        }
    }
    Ok(())
}

fn assert_credential_vary(headers: &reqwest::header::HeaderMap) {
    let vary: Vec<_> = headers
        .get_all(reqwest::header::VARY)
        .iter()
        .flat_map(|value| value.to_str().unwrap().split(',').map(str::trim))
        .collect();
    for credential in ["Authorization", "Cookie", "Golem-Token"] {
        assert!(
            vary.iter()
                .any(|name| name.eq_ignore_ascii_case(credential)),
            "missing Vary: {credential}"
        );
    }
}

/// Signs `subject` in once through the provider with a cookie login, and returns the session
/// cookie. Each later request with this cookie carries the same caller record.
async fn cookie_sign_in(
    context: &PkceContext,
    agent: &str,
    subject: &str,
) -> anyhow::Result<String> {
    context.fixture.set_subject(subject);
    let protected = context
        .gateway
        .base_url
        .join(&format!("/principal-agent/{agent}/authed-principal"))?;
    let start = context.gateway.client.get(protected).send().await?;
    assert_eq!(start.status(), reqwest::StatusCode::FOUND);
    let provider_url = Url::parse(start.headers()[reqwest::header::LOCATION].to_str()?)?;
    let provider = OidcFixture::client_without_redirects()
        .get(provider_url)
        .send()
        .await?;
    let callback = Url::parse(provider.headers()[reqwest::header::LOCATION].to_str()?)?;
    let callback = context
        .gateway
        .client
        .get(gateway_url(context, &callback)?)
        .send()
        .await?;
    assert_eq!(callback.status(), reqwest::StatusCode::FOUND);
    Ok(callback.headers()[reqwest::header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .unwrap()
        .to_owned())
}

/// Sends one counting write with an `Idempotency-Key`, with the session `cookie` or as an
/// anonymous caller. Returns the invocation that the receipt names and the count that the agent
/// returned.
async fn keyed_count(
    context: &PkceContext,
    path: &str,
    cookie: Option<&str>,
    key: &str,
) -> anyhow::Result<(golem_common::model::InvocationId, Value)> {
    let mut request = context
        .gateway
        .client
        .post(context.gateway.base_url.join(path)?)
        .header("Idempotency-Key", key);
    if let Some(cookie) = cookie {
        request = request.header(reqwest::header::COOKIE, cookie);
    }
    let response = request.send().await?;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let invocation = super::assert_invocation_receipt(&context.gateway, &response).await?;
    let count: Value = response.json().await?;
    Ok((invocation.id(), count))
}

/// A retry through an HTTP route with the same `Idempotency-Key` reaches the first invocation only
/// for the same signed-in caller. Each user signs in once, and the session keeps the caller's
/// record, so a retry in that session is the same request. Another user with the same key gets an
/// invocation of its own, and the key of an anonymous caller is ignored, so each anonymous request
/// runs.
#[test]
#[timeout("180s")]
async fn a_route_retry_reaches_the_first_call_only_for_the_same_signed_in_caller(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let context = context(deps, true).await?;
    let agent = format!("retry-{}", uuid::Uuid::new_v4());
    let authed = format!("/principal-agent/{agent}/authed-increment");
    let anonymous = format!("/principal-agent/{agent}/increment");
    let key = "the-same-key";
    let alice = cookie_sign_in(&context, &agent, "alice").await?;
    let bob = cookie_sign_in(&context, &agent, "bob").await?;

    let (alice_first, count) = keyed_count(&context, &authed, Some(&alice), key).await?;
    assert_eq!(count, 1.0);
    let (alice_retry, count) = keyed_count(&context, &authed, Some(&alice), key).await?;
    assert_eq!(alice_retry, alice_first);
    assert_eq!(count, 1.0, "the retry of alice must not run again");

    let (bob_first, count) = keyed_count(&context, &authed, Some(&bob), key).await?;
    assert_ne!(bob_first, alice_first);
    assert_eq!(count, 2.0, "bob's key is not alice's key");
    let (bob_retry, count) = keyed_count(&context, &authed, Some(&bob), key).await?;
    assert_eq!(bob_retry, bob_first);
    assert_eq!(count, 2.0, "the retry of bob must not run again");

    let (anonymous_first, count) = keyed_count(&context, &anonymous, None, key).await?;
    assert_eq!(count, 3.0);
    let (anonymous_again, count) = keyed_count(&context, &anonymous, None, key).await?;
    assert_ne!(anonymous_again, anonymous_first);
    assert_eq!(count, 4.0, "an anonymous caller's key is ignored");

    Ok(())
}

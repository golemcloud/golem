// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

use super::assert_varies_on_credentials;
use crate::custom_api::http_test_context::HttpTestContext;
use golem_client::api::RegistryServiceClient;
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
use reqwest::header::{
    ACCESS_CONTROL_ALLOW_ORIGIN, CACHE_CONTROL, CONTENT_TYPE, COOKIE, ETAG, HeaderValue,
    IF_NONE_MATCH, LOCATION, ORIGIN, PRAGMA, SET_COOKIE,
};
use reqwest::{RequestBuilder, Response, StatusCode};
use serde_json::Value;
use std::sync::{Arc, Mutex};
use test_r::{inherit_test_dep, test, timeout};
use url::Url;

inherit_test_dep!(EnvBasedTestDependencies);

const FRONTEND_ORIGIN: &str = "https://frontend.example";
const FRONTEND_REDIRECT: &str = "https://frontend.example/callback?existing=1";
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
const FRONTEND_STATE: &str = "frontend-state";
const PKCE_PRINCIPAL_PATH: &str = "/principal-agent/pkce-user/authed-principal";
const PKCE_READONLY_PATH: &str = "/principal-agent/pkce-user/authed-readonly";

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
    let gateway = HttpTestContext::builder("golem_it_agent_sdk_ts", "golem-it:agent-sdk-ts")
        .agent_with(
            "PrincipalAgent",
            HttpApiDeploymentAgentOptions {
                security: Some(HttpApiDeploymentAgentSecurity::SecurityScheme(
                    SecuritySchemeAgentSecurity {
                        security_scheme: SecuritySchemeName("pkce-fixture".into()),
                    },
                )),
            },
        )
        .before_component(move |user, env_id, domain| async move {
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
        })
        .build(deps)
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

/// The URL in the `Location` header of `response`. Panics when the header is missing.
fn location(response: &Response) -> anyhow::Result<Url> {
    Ok(Url::parse(response.headers()[LOCATION].to_str()?)?)
}

/// The value of the query parameter `name` of `url`. Panics when it is missing.
fn query_value(url: &Url, name: &str) -> String {
    url.query_pairs()
        .find(|(key, _)| key == name)
        .unwrap_or_else(|| panic!("missing query parameter {name} in {url}"))
        .1
        .into_owned()
}

fn assert_cache_control(response: &Response, value: &str) {
    assert_eq!(response.headers()[CACHE_CONTROL], value);
}

impl PkceContext {
    /// The PKCE authorization URL of the scheme for the frontend redirect and `state`.
    fn authorize_url(&self, state: &str) -> anyhow::Result<Url> {
        let mut authorize = self
            .gateway
            .base_url
            .join(&pkce_authorization_path(&self.scheme_id))?;
        authorize
            .query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("redirect_uri", FRONTEND_REDIRECT)
            .append_pair("state", state)
            .append_pair("code_challenge", CHALLENGE)
            .append_pair("code_challenge_method", "S256");
        Ok(authorize)
    }

    /// Follows the redirect of `start` to the OIDC provider, without following the provider's
    /// own redirect. Does not check the status.
    async fn follow_provider(&self, start: &Response) -> anyhow::Result<Response> {
        Ok(OidcFixture::client_without_redirects()
            .get(location(start)?)
            .send()
            .await?)
    }

    /// A form-encoded request to the PKCE token endpoint that exchanges `code`.
    fn token_request(&self, code: &str) -> anyhow::Result<RequestBuilder> {
        Ok(self
            .gateway
            .client
            .post(
                self.gateway
                    .base_url
                    .join(&pkce_token_path(&self.scheme_id))?,
            )
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(token_body(code)))
    }

    /// Runs the PKCE flow with `state` for the current fixture subject and returns the access
    /// token.
    async fn access_token(&self, state: &str) -> anyhow::Result<String> {
        let start = self
            .gateway
            .client
            .get(self.authorize_url(state)?)
            .send()
            .await?;
        assert_eq!(start.status(), StatusCode::FOUND);
        let provider = self.follow_provider(&start).await?;
        assert_eq!(provider.status(), StatusCode::TEMPORARY_REDIRECT);
        let callback = self
            .gateway
            .client
            .get(gateway_url(self, &location(&provider)?)?)
            .send()
            .await?;
        assert_eq!(callback.status(), StatusCode::FOUND);
        let code = query_value(&location(&callback)?, "code");
        let token = self.token_request(&code)?.send().await?;
        assert_eq!(token.status(), StatusCode::OK);
        let token: Value = token.json().await?;
        Ok(token["access_token"].as_str().unwrap().to_string())
    }
}

#[test]
#[timeout("180s")]
async fn authorization_code_pkce_full_flow(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let context = context(deps, false).await?;
    let code = obtain_code(&context).await?;
    let bearer = exchange_code(&context, &code).await?;
    let readonly_etag = call_protected_routes(&context, &bearer).await?;
    revalidate_with_the_bearer(&context, &bearer, &readonly_etag).await?;
    replay_the_code(&context, &code).await?;
    drop(context.fixture);
    Ok(())
}

/// Runs the authorization and the callback, checks that the callback works only once, and
/// returns the code that the callback gives to the frontend.
async fn obtain_code(context: &PkceContext) -> anyhow::Result<String> {
    let start = context
        .gateway
        .client
        .get(context.authorize_url(FRONTEND_STATE)?)
        .send()
        .await?;
    assert_eq!(start.status(), StatusCode::FOUND);
    assert!(start.headers().get(SET_COOKIE).is_none());

    let provider = context.follow_provider(&start).await?;
    assert_eq!(provider.status(), StatusCode::TEMPORARY_REDIRECT);
    let callback_url = gateway_url(context, &location(&provider)?)?;
    let callback = context
        .gateway
        .client
        .get(callback_url.clone())
        .send()
        .await?;
    assert_eq!(callback.status(), StatusCode::FOUND);
    assert_cache_control(&callback, "private, no-store");
    assert!(callback.headers().get(SET_COOKIE).is_none());
    let frontend = location(&callback)?;
    assert_eq!(frontend.origin().ascii_serialization(), FRONTEND_ORIGIN);
    assert_eq!(query_value(&frontend, "state"), FRONTEND_STATE);
    let code = query_value(&frontend, "code");
    let callback_replay = context.gateway.client.get(callback_url).send().await?;
    assert_eq!(callback_replay.status(), StatusCode::BAD_REQUEST);
    Ok(code)
}

/// Exchanges `code` from the frontend origin and returns the access token.
async fn exchange_code(context: &PkceContext, code: &str) -> anyhow::Result<String> {
    let token = context
        .token_request(code)?
        .header(ORIGIN, FRONTEND_ORIGIN)
        .send()
        .await?;
    assert_eq!(token.status(), StatusCode::OK);
    assert_cache_control(&token, "private, no-store");
    assert_eq!(token.headers()[PRAGMA], "no-cache");
    assert_eq!(
        token.headers()[ACCESS_CONTROL_ALLOW_ORIGIN],
        FRONTEND_ORIGIN
    );
    assert!(token.headers().get(SET_COOKIE).is_none());
    let token: Value = token.json().await?;
    Ok(token["access_token"].as_str().unwrap().to_string())
}

/// Calls the protected routes without and with the bearer, and returns the ETag of the
/// read-only route.
async fn call_protected_routes(context: &PkceContext, bearer: &str) -> anyhow::Result<HeaderValue> {
    let unauthorized = context.gateway.get(PKCE_PRINCIPAL_PATH).send().await?;
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    assert_cache_control(&unauthorized, "no-cache");
    let authenticated = context
        .gateway
        .get(PKCE_PRINCIPAL_PATH)
        .bearer_auth(bearer)
        .send()
        .await?;
    assert_eq!(authenticated.status(), StatusCode::OK);
    assert_cache_control(&authenticated, "private, no-cache");
    let principal: Value = authenticated.json().await?;
    assert_eq!(principal["value"]["kind"], "user");
    assert_eq!(principal["value"]["ref"]["subject"], "fixture-user");
    assert!(
        !principal.to_string().contains("fixture-user@example.com"),
        "the email must not be part of the caller's reference: {principal}"
    );

    let readonly = context
        .gateway
        .get(PKCE_READONLY_PATH)
        .bearer_auth(bearer)
        .send()
        .await?;
    assert_eq!(readonly.status(), StatusCode::OK);
    assert_cache_control(&readonly, "private, no-cache");
    let etag = readonly.headers()[ETAG].clone();
    assert_eq!(readonly.json::<String>().await?, "pkce-user");
    Ok(etag)
}

async fn revalidate_with_the_bearer(
    context: &PkceContext,
    bearer: &str,
    etag: &HeaderValue,
) -> anyhow::Result<()> {
    let denied = context
        .gateway
        .get(PKCE_READONLY_PATH)
        .bearer_auth("invalid-credential")
        .header(IF_NONE_MATCH, etag)
        .send()
        .await?;
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    let cached = context
        .gateway
        .get(PKCE_READONLY_PATH)
        .bearer_auth(bearer)
        .header(IF_NONE_MATCH, etag)
        .send()
        .await?;
    assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
    assert_cache_control(&cached, "private, no-cache");
    assert_eq!(cached.headers()[ETAG], etag);
    assert!(cached.bytes().await?.is_empty());
    Ok(())
}

async fn replay_the_code(context: &PkceContext, code: &str) -> anyhow::Result<()> {
    let replay = context.token_request(code)?.send().await?;
    assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
    assert_cache_control(&replay, "no-store");
    assert_eq!(replay.headers()[PRAGMA], "no-cache");
    Ok(())
}

#[test]
#[timeout("180s")]
async fn authorization_code_pkce_rejects_a_token_with_an_invalid_signature(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let context = context(deps, false).await?;
    let rejected_start = context
        .gateway
        .client
        .get(context.authorize_url(FRONTEND_STATE)?)
        .send()
        .await?;
    let provider = context.follow_provider(&rejected_start).await?;
    let callback = location(&provider)?;
    context
        .fixture
        .fail_next_token(OidcTokenFailure::InvalidSignature);
    let rejected = context
        .gateway
        .client
        .get(gateway_url(&context, &callback)?)
        .send()
        .await?;
    assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
    assert!(rejected.headers().get(LOCATION).is_none());
    drop(context.fixture);
    Ok(())
}

#[test]
#[timeout("180s")]
async fn cookie_callback_credentials_are_private_and_not_stored(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let context = context(deps, true).await?;
    let protected = "/principal-agent/cookie-user/authed-principal";
    let start = context.gateway.get(protected).send().await?;
    assert_eq!(start.status(), StatusCode::FOUND);
    let provider = context.follow_provider(&start).await?;
    let callback = context
        .gateway
        .client
        .get(gateway_url(&context, &location(&provider)?)?)
        .send()
        .await?;
    assert_eq!(callback.status(), StatusCode::FOUND);
    assert_cache_control(&callback, "private, no-store");
    let cookie = callback.headers()[SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .unwrap();
    let authenticated = context
        .gateway
        .get(protected)
        .header(COOKIE, cookie)
        .send()
        .await?;
    assert_eq!(authenticated.status(), StatusCode::OK);
    assert_cache_control(&authenticated, "private, no-cache");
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
    let path = "/principal-agent/principal-switch/authed-readonly-principal";
    let mut first_etag = None;
    for subject in ["alice", "bob"] {
        context.fixture.set_subject(subject);
        let bearer = context.access_token(subject).await?;

        if let Some(first_etag) = &first_etag {
            // Alice's validator names Alice as the caller, so it never revalidates
            // Bob's request: Bob gets his own body under his own validator.
            let cross_principal = context
                .gateway
                .get(path)
                .bearer_auth(&bearer)
                .header(IF_NONE_MATCH, first_etag)
                .send()
                .await?;
            assert_eq!(cross_principal.status(), StatusCode::OK);
            assert_ne!(cross_principal.headers()[ETAG], *first_etag);
            assert_varies_on_credentials(
                cross_principal.headers(),
                &format!("the cross-principal read of {subject}"),
            );
            assert_eq!(
                cross_principal.json::<Value>().await?["value"]["ref"]["subject"],
                subject
            );
        }

        // A cache must select a different variant for the new Authorization value,
        // rather than revalidating Alice's body using Bob's valid credential.
        let response = context
            .gateway
            .get(path)
            .bearer_auth(&bearer)
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_cache_control(&response, "private, no-cache");
        let etag = response.headers()[ETAG].clone();
        let headers = response.headers().clone();
        assert_eq!(
            response.json::<Value>().await?["value"]["ref"]["subject"],
            subject
        );
        let cached = context
            .gateway
            .get(path)
            .bearer_auth(&bearer)
            .header(IF_NONE_MATCH, &etag)
            .send()
            .await?;
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(cached.headers()[ETAG], etag);
        assert_cache_control(&cached, "private, no-cache");
        assert_varies_on_credentials(&headers, &format!("the read of {subject}"));
        assert_varies_on_credentials(cached.headers(), &format!("the revalidation of {subject}"));
        assert!(cached.bytes().await?.is_empty());
        if first_etag.is_none() {
            first_etag = Some(etag);
        }
    }
    Ok(())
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

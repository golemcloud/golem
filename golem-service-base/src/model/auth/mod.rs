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

pub mod audit;
mod compatibility;
#[cfg(test)]
mod compatibility_tests;
#[cfg(test)]
mod tests;

pub mod denial;
mod self_target;
pub mod surface;
pub mod tool_invocation;

pub use compatibility::{CompatibilityAuthorizer, decide_with_todays_checks};
pub use self_target::RefuseSelfTarget;

use async_trait::async_trait;
use axum::http::header;
use golem_common::SafeDisplay;
use golem_common::base_model::api::error_code::AUTH_UNAUTHORIZED;
use golem_common::base_model::error::ErrorBody;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::auth::{AccountRole, TokenId, TokenSecret};
use golem_common::model::authority::{AuthorizationRequest, Decision, Scope, Target};
use golem_common::model::card::{
    CardAlgebraError, DelegationSurface, EffectiveSurface, PermissionTarget, RequestAuthority,
};
use golem_common::model::plan::PlanId;
use headers::Cookie as HCookie;
use headers::HeaderMapExt;
use poem::{Endpoint, EndpointExt, IntoEndpoint, IntoResponse, Request};
use poem_openapi::SecurityScheme;
use poem_openapi::auth::{ApiKey, Bearer};
use std::collections::BTreeSet;
use std::str::FromStr;
use std::sync::LazyLock;

pub const COOKIE_KEY: &str = "GOLEM_SESSION";
static EMPTY_ACCOUNT_ROLES: LazyLock<BTreeSet<AccountRole>> = LazyLock::new(BTreeSet::new);

#[derive(SecurityScheme)]
#[oai(rename = "Token", ty = "bearer", checker = "bearer_checker")]
pub struct GolemBearer(TokenSecret);

#[derive(SecurityScheme)]
#[oai(
    rename = "Cookie",
    ty = "api_key",
    key_in = "cookie",
    key_name = "GOLEM_SESSION",
    checker = "cookie_checker"
)]
pub struct GolemCookie(TokenSecret);

async fn bearer_checker(_: &Request, bearer: Bearer) -> Option<TokenSecret> {
    TokenSecret::from_str(&bearer.token).ok()
}

/// The response to a request without usable credentials. It is the same response that the
/// services give to a well-formed token that no account owns.
fn could_not_authenticate() -> poem::Response {
    poem::web::Json(ErrorBody {
        code: AUTH_UNAUTHORIZED.to_string(),
        error: "Could not authenticate user using token".to_string(),
        cause: None,
    })
    .with_status(http::StatusCode::UNAUTHORIZED)
    .into_response()
}

/// Answers every failure of the OpenAPI security schemes with the JSON 401 of
/// `could_not_authenticate`. poem-openapi reports a missing, unparseable or malformed credential
/// as its own `AuthorizationError`, whose default response has a plain-text body.
pub fn with_json_auth_errors(
    endpoint: impl IntoEndpoint,
) -> impl Endpoint<Output = poem::Response> {
    endpoint
        .into_endpoint()
        .catch_error(|_: poem_openapi::error::AuthorizationError| async {
            could_not_authenticate()
        })
}

async fn cookie_checker(_: &Request, cookie: ApiKey) -> Option<TokenSecret> {
    TokenSecret::from_str(&cookie.key).ok()
}

#[derive(SecurityScheme)]
pub enum GolemSecurityScheme {
    Cookie(GolemCookie),
    Bearer(GolemBearer),
}

impl GolemSecurityScheme {
    pub fn secret(self) -> TokenSecret {
        Into::<TokenSecret>::into(self)
    }

    pub fn from_header_map(
        header_map: &header::HeaderMap,
    ) -> Result<GolemSecurityScheme, &'static str> {
        if let Some(auth_bearer) =
            header_map.typed_get::<headers::Authorization<headers::authorization::Bearer>>()
        {
            return TokenSecret::from_str(auth_bearer.token())
                .map(|token| GolemSecurityScheme::Bearer(GolemBearer(token)))
                .map_err(|_| "Invalid Bearer token");
        };

        if let Some(cookie_header) = header_map.typed_get::<HCookie>()
            && let Some(session_id) = cookie_header.get(COOKIE_KEY)
        {
            return TokenSecret::from_str(session_id)
                .map(|token| GolemSecurityScheme::Cookie(GolemCookie(token)))
                .map_err(|_| "Invalid session ID");
        }

        Err("Authentication failed")
    }
}

impl From<GolemSecurityScheme> for TokenSecret {
    fn from(scheme: GolemSecurityScheme) -> Self {
        match scheme {
            GolemSecurityScheme::Bearer(bearer) => bearer.0,
            GolemSecurityScheme::Cookie(cookie) => cookie.0,
        }
    }
}

impl AsRef<TokenSecret> for GolemSecurityScheme {
    fn as_ref(&self) -> &TokenSecret {
        match self {
            GolemSecurityScheme::Bearer(bearer) => &bearer.0,
            GolemSecurityScheme::Cookie(cookie) => &cookie.0,
        }
    }
}

// For use in non-openapi handlers
// Needs to be wrapped due to conflicting auto trait impls of inner type
pub struct WrappedGolemSecuritySchema(pub GolemSecurityScheme);

impl<'a> poem::FromRequest<'a> for WrappedGolemSecuritySchema {
    async fn from_request(req: &'a Request, body: &mut poem::RequestBody) -> poem::Result<Self> {
        use poem::web::cookie::CookieJar;
        use poem::web::headers::{Authorization, HeaderMapExt, authorization::Bearer as BearerWeb};

        fn extract_bearer_token(req: &Request) -> Option<GolemSecurityScheme> {
            req.headers()
                .typed_get::<Authorization<BearerWeb>>()
                .and_then(|Authorization(bearer)| TokenSecret::from_str(bearer.token()).ok())
                .map(|token| GolemSecurityScheme::Bearer(GolemBearer(token)))
        }

        fn extract_cookie_token(cookie_jar: &CookieJar) -> Option<GolemSecurityScheme> {
            cookie_jar
                .get(COOKIE_KEY)
                .and_then(|cookie| TokenSecret::from_str(cookie.value_str()).ok())
                .map(|token| GolemSecurityScheme::Cookie(GolemCookie(token)))
        }

        let cookie_jar = <&CookieJar>::from_request(req, body).await.map_err(|e| {
            tracing::info!("Failed to extract cookie jar: {e}");
            e
        })?;

        let result = extract_bearer_token(req)
            .or_else(|| extract_cookie_token(cookie_jar))
            .ok_or_else(|| {
                tracing::info!("No valid token or cookie present, returning error");
                poem::Error::from_response(could_not_authenticate())
            })?;

        Ok(WrappedGolemSecuritySchema(result))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AuthorizationError {
    #[error("The system-only action {0} is not allowed")]
    SystemOnlyActionNotAllowed(String),
    /// The message names no owner, account or resource of the target: a 1.6 target holds the
    /// account and the names of the owner (5.3 Rule 21). For a host resource it names the class
    /// and the verb, which the agent sent in its own call (`denial::denied_permission_message`).
    /// `Debug` keeps the target, and the services' check logs it at `info`.
    #[error("{}", denial::denied_permission_message(.0))]
    PermissionNotAllowed(Box<PermissionTarget>),
    /// The message names neither the target nor the evaluation error, whose text can hold an
    /// account. `Debug` keeps both, and the services' check logs them at `warn`.
    #[error("{}", denial::FORBIDDEN_MESSAGE)]
    PermissionEvaluationFailed {
        target: Box<PermissionTarget>,
        error: CardAlgebraError,
    },
    #[error("The action {0} requires an auth context with cards")]
    AuthContextHasNoCards(String),
    #[error("The audit record of this operation cannot be written; retry after {} seconds", .0.retry_after.as_secs())]
    AuditUnavailable(audit::AuditUnavailable),
    /// An agent asked to delete, revert or crash itself through a management surface
    /// ([`Denial::SelfTarget`](golem_common::model::authority::Denial::SelfTarget)). No grant
    /// removes it, so it is a bad request, never a `403`.
    #[error("{}", denial::SELF_TARGET_MESSAGE)]
    SelfTarget,
}

impl AuthorizationError {
    /// `hidden()` for a denial that the caller answers as something else, such as "not found".
    /// An allowed operation whose audit record cannot be written is not a denial: it stays this
    /// error, so that the client gets a retryable answer. A self-target refusal stays this error
    /// too: the caller is the target, so the answer hides nothing from it.
    pub fn hide_denial<E: From<AuthorizationError>>(self, hidden: impl FnOnce() -> E) -> E {
        match self {
            Self::AuditUnavailable(_) | Self::SelfTarget => self.into(),
            _ => hidden(),
        }
    }
}

/// No message names the owner, an account or the resource of a permission target (5.3 Rule 21),
/// so the safe text is the message.
impl SafeDisplay for AuthorizationError {
    fn to_safe_string(&self) -> String {
        self.to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UserAuthCtx {
    pub account_id: AccountId,
    pub account_email: AccountEmail,
    pub account_plan_id: PlanId,
    pub account_roles: BTreeSet<AccountRole>,
    pub effective_surface: EffectiveSurface,
    pub delegation_surface: Option<DelegationSurface>,
    /// The token that authenticated the request, when a token did.
    pub authenticated_by: Option<TokenId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
/// AuthCtx for systems or agents that do requests on behalf of users.
/// A bit more limited in what they can execute, but can be constructed
/// without any data lookups
pub struct AgentAuthCtx {
    pub account_id: AccountId,
    pub account_email: AccountEmail,
    pub effective_surface: EffectiveSurface,
    pub delegation_surface: Option<DelegationSurface>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
/// AuthCtx for admin users impersonating another account via the /v1/admin/impersonate API.
/// Access checks (ownership, visibility) run as the target account, including its roles.
/// Audit writes (created_by) record the admin's account ID.
pub struct AdminImpersonationAuthCtx {
    pub admin_account_id: AccountId,
    pub target_account_id: AccountId,
    pub target_account_email: AccountEmail,
    pub target_account_roles: BTreeSet<AccountRole>,
    pub target_account_plan_id: PlanId,
    pub effective_surface: EffectiveSurface,
    pub delegation_surface: Option<DelegationSurface>,
    /// The token that authenticated the request, when a token did.
    pub authenticated_by: Option<TokenId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AuthCtx {
    System,
    User(UserAuthCtx),
    Agent(AgentAuthCtx),
    AdminImpersonation(AdminImpersonationAuthCtx),
}

/// The one decision call. Every entry point and every host function asks it before any effect,
/// and turns a denial into a response only with the renderer of its surface.
#[async_trait]
pub trait Authorizer: Send + Sync {
    /// Allows the operation only when every part is allowed. A denial is the denial of the first
    /// part that fails, in the catalog's order. An error inside the evaluation denies; it never
    /// allows.
    async fn decide(&self, request: &AuthorizationRequest) -> Decision;

    /// Keeps the targets that the request may see and drops the rest silently. The request's
    /// operation is a listing, and each target is decided as its row operation
    /// (`Operation::row`): `view-agent` for an agent listing, `read-invocation` for an invocation
    /// listing. A target that the row operation refuses is dropped.
    async fn filter(&self, request: &AuthorizationRequest, targets: Vec<Target>) -> Vec<Target>;

    /// Before a listing: the owners that the request's class and verb grants cover. It may be
    /// wider than the final answer, never narrower; `filter` decides each row.
    async fn scope(&self, request: &AuthorizationRequest) -> Scope;
}

/// A shared authorizer answers as the authorizer it shares, so a service can hold one behind an
/// `Arc` and still audit it with `DecisionAudit::authorizer`.
#[async_trait]
impl<A: Authorizer + ?Sized> Authorizer for std::sync::Arc<A> {
    async fn decide(&self, request: &AuthorizationRequest) -> Decision {
        (**self).decide(request).await
    }

    async fn filter(&self, request: &AuthorizationRequest, targets: Vec<Target>) -> Vec<Target> {
        (**self).filter(request, targets).await
    }

    async fn scope(&self, request: &AuthorizationRequest) -> Scope {
        (**self).scope(request).await
    }
}

// Note: Basic visibility of resources is enforced in the repo. Use this to check permissions to modify resource / access restricted resources.
// To support defense-in-depth everything in here should be cheap -- avoid async / fetching data.
//
// The patterns for authorizing actions should be:
// - getting a resource: fetch resource + parent information (either through joins in the repo for non-environment or explicitly for environment case) (404 here) -> check auth using parent information (404 here)
// - listing a resource: fetch parent information explicitly (using rules in (1), so always 404 here) -> check auth using parent information (403 here)
// - creating a new resource: fetch parent information explicitly (using rules in (1), so always 404 here) -> check auth (403 here) -> create resource
// - update/delete a resource -> fetch resource + parent information (using rules in (1), so always 404 here)) + do auth using parent information (403 here)
impl AuthCtx {
    /// Get the sytem AuthCtx for system initiated action
    pub fn system() -> AuthCtx {
        AuthCtx::System
    }

    /// The caller scope of the idempotency keys of a request with this authority, where
    /// `caller` is the caller that the entry point built for the request: the scope of the
    /// caller's original principal. The authority alone never gives a scope, so a request
    /// without a known original caller has none, and its keys never deduplicate.
    ///
    /// An admin that acts as another account has a scope of its own, because the request
    /// records the other account as its caller.
    ///
    /// `caller` must come from the verified authority of the request, never from a field that
    /// the client sends: the scope decides whose invocation a key finds.
    pub fn idempotency_scope(
        &self,
        caller: &golem_common::model::caller::Caller,
    ) -> Option<golem_common::model::IdempotencyScope> {
        use golem_common::model::IdempotencyScope;

        match self {
            Self::AdminImpersonation(ctx) => {
                IdempotencyScope::admin_impersonation(ctx.admin_account_id, caller)
            }
            Self::System | Self::User(_) | Self::Agent(_) => IdempotencyScope::of(caller),
        }
    }

    /// The digest of the permissions of this request, for the keys of cached results.
    pub fn request_authority(&self) -> RequestAuthority {
        match self {
            Self::System => RequestAuthority::system(),
            Self::User(ctx) => ctx.effective_surface.request_authority(),
            Self::Agent(ctx) => ctx.effective_surface.request_authority(),
            Self::AdminImpersonation(ctx) => ctx.effective_surface.request_authority(),
        }
    }

    pub fn agent_with_effective_surface(
        account_id: AccountId,
        account_email: AccountEmail,
        effective_surface: EffectiveSurface,
    ) -> AuthCtx {
        AuthCtx::Agent(AgentAuthCtx {
            account_id,
            account_email,
            effective_surface,
            delegation_surface: None,
        })
    }

    pub fn agent_with_permission_surfaces(
        account_id: AccountId,
        account_email: AccountEmail,
        effective_surface: EffectiveSurface,
        delegation_surface: DelegationSurface,
    ) -> AuthCtx {
        AuthCtx::Agent(AgentAuthCtx {
            account_id,
            account_email,
            effective_surface,
            delegation_surface: Some(delegation_surface),
        })
    }

    pub fn admin_impersonation(
        admin_account_id: AccountId,
        target_account_id: AccountId,
        target_account_email: AccountEmail,
        target_account_roles: BTreeSet<AccountRole>,
        target_account_plan_id: PlanId,
        effective_surface: EffectiveSurface,
    ) -> AuthCtx {
        AuthCtx::AdminImpersonation(AdminImpersonationAuthCtx {
            admin_account_id,
            target_account_id,
            target_account_email,
            target_account_roles,
            target_account_plan_id,
            effective_surface,
            delegation_surface: None,
            authenticated_by: None,
        })
    }

    pub fn is_system(&self) -> bool {
        matches!(self, AuthCtx::System)
    }

    pub fn authorize_system_only(
        &self,
        action: impl Into<String>,
    ) -> Result<(), AuthorizationError> {
        if self.is_system() {
            Ok(())
        } else {
            Err(AuthorizationError::SystemOnlyActionNotAllowed(
                action.into(),
            ))
        }
    }

    /// The account ID recorded in audit fields (created_by).
    /// For admin impersonation this is the admin's account, not the target.
    pub fn actor_account_id(&self) -> AccountId {
        match self {
            Self::System => AccountId::SYSTEM,
            Self::User(user) => user.account_id,
            Self::Agent(user) => user.account_id,
            Self::AdminImpersonation(ctx) => ctx.admin_account_id,
        }
    }

    /// The account ID used for access and visibility checks.
    /// For admin impersonation this is the target account, giving the admin
    /// the same view as the impersonated user.
    pub fn access_account_id(&self) -> AccountId {
        match self {
            Self::System => AccountId::SYSTEM,
            Self::User(user) => user.account_id,
            Self::Agent(user) => user.account_id,
            Self::AdminImpersonation(ctx) => ctx.target_account_id,
        }
    }

    pub fn access_account_email(&self) -> Option<&AccountEmail> {
        match self {
            Self::User(user) => Some(&user.account_email),
            Self::Agent(agent) => Some(&agent.account_email),
            Self::AdminImpersonation(ctx) => Some(&ctx.target_account_email),
            Self::System => None,
        }
    }

    /// Returns the access account ID.
    ///
    /// Prefer calling `actor_account_id()` for audit writes or `access_account_id()` for
    /// visibility/ownership checks explicitly. This method exists for call sites that have
    /// not yet been migrated.
    pub fn account_id(&self) -> AccountId {
        self.access_account_id()
    }

    pub fn account_roles(&self) -> &BTreeSet<AccountRole> {
        match self {
            Self::System => &EMPTY_ACCOUNT_ROLES,
            Self::User(user) => &user.account_roles,
            Self::Agent(_) => &EMPTY_ACCOUNT_ROLES,
            Self::AdminImpersonation(ctx) => &ctx.target_account_roles,
        }
    }

    /// The token that authenticated the request, when a token did.
    pub fn authenticated_by(&self) -> Option<TokenId> {
        match self {
            Self::System | Self::Agent(_) => None,
            Self::User(user) => user.authenticated_by,
            Self::AdminImpersonation(ctx) => ctx.authenticated_by,
        }
    }

    pub fn authorize_permission(
        &self,
        target: &PermissionTarget,
    ) -> Result<(), AuthorizationError> {
        match self {
            Self::System => Ok(()),
            Self::User(user) => {
                authorize_effective_surface_permission(&user.effective_surface, target)
            }
            Self::AdminImpersonation(ctx) => {
                authorize_effective_surface_permission(&ctx.effective_surface, target)
            }
            Self::Agent(agent) => {
                authorize_effective_surface_permission(&agent.effective_surface, target)
            }
        }
    }

    pub fn delegation_surface_for_card_derivation(
        &self,
        action: impl Into<String>,
    ) -> Result<&DelegationSurface, AuthorizationError> {
        let surface = match self {
            Self::System => None,
            Self::User(user) => user.delegation_surface.as_ref(),
            Self::Agent(agent) => agent.delegation_surface.as_ref(),
            Self::AdminImpersonation(ctx) => ctx.delegation_surface.as_ref(),
        };
        surface.ok_or_else(|| AuthorizationError::AuthContextHasNoCards(action.into()))
    }
}

fn authorize_effective_surface_permission(
    effective_surface: &EffectiveSurface,
    target: &PermissionTarget,
) -> Result<(), AuthorizationError> {
    if effective_surface.authorize(target).map_err(|error| {
        tracing::warn!(
            permission = ?target,
            error = ?error,
            "Failed to evaluate a permission"
        );
        AuthorizationError::PermissionEvaluationFailed {
            target: Box::new(target.clone()),
            error,
        }
    })? {
        Ok(())
    } else {
        tracing::info!(permission = ?target, "Permission denied");
        Err(AuthorizationError::PermissionNotAllowed(Box::new(
            target.clone(),
        )))
    }
}

#[cfg(test)]
mod invocation_scope_tests {
    use super::*;
    use golem_common::model::IdempotencyScope;
    use golem_common::model::caller::{AccountAuthentication, AccountPrincipal, Caller, Principal};
    use test_r::test;
    use uuid::Uuid;

    #[test]
    fn the_idempotency_scope_comes_from_the_caller_and_not_from_the_authority() {
        let account = AccountId(Uuid::from_u128(10));
        let target = AccountId(Uuid::from_u128(11));
        let surface = EffectiveSurface {
            source_card_ids: Vec::new(),
            lower: Vec::new(),
            upper: Vec::new(),
        };
        let email = AccountEmail::new("caller@example.com".to_string());
        let user = AuthCtx::User(UserAuthCtx {
            account_id: account,
            account_email: email.clone(),
            account_plan_id: PlanId(Uuid::nil()),
            account_roles: BTreeSet::new(),
            effective_surface: surface.clone(),
            delegation_surface: None,
            authenticated_by: None,
        });
        let agent = AuthCtx::agent_with_effective_surface(account, email.clone(), surface.clone());
        let admin = AuthCtx::admin_impersonation(
            account,
            target,
            email,
            BTreeSet::new(),
            PlanId(Uuid::nil()),
            surface,
        );
        let caller = Caller::entry(Principal::Account(AccountPrincipal {
            issuer: "https://issuer.example".to_string(),
            account_id: target,
            authentication: AccountAuthentication::ApiToken,
        }));
        let of_the_caller = IdempotencyScope::of(&caller);
        assert!(of_the_caller.is_some());
        // The kind of authority is not part of the scope.
        for auth in [&AuthCtx::system(), &user, &agent] {
            assert_eq!(auth.idempotency_scope(&caller), of_the_caller);
        }
        // Without a known original caller there is no scope, whatever the authority is.
        for auth in [&AuthCtx::system(), &user, &agent, &admin] {
            assert_eq!(auth.idempotency_scope(&Caller::anonymous()), None);
        }
        // An admin that acts as the account never shares the keys of the account.
        assert_eq!(
            admin.idempotency_scope(&caller),
            IdempotencyScope::admin_impersonation(account, &caller)
        );
        assert_ne!(admin.idempotency_scope(&caller), of_the_caller);
    }
}

#[cfg(test)]
mod denial_log_tests {
    use super::*;
    use golem_common::model::card::owner::EmptyOwnerPattern;
    use golem_common::model::card::{
        ClassPermissionTarget, NetworkResourcePattern, NetworkVerb, PortPattern,
    };
    use std::sync::{Arc, Mutex};
    use test_r::test;

    #[derive(Clone, Default)]
    struct LogText(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for LogText {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A service log at the `info` level, as the deployments set it, keeps the line of a denial
    /// with its target. The subscriber needs no process-wide default: creating it rebuilds the
    /// interest of each callsite, also of a callsite that fired before on a thread without one.
    #[test]
    fn a_denial_is_logged_at_info_with_its_target() {
        let log = LogText::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || writer.clone())
            .finish();
        let surface = EffectiveSurface {
            source_card_ids: Vec::new(),
            lower: Vec::new(),
            upper: Vec::new(),
        };
        let target = PermissionTarget::Network(ClassPermissionTarget {
            owner: EmptyOwnerPattern,
            verb: Some(NetworkVerb::Connect),
            resource: NetworkResourcePattern::HostPort {
                host: "denied.example.com".to_string(),
                ports: PortPattern::Single(443),
            },
        });

        let result = tracing::subscriber::with_default(subscriber, || {
            authorize_effective_surface_permission(&surface, &target)
        });

        assert!(
            matches!(result, Err(AuthorizationError::PermissionNotAllowed(_))),
            "{result:?}"
        );
        let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert!(
            text.contains("Permission denied") && text.contains("denied.example.com"),
            "{text:?}"
        );
    }
}

#[cfg(test)]
mod test {
    use super::{
        COOKIE_KEY, GolemSecurityScheme, WrappedGolemSecuritySchema, with_json_auth_errors,
    };
    use http::StatusCode;
    use poem::{
        EndpointExt, Request,
        middleware::CookieJarManager,
        test::{TestClient, TestResponse},
        web::cookie::Cookie as PoemCookie,
    };
    use poem_openapi::{OpenApi, OpenApiService, payload::PlainText};
    use test_r::test;

    struct TestApi;

    #[OpenApi]
    impl TestApi {
        #[oai(path = "/test", method = "get")]
        async fn test(
            &self,
            _request: &Request,
            auth: GolemSecurityScheme,
        ) -> poem::Result<PlainText<String>> {
            Ok(handle_security_scheme(auth))
        }
    }

    #[poem::handler]
    fn handle(auth: WrappedGolemSecuritySchema) -> impl poem::IntoResponse {
        handle_security_scheme(auth.0)
    }

    fn handle_security_scheme(auth: GolemSecurityScheme) -> PlainText<String> {
        let prefix = match auth {
            GolemSecurityScheme::Bearer(_) => "bearer",
            GolemSecurityScheme::Cookie(_) => "cookie",
        };
        let value = auth.secret().into_secret();

        PlainText(format!("{prefix}: {value}"))
    }

    const VALID_UUID: &str = "0f1983af-993b-40ce-9f52-194c864d6aa3";

    async fn make_bearer_request<E: poem::Endpoint>(
        client: &TestClient<E>,
        auth: &str,
    ) -> TestResponse {
        client
            .get("/test")
            .typed_header(
                poem::web::headers::Authorization::bearer(auth).expect("Failed to create bearer"),
            )
            .send()
            .await
    }

    async fn make_cookie_request<E: poem::Endpoint>(
        client: &TestClient<E>,
        auth: &str,
    ) -> TestResponse {
        client
            .get("/test")
            .header(
                http::header::COOKIE,
                PoemCookie::new_with_str(COOKIE_KEY, auth).to_string(),
            )
            .send()
            .await
    }

    async fn make_both_request<E: poem::Endpoint>(
        client: &TestClient<E>,
        bearer: &str,
        cookie: &str,
    ) -> TestResponse {
        client
            .get("/test")
            .typed_header(
                poem::web::headers::Authorization::bearer(bearer).expect("Failed to create bearer"),
            )
            .header(
                http::header::COOKIE,
                PoemCookie::new_with_str(COOKIE_KEY, cookie).to_string(),
            )
            .send()
            .await
    }

    fn make_openapi() -> poem::Route {
        poem::Route::new().nest(
            "/",
            with_json_auth_errors(OpenApiService::new(TestApi, "test", "1.0")),
        )
    }

    fn make_non_openapi() -> poem::Route {
        let route = poem::Route::new()
            .at("/test", handle)
            .with(CookieJarManager::new());

        poem::Route::new().nest("/", route)
    }

    async fn bearer_valid_auth(api: poem::Route) {
        let client = TestClient::new(api);
        let response = make_bearer_request(&client, VALID_UUID).await;
        response.assert_status_is_ok();
        response.assert_text(format!("bearer: {VALID_UUID}")).await;
    }

    async fn cookie_valid_auth(api: poem::Route) {
        let client = TestClient::new(api);
        let response = make_cookie_request(&client, VALID_UUID).await;
        response.assert_status_is_ok();
        response.assert_text(format!("cookie: {VALID_UUID}")).await;
    }

    async fn assert_unauthorized(response: TestResponse) {
        response.assert_status(StatusCode::UNAUTHORIZED);
        response.assert_content_type("application/json; charset=utf-8");
        response
            .assert_json(serde_json::json!({
                "code": "AUTH_UNAUTHORIZED",
                "error": "Could not authenticate user using token",
            }))
            .await;
    }

    async fn no_auth(api: poem::Route) {
        let client = TestClient::new(api);
        assert_unauthorized(client.get("/test").send().await).await;
    }

    async fn malformed_bearer_auth(api: poem::Route) {
        let client = TestClient::new(api);
        assert_unauthorized(make_bearer_request(&client, "rotated-token").await).await;
    }

    async fn unparseable_authorization_header(api: poem::Route) {
        let client = TestClient::new(api);
        let response = client
            .get("/test")
            .header(http::header::AUTHORIZATION, format!("Basic {VALID_UUID}"))
            .send()
            .await;
        assert_unauthorized(response).await;
    }

    async fn malformed_cookie_only_auth(api: poem::Route) {
        let client = TestClient::new(api);
        assert_unauthorized(make_cookie_request(&client, "rotated-token").await).await;
    }

    async fn conflict_bearer_valid(api: poem::Route) {
        let client = TestClient::new(api);
        let response = make_both_request(&client, VALID_UUID, "invalid").await;
        response.assert_status_is_ok();
    }

    async fn conflict_cookie_valid(api: poem::Route) {
        let client = TestClient::new(api);
        let response = make_both_request(&client, "invalid", VALID_UUID).await;
        response.assert_status_is_ok();
    }

    async fn conflict_both_uuid_invalid_cookie_auth(api: poem::Route) {
        let client = TestClient::new(api);
        let other_uuid = uuid::Uuid::new_v4().to_string();
        let response = make_both_request(&client, VALID_UUID, other_uuid.as_str()).await;
        response.assert_status_is_ok();
    }

    async fn conflict_both_uuid_invalid_bearer_auth(api: poem::Route) {
        let client = TestClient::new(api);
        let other_uuid = uuid::Uuid::new_v4().to_string();
        let response = make_both_request(&client, other_uuid.as_str(), VALID_UUID).await;
        response.assert_status_is_ok();
    }

    // OpenAPI tests
    #[test]
    async fn bearer_valid_auth_openapi() {
        bearer_valid_auth(make_openapi()).await;
    }

    #[test]
    async fn cookie_valid_auth_openapi() {
        cookie_valid_auth(make_openapi()).await;
    }

    #[test]
    async fn no_auth_openapi() {
        no_auth(make_openapi()).await;
    }

    #[test]
    async fn malformed_bearer_auth_openapi() {
        malformed_bearer_auth(make_openapi()).await;
    }

    #[test]
    async fn unparseable_authorization_header_openapi() {
        unparseable_authorization_header(make_openapi()).await;
    }

    #[test]
    async fn malformed_cookie_only_auth_openapi() {
        malformed_cookie_only_auth(make_openapi()).await;
    }

    #[test]
    async fn conflict_bearer_valid_openapi() {
        conflict_bearer_valid(make_openapi()).await;
    }

    #[test]
    async fn conflict_cookie_valid_openapi() {
        conflict_cookie_valid(make_openapi()).await;
    }

    #[test]
    async fn conflict_both_uuid_invalid_cookie_auth_openapi() {
        conflict_both_uuid_invalid_cookie_auth(make_openapi()).await;
    }

    #[test]
    async fn conflict_both_uuid_invalid_bearer_auth_openapi() {
        conflict_both_uuid_invalid_bearer_auth(make_openapi()).await;
    }

    // Non-OpenAPI tests
    #[test]
    async fn bearer_valid_auth_non_openapi() {
        bearer_valid_auth(make_non_openapi()).await;
    }

    #[test]
    async fn cookie_valid_auth_non_openapi() {
        cookie_valid_auth(make_non_openapi()).await;
    }

    #[test]
    async fn no_auth_non_openapi() {
        no_auth(make_non_openapi()).await;
    }

    #[test]
    async fn malformed_bearer_auth_non_openapi() {
        malformed_bearer_auth(make_non_openapi()).await;
    }

    #[test]
    async fn unparseable_authorization_header_non_openapi() {
        unparseable_authorization_header(make_non_openapi()).await;
    }

    #[test]
    async fn malformed_cookie_only_auth_non_openapi() {
        malformed_cookie_only_auth(make_non_openapi()).await;
    }

    #[test]
    async fn conflict_bearer_valid_non_openapi() {
        conflict_bearer_valid(make_non_openapi()).await;
    }

    #[test]
    async fn conflict_cookie_valid_non_openapi() {
        conflict_cookie_valid(make_non_openapi()).await;
    }

    #[test]
    async fn conflict_both_uuid_invalid_cookie_auth_non_openapi() {
        conflict_both_uuid_invalid_cookie_auth(make_non_openapi()).await;
    }

    #[test]
    async fn conflict_both_uuid_invalid_bearer_auth_non_openapi() {
        conflict_both_uuid_invalid_bearer_auth(make_non_openapi()).await;
    }
}

mod protobuf {
    use super::{
        AdminImpersonationAuthCtx, AgentAuthCtx, AuthCtx, AuthorizationError, UserAuthCtx,
    };
    use applying::Apply;
    use golem_common::model::account::AccountEmail;
    use golem_common::model::auth::{AccountRole, TokenId};
    use golem_common::model::card::{
        CardId, DelegationSurface, EffectiveSurface, GrantSurface, PermissionTarget,
    };

    fn deserialize_effective_surface(
        value: golem_api_grpc::proto::golem::auth::AuthEffectiveSurface,
    ) -> Result<EffectiveSurface, String> {
        Ok(EffectiveSurface {
            source_card_ids: value
                .source_card_ids
                .into_iter()
                .map(|id| CardId(id.into()))
                .collect(),
            lower: deserialize_grant_surfaces(value.lower)?,
            upper: deserialize_grant_surfaces(value.upper)?,
        })
    }

    fn serialize_effective_surface(
        value: EffectiveSurface,
    ) -> golem_api_grpc::proto::golem::auth::AuthEffectiveSurface {
        golem_api_grpc::proto::golem::auth::AuthEffectiveSurface {
            source_card_ids: value
                .source_card_ids
                .into_iter()
                .map(|id| id.0.into())
                .collect(),
            lower: serialize_grant_surfaces(value.lower),
            upper: serialize_grant_surfaces(value.upper),
        }
    }

    fn serialize_grant_surfaces(
        surfaces: Vec<GrantSurface>,
    ) -> Vec<golem_api_grpc::proto::golem::auth::AuthGrantSurface> {
        surfaces
            .into_iter()
            .map(
                |surface| golem_api_grpc::proto::golem::auth::AuthGrantSurface {
                    positive: serialize_permission_targets(surface.positive),
                    negative: serialize_permission_targets(surface.negative),
                },
            )
            .collect()
    }

    fn deserialize_grant_surfaces(
        values: Vec<golem_api_grpc::proto::golem::auth::AuthGrantSurface>,
    ) -> Result<Vec<GrantSurface>, String> {
        values
            .into_iter()
            .map(|surface| {
                Ok(GrantSurface {
                    positive: deserialize_permission_targets(surface.positive)?,
                    negative: deserialize_permission_targets(surface.negative)?,
                })
            })
            .collect()
    }

    fn serialize_permission_targets(patterns: Vec<PermissionTarget>) -> Vec<Vec<u8>> {
        patterns
            .into_iter()
            .map(|pattern| {
                desert_rust::serialize_to_byte_vec(&pattern)
                    .expect("PermissionTarget Desert serialization failed")
            })
            .collect()
    }

    fn deserialize_permission_targets(
        values: Vec<Vec<u8>>,
    ) -> Result<Vec<PermissionTarget>, String> {
        values
            .into_iter()
            .map(|value| {
                desert_rust::deserialize(&value)
                    .map_err(|err| format!("invalid permission target: {err}"))
            })
            .collect()
    }

    fn deserialize_delegation_surface(
        value: Option<Vec<u8>>,
    ) -> Result<Option<DelegationSurface>, String> {
        value
            .map(|value| {
                desert_rust::deserialize(&value)
                    .map_err(|err| format!("invalid delegation surface: {err}"))
            })
            .transpose()
    }

    fn serialize_delegation_surface(value: Option<DelegationSurface>) -> Option<Vec<u8>> {
        value.map(|value| {
            desert_rust::serialize_to_byte_vec(&value)
                .expect("DelegationSurface Desert serialization failed")
        })
    }

    impl TryFrom<golem_api_grpc::proto::golem::auth::UserAuthCtx> for UserAuthCtx {
        type Error = String;
        fn try_from(
            value: golem_api_grpc::proto::golem::auth::UserAuthCtx,
        ) -> Result<Self, Self::Error> {
            let account_roles = value
                .account_roles()
                .map(AccountRole::try_from)
                .collect::<Result<_, _>>()?;
            let effective_surface = value
                .effective_surface
                .ok_or_else(|| "missing effective_surface".to_string())
                .and_then(deserialize_effective_surface)?;

            Ok(Self {
                account_roles,
                account_id: value.account_id.ok_or("missing account id")?.try_into()?,
                account_email: AccountEmail::new(value.account_email),
                account_plan_id: value.plan_id.ok_or("missing plan id")?.try_into()?,
                effective_surface,
                delegation_surface: deserialize_delegation_surface(value.delegation_surface)?,
                authenticated_by: value.authenticated_by.map(|id| TokenId(id.into())),
            })
        }
    }

    impl From<UserAuthCtx> for golem_api_grpc::proto::golem::auth::UserAuthCtx {
        fn from(value: UserAuthCtx) -> Self {
            Self {
                account_id: Some(value.account_id.into()),
                account_email: value.account_email.into_inner(),
                plan_id: Some(value.account_plan_id.into()),
                account_roles: value
                    .account_roles
                    .into_iter()
                    .map(|ar| golem_api_grpc::proto::golem::auth::AccountRole::from(ar).into())
                    .collect(),
                effective_surface: Some(serialize_effective_surface(value.effective_surface)),
                delegation_surface: serialize_delegation_surface(value.delegation_surface),
                authenticated_by: value.authenticated_by.map(|id| id.0.into()),
            }
        }
    }

    impl TryFrom<golem_api_grpc::proto::golem::auth::AgentAuthCtx> for AgentAuthCtx {
        type Error = String;
        fn try_from(
            value: golem_api_grpc::proto::golem::auth::AgentAuthCtx,
        ) -> Result<Self, Self::Error> {
            Ok(Self {
                account_id: value.account_id.ok_or("missing account id")?.try_into()?,
                account_email: AccountEmail::new(value.account_email.clone()),
                effective_surface: value
                    .effective_surface
                    .ok_or("missing effective_surface")?
                    .apply(deserialize_effective_surface)?,
                delegation_surface: deserialize_delegation_surface(value.delegation_surface)?,
            })
        }
    }

    impl From<AgentAuthCtx> for golem_api_grpc::proto::golem::auth::AgentAuthCtx {
        fn from(value: AgentAuthCtx) -> Self {
            Self {
                account_id: Some(value.account_id.into()),
                account_email: value.account_email.into_inner(),
                effective_surface: Some(serialize_effective_surface(value.effective_surface)),
                delegation_surface: serialize_delegation_surface(value.delegation_surface),
            }
        }
    }

    impl TryFrom<golem_api_grpc::proto::golem::auth::AdminImpersonationAuthCtx>
        for AdminImpersonationAuthCtx
    {
        type Error = String;
        fn try_from(
            value: golem_api_grpc::proto::golem::auth::AdminImpersonationAuthCtx,
        ) -> Result<Self, Self::Error> {
            let target_account_roles = value
                .target_account_roles
                .into_iter()
                .map(|r| {
                    golem_api_grpc::proto::golem::auth::AccountRole::try_from(r)
                        .map_err(|_| "invalid account role".to_string())
                        .and_then(AccountRole::try_from)
                })
                .collect::<Result<_, _>>()?;
            let effective_surface = value
                .effective_surface
                .ok_or_else(|| "missing effective_surface".to_string())
                .and_then(deserialize_effective_surface)?;

            Ok(Self {
                admin_account_id: value
                    .admin_account_id
                    .ok_or("missing admin_account_id")?
                    .try_into()?,
                target_account_id: value
                    .target_account_id
                    .ok_or("missing target_account_id")?
                    .try_into()?,
                target_account_email: AccountEmail::new(value.target_account_email),
                target_account_roles,
                target_account_plan_id: value
                    .target_account_plan_id
                    .ok_or("missing target_account_plan_id")?
                    .try_into()?,
                effective_surface,
                delegation_surface: deserialize_delegation_surface(value.delegation_surface)?,
                authenticated_by: value.authenticated_by.map(|id| TokenId(id.into())),
            })
        }
    }

    impl From<AdminImpersonationAuthCtx>
        for golem_api_grpc::proto::golem::auth::AdminImpersonationAuthCtx
    {
        fn from(value: AdminImpersonationAuthCtx) -> Self {
            Self {
                admin_account_id: Some(value.admin_account_id.into()),
                target_account_id: Some(value.target_account_id.into()),
                target_account_email: value.target_account_email.into_inner(),
                target_account_roles: value
                    .target_account_roles
                    .into_iter()
                    .map(|r| golem_api_grpc::proto::golem::auth::AccountRole::from(r).into())
                    .collect(),
                target_account_plan_id: Some(value.target_account_plan_id.into()),
                effective_surface: Some(serialize_effective_surface(value.effective_surface)),
                delegation_surface: serialize_delegation_surface(value.delegation_surface),
                authenticated_by: value.authenticated_by.map(|id| id.0.into()),
            }
        }
    }

    impl TryFrom<golem_api_grpc::proto::golem::auth::AuthCtx> for AuthCtx {
        type Error = String;
        fn try_from(
            value: golem_api_grpc::proto::golem::auth::AuthCtx,
        ) -> Result<Self, Self::Error> {
            match value.value {
                Some(golem_api_grpc::proto::golem::auth::auth_ctx::Value::System(_)) => {
                    Ok(AuthCtx::System)
                }
                Some(golem_api_grpc::proto::golem::auth::auth_ctx::Value::User(user)) => {
                    Ok(AuthCtx::User(user.try_into()?))
                }
                Some(golem_api_grpc::proto::golem::auth::auth_ctx::Value::Agent(agent)) => {
                    Ok(AuthCtx::Agent(agent.try_into()?))
                }
                Some(golem_api_grpc::proto::golem::auth::auth_ctx::Value::AdminImpersonation(
                    ctx,
                )) => Ok(AuthCtx::AdminImpersonation(ctx.try_into()?)),
                None => Err("No auth_ctx value present".to_string()),
            }
        }
    }

    impl From<AuthCtx> for golem_api_grpc::proto::golem::auth::AuthCtx {
        fn from(value: AuthCtx) -> Self {
            match value {
                AuthCtx::System => Self {
                    value: Some(golem_api_grpc::proto::golem::auth::auth_ctx::Value::System(
                        golem_schema::proto::golem::common::Empty {},
                    )),
                },
                AuthCtx::User(user) => Self {
                    value: Some(golem_api_grpc::proto::golem::auth::auth_ctx::Value::User(
                        user.into(),
                    )),
                },
                AuthCtx::Agent(impersonated_user) => Self {
                    value: Some(golem_api_grpc::proto::golem::auth::auth_ctx::Value::Agent(
                        impersonated_user.into(),
                    )),
                },
                AuthCtx::AdminImpersonation(ctx) => Self {
                    value: Some(
                        golem_api_grpc::proto::golem::auth::auth_ctx::Value::AdminImpersonation(
                            ctx.into(),
                        ),
                    ),
                },
            }
        }
    }

    impl From<AuthorizationError> for golem_api_grpc::proto::golem::worker::v1::AgentError {
        fn from(error: AuthorizationError) -> Self {
            Self {
                error: Some(error.into()),
            }
        }
    }

    impl From<AuthorizationError> for golem_api_grpc::proto::golem::worker::v1::agent_error::Error {
        fn from(error: AuthorizationError) -> Self {
            use golem_api_grpc::proto::golem::common::ErrorBody;

            Self::Unauthorized(ErrorBody {
                error: error.to_string(),
                code: golem_common::base_model::api::error_code::AUTH_UNAUTHORIZED.to_string(),
            })
        }
    }
}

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

//! Consent and refresh of OAuth-backed secrets.

use super::account_usage::AccountUsageService;
use super::account_usage::error::AccountUsageError;
use super::agent_secret::{AgentSecretError, AgentSecretService};
use super::oauth_flow::{
    CallbackRejection, IssuedTokens, OAuthCallback, issued_tokens, state_hash,
};
use super::registry_change_notifier::{RegistryChangeNotifier, RequiresNotificationSignalExt};
use crate::config::OAuthSecretsConfig;
use crate::repo::agent_secret::AgentSecretRepo;
use crate::repo::model::agent_secrets::AgentSecretRepoError;
use crate::repo::model::oauth_secret::{OAuthSecretConsent, OAuthSecretGrant, OAuthSecretToken};
use crate::repo::oauth_secret::OAuthSecretRepo;
use futures::FutureExt;
use futures::future::BoxFuture;
use golem_common::model::account::AccountId;
use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretRevision, CanonicalAgentSecretPath, OAuthDefinition,
    OAuthSecretStatus, SecretDestination, SecretDestinationScheme,
};
use golem_common::model::environment::EnvironmentId;
use golem_common::schema::schema_value::SchemaValue;
use golem_common::{SafeDisplay, error_forwarding};
use golem_mcp_import::oauth::{self, AuthorizationServer, OAuthClient};
use golem_mcp_import::transport::sender::{AddressCheck, HttpClient, HttpPolicy, HttpSender};
use golem_mcp_import::transport::{HttpSend, TransportError};
use golem_service_base::model::agent_secret::{AgentSecret, AgentSecretOAuth, OAuthSecretRefusal};
use golem_service_base::model::auth::{AuthCtx, AuthorizationError};
use golem_service_base::volume::connection::{ConnectionPolicy, check_address};
use jiff::Timestamp;
use oauth2::{PkceCodeVerifier, RefreshToken};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing::Instrument;
use url::Url;
use uuid::Uuid;

const STATE_CONTEXT: &str = "golem secret OAuth callback state";
const CONSENT_LIFETIME: jiff::SignedDuration = jiff::SignedDuration::from_mins(10);
/// How long a refresh keeps trying to save its result.
const SAVE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum OAuthSecretError {
    #[error("Secret {0} is not OAuth-backed")]
    NotOAuth(CanonicalAgentSecretPath),
    #[error("The OAuth definition or grant of the secret changed; try again")]
    Changed,
    #[error("Invalid, expired, or already used OAuth callback")]
    InvalidCallback,
    #[error("OAuth consent was denied")]
    ConsentDenied,
    #[error("The secret needs a new OAuth consent")]
    ConsentRequired,
    #[error("The OAuth client secret {0} does not exist or has no usable string value")]
    ClientSecretUnavailable(CanonicalAgentSecretPath),
    #[error("The destinations of the OAuth client secret {0} do not include the token endpoint")]
    ClientSecretDestination(CanonicalAgentSecretPath),
    #[error(transparent)]
    Secret(#[from] AgentSecretError),
    #[error(transparent)]
    AccountUsage(#[from] AccountUsageError),
    #[error("The OAuth request failed: {}", describe(.0))]
    Transport(#[from] TransportError),
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

error_forwarding!(OAuthSecretError, AgentSecretRepoError);

/// The text of a transport error names MCP, which has no part in a secret.
fn describe(error: &TransportError) -> String {
    match error {
        TransportError::Configuration(message)
        | TransportError::InvalidInput(message)
        | TransportError::Protocol(message) => message.clone(),
        TransportError::Denied => {
            "the address of the authorization server is not allowed".to_string()
        }
        TransportError::NotSent(reason) => format!("it was not sent, because {reason}"),
        TransportError::Unreachable => "the authorization server cannot be reached".to_string(),
        TransportError::Network => {
            "the connection to the authorization server was lost".to_string()
        }
        TransportError::Timeout => "it timed out".to_string(),
        TransportError::OAuthGrantRejected => {
            "the authorization server rejected the grant".to_string()
        }
        TransportError::HttpStatus(status) | TransportError::AuthorizationRequired(status) => {
            format!("the authorization server answered with HTTP status {status}")
        }
        TransportError::Limit(name) => format!("the {name} limit is exceeded"),
        _ => "the authorization server gave an unexpected answer".to_string(),
    }
}

impl From<AuthorizationError> for OAuthSecretError {
    fn from(error: AuthorizationError) -> Self {
        Self::Secret(error.into())
    }
}

impl From<CallbackRejection> for OAuthSecretError {
    fn from(rejection: CallbackRejection) -> Self {
        match rejection {
            CallbackRejection::Issuer(error) => error.into(),
            CallbackRejection::ConsentDenied => Self::ConsentDenied,
            CallbackRejection::Invalid => Self::InvalidCallback,
        }
    }
}

impl SafeDisplay for OAuthSecretError {
    fn to_safe_string(&self) -> String {
        match self {
            Self::InternalError(_) => "Internal error".into(),
            Self::Secret(error) => error.to_safe_string(),
            Self::AccountUsage(error) => error.to_safe_string(),
            _ => self.to_string(),
        }
    }
}

impl OAuthSecretError {
    /// Internal errors stay errors, because repeating the read can help.
    fn into_refusal(self) -> Result<OAuthSecretRefusal, Self> {
        match self {
            Self::InternalError(_) | Self::Secret(AgentSecretError::InternalError(_)) => Err(self),
            Self::ConsentRequired | Self::Transport(TransportError::OAuthGrantRejected) => {
                Ok(OAuthSecretRefusal::ConsentPending)
            }
            _ => Ok(OAuthSecretRefusal::TokenEndpoint),
        }
    }
}

/// Admits the requests of the OAuth flow. The operator chose the server in the definition, so a
/// refresh needs no network permission of the agent that caused it. The installation restricts
/// the addresses instead. The environment owner's account pays for the requests.
pub struct OAuthSecretHttpPolicy {
    owner: AccountId,
    usage: Arc<AccountUsageService>,
}

impl HttpPolicy for OAuthSecretHttpPolicy {
    type Error = OAuthSecretError;

    async fn admit(&mut self, _target: &http::Uri) -> Result<(), Self::Error> {
        self.usage.record_http_call(self.owner).await?;
        Ok(())
    }
}

/// The token request runs in its own task, so the task and its caller share the sender.
type SharedSender<S> = Arc<Mutex<S>>;

struct ClientSecret {
    path: CanonicalAgentSecretPath,
    value: String,
    destinations: Vec<SecretDestination>,
}

pub struct OAuthSecretService {
    secrets: Arc<AgentSecretService>,
    secret_repo: Arc<dyn AgentSecretRepo>,
    oauth_repo: Arc<dyn OAuthSecretRepo>,
    usage: Arc<AccountUsageService>,
    registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
    limits: oauth::Limits,
    allowed_addresses: AddressCheck,
    #[cfg(test)]
    trusted_certificate: std::sync::RwLock<Option<reqwest::Certificate>>,
}

impl OAuthSecretService {
    pub fn new(
        secrets: Arc<AgentSecretService>,
        secret_repo: Arc<dyn AgentSecretRepo>,
        oauth_repo: Arc<dyn OAuthSecretRepo>,
        usage: Arc<AccountUsageService>,
        registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
        limits: oauth::Limits,
        config: &OAuthSecretsConfig,
    ) -> Self {
        let policy = ConnectionPolicy {
            allowed_private_ranges: config.allowed_private_ranges.clone().into(),
            allow_loopback: config.allow_loopback,
            ..ConnectionPolicy::new(Box::new([]))
        };
        Self {
            secrets,
            secret_repo,
            oauth_repo,
            usage,
            registry_change_notifier,
            limits,
            // The port matters only for protected endpoints, which this policy does not have.
            allowed_addresses: Arc::new(move |ip| {
                check_address(&policy, SocketAddr::new(ip, 0), &[], &[]).is_ok()
            }),
            #[cfg(test)]
            trusted_certificate: std::sync::RwLock::new(None),
        }
    }

    #[cfg(test)]
    pub(crate) fn trust_certificate(&self, certificate: reqwest::Certificate) {
        *self.trusted_certificate.write().unwrap() = Some(certificate);
    }

    fn sender(&self, owner: AccountId) -> SharedSender<HttpSender<OAuthSecretHttpPolicy>> {
        let policy = OAuthSecretHttpPolicy {
            owner,
            usage: self.usage.clone(),
        };
        #[cfg(test)]
        let certificate = self.trusted_certificate.read().unwrap().clone();
        #[cfg(not(test))]
        let certificate = None;
        let client = HttpClient::with_new_connections(
            self.connect_timeout(),
            self.allowed_addresses.clone(),
            certificate,
        );
        Arc::new(Mutex::new(client.sender(policy)))
    }

    fn connect_timeout(&self) -> Duration {
        self.limits.timeout / 4
    }

    /// Starts a consent and returns the URL where the operator gives it. A working grant stays
    /// in use until the consent completes.
    pub async fn authorize(
        self: &Arc<Self>,
        id: AgentSecretId,
        redirect_url: &str,
        auth: &AuthCtx,
    ) -> Result<Url, OAuthSecretError> {
        let (secret, owner) = self.secrets.get_for_update(id, auth).await?;
        self.begin(&secret, redirect_url, auth, self.sender(owner))
            .await
    }

    async fn begin<S>(
        self: &Arc<Self>,
        secret: &AgentSecret,
        redirect_url: &str,
        auth: &AuthCtx,
        sender: SharedSender<S>,
    ) -> Result<Url, OAuthSecretError>
    where
        S: HttpSend<Error = OAuthSecretError> + Send + 'static,
    {
        let state = self
            .oauth_repo
            .load(secret.id.0)
            .await?
            .ok_or_else(|| OAuthSecretError::NotOAuth(secret.path.clone()))?;
        let definition = &state.definition;
        oauth::callback_url(redirect_url)?;
        let client_secret = self
            .client_secret(secret.environment_id, definition, self.deadline(), &sender)
            .await?;
        let server = oauth::discover_server(
            &mut *sender.lock().await,
            &definition.authorization_server,
            self.limits,
        )
        .await?;
        let client = client(
            &server,
            definition,
            client_secret.as_ref(),
            Some(redirect_url),
        )?;
        let request = client.authorize(&definition.scopes)?;
        let started = self
            .oauth_repo
            .begin_consent(
                secret.id.0,
                state.definition_id,
                state_hash(STATE_CONTEXT, request.state.secret()),
                (Timestamp::now() + CONSENT_LIFETIME).into(),
                OAuthSecretConsent {
                    authorized_by: auth.actor_account_id().0,
                    server: server.metadata().clone(),
                    scopes: definition.scopes.clone(),
                    redirect_url: redirect_url.to_string(),
                    pkce_verifier: request.verifier.secret().clone(),
                },
            )
            .await?;
        if !started {
            return Err(OAuthSecretError::Changed);
        }
        Ok(request.url)
    }

    /// Completes a consent with the callback that the operator received.
    pub async fn complete(
        self: &Arc<Self>,
        id: AgentSecretId,
        callback: OAuthCallback,
        auth: &AuthCtx,
    ) -> Result<AgentSecret, OAuthSecretError> {
        let (secret, owner) = self.secrets.get_for_update(id, auth).await?;
        self.exchange(&secret, callback, auth, self.sender(owner))
            .await?;
        self.reload(id).await
    }

    async fn exchange<S>(
        self: &Arc<Self>,
        secret: &AgentSecret,
        callback: OAuthCallback,
        auth: &AuthCtx,
        sender: SharedSender<S>,
    ) -> Result<(), OAuthSecretError>
    where
        S: HttpSend<Error = OAuthSecretError> + Send + 'static,
    {
        let id = secret.id.0;
        let state = self
            .oauth_repo
            .load(id)
            .await?
            .ok_or_else(|| OAuthSecretError::NotOAuth(secret.path.clone()))?;
        let definition = &state.definition;
        // The callback can be used only once, so everything that can fail earlier comes first.
        let client_secret = self
            .client_secret(secret.environment_id, definition, self.deadline(), &sender)
            .await?;
        let claim = self
            .oauth_repo
            .claim_consent(
                id,
                &state_hash(STATE_CONTEXT, &callback.state),
                Timestamp::now().into(),
            )
            .await?
            .ok_or(OAuthSecretError::InvalidCallback)?;
        let consent = claim.consent;
        let result = async {
            if consent.authorized_by != auth.actor_account_id().0 {
                return Err(OAuthSecretError::InvalidCallback);
            }
            let server =
                AuthorizationServer::validate(consent.server.clone(), &consent.server.issuer)?;
            let code = callback.code(&server)?;
            let client = client(
                &server,
                definition,
                client_secret.as_ref(),
                Some(&consent.redirect_url),
            )?;
            let issued_at = Timestamp::now();
            let response = client
                .exchange_code(
                    &mut *sender.lock().await,
                    code,
                    PkceCodeVerifier::new(consent.pkce_verifier.clone()),
                    callback.issuer.as_deref(),
                    self.limits,
                )
                .await?;
            let tokens = issued_tokens(response, issued_at, None, &consent.scopes)?;
            let (grant, token) = grant(tokens, consent.authorized_by, consent.server);
            // A disconnect, a new definition or a newer consent removed the claimed consent.
            if !self
                .oauth_repo
                .complete_consent(id, claim.consent_id, grant, token)
                .await?
                .signal_new_events_available(&self.registry_change_notifier)
            {
                return Err(OAuthSecretError::Changed);
            }
            Ok(())
        }
        .await;
        if result.is_err()
            && let Err(error) = self.oauth_repo.fail_consent(id, claim.consent_id).await
        {
            tracing::warn!(agent_secret_id = %secret.id, %error, "Failed to remove a used OAuth consent");
        }
        result
    }

    /// Ends the grant. No existing access token stays usable for live requests.
    pub async fn disconnect(
        &self,
        id: AgentSecretId,
        auth: &AuthCtx,
    ) -> Result<AgentSecret, OAuthSecretError> {
        let (secret, _) = self.secrets.get_for_update(id, auth).await?;
        if !self
            .oauth_repo
            .disconnect(id.0)
            .await?
            .signal_new_events_available(&self.registry_change_notifier)
        {
            return Err(OAuthSecretError::NotOAuth(secret.path));
        }
        self.reload(id).await
    }

    async fn reload(&self, id: AgentSecretId) -> Result<AgentSecret, OAuthSecretError> {
        let record = self.secret_repo.get_by_id(id.0).await?;
        let record = record.ok_or(AgentSecretError::AgentSecretNotFound(id))?;
        Ok(record.agent_secret.try_into()?)
    }

    /// Marks the access token of `revision` expired after a resource answered 401 to it. The
    /// next live read of the current revision refreshes it. `grant_generation` comes from the
    /// read that supplied the token, so a late report does not expire a refreshed token.
    pub async fn report_unauthorized(
        &self,
        id: AgentSecretId,
        revision: AgentSecretRevision,
        grant_generation: Uuid,
    ) -> Result<(), OAuthSecretError> {
        self.oauth_repo
            .report_unauthorized(
                id.0,
                revision.into(),
                grant_generation,
                Timestamp::now().into(),
            )
            .await?
            .signal_new_events_available(&self.registry_change_notifier);
        Ok(())
    }

    /// Reads the current revision for a new request, after refreshing an expired access token.
    /// A secret without a usable token carries a refusal instead of a value. Returns `None` when
    /// the secret or one of its parents is deleted. The caller has already decided that the
    /// request may use the secret.
    pub async fn current(
        self: &Arc<Self>,
        id: AgentSecretId,
    ) -> Result<Option<AgentSecret>, OAuthSecretError> {
        let Some(record) = self.secret_repo.get_by_id(id.0).await? else {
            return Ok(None);
        };
        let secret: AgentSecret = record.agent_secret.try_into()?;
        if secret.oauth.as_ref().is_none_or(has_usable_token) {
            return Ok(Some(secret));
        }
        let sender = self.sender(AccountId(record.owner_account_id));
        self.clone().usable(id, self.deadline(), sender).await
    }

    fn deadline(&self) -> Instant {
        Instant::now() + self.limits.timeout
    }

    /// Waiting for another caller's refresh and refreshing share `deadline`.
    fn usable<S>(
        self: Arc<Self>,
        id: AgentSecretId,
        deadline: Instant,
        sender: SharedSender<S>,
    ) -> BoxFuture<'static, Result<Option<AgentSecret>, OAuthSecretError>>
    where
        S: HttpSend<Error = OAuthSecretError> + Send + 'static,
    {
        async move {
            let mut backoff = Duration::from_millis(50);
            // Why this read's own refresh failed.
            let mut failure = None;
            loop {
                let Some(record) = self.secret_repo.get_by_id(id.0).await? else {
                    return Ok(None);
                };
                let mut secret: AgentSecret = record.agent_secret.try_into()?;
                let Some(oauth) = &mut secret.oauth else {
                    return Ok(Some(secret));
                };
                if has_usable_token(oauth) {
                    return Ok(Some(secret));
                }
                let refusal = match oauth.status {
                    OAuthSecretStatus::PendingConsent
                    | OAuthSecretStatus::ReauthorizationRequired
                    | OAuthSecretStatus::Disconnected => {
                        failure.unwrap_or(OAuthSecretRefusal::ConsentPending)
                    }
                    OAuthSecretStatus::Refreshing if self.is_abandoned(id).await? => {
                        OAuthSecretRefusal::ConsentPending
                    }
                    OAuthSecretStatus::Granted | OAuthSecretStatus::Refreshing
                        if failure.is_some() || Instant::now() >= deadline =>
                    {
                        failure.unwrap_or(OAuthSecretRefusal::TokenEndpoint)
                    }
                    OAuthSecretStatus::Refreshing => {
                        tokio::time::sleep_until(deadline.min(Instant::now() + backoff)).await;
                        backoff = (backoff * 2).min(Duration::from_secs(1));
                        continue;
                    }
                    OAuthSecretStatus::Granted => {
                        // The task continues when this read is cancelled. Otherwise the claim
                        // would stay open, and only a new consent could end it.
                        let refresh = self
                            .clone()
                            .refresh(id, secret.environment_id, deadline, sender.clone())
                            .in_current_span();
                        if let Err(error) =
                            tokio::spawn(refresh).await.map_err(anyhow::Error::from)?
                        {
                            tracing::warn!(
                                agent_secret_id = %id,
                                error = %error.to_safe_string(),
                                "Failed to refresh an OAuth-backed secret"
                            );
                            failure = Some(error.into_refusal()?);
                        }
                        continue;
                    }
                };
                oauth.refusal = Some(refusal);
                secret.secret_value = None;
                return Ok(Some(secret));
            }
        }
        .boxed()
    }

    /// Shows an operator that only a new consent helps after a crash during a refresh. The stored
    /// state does not change, because the holder of the claim may still save its result.
    pub async fn for_operator(
        &self,
        mut secret: AgentSecret,
    ) -> Result<AgentSecret, OAuthSecretError> {
        if let Some(oauth) = &mut secret.oauth
            && oauth.status == OAuthSecretStatus::Refreshing
            && self.is_abandoned(secret.id).await?
        {
            oauth.status = OAuthSecretStatus::ReauthorizationRequired;
        }
        Ok(secret)
    }

    /// Whether a crash left the refresh claim behind. The server may have consumed the refresh
    /// token, so nobody may take the claim over.
    async fn is_abandoned(&self, id: AgentSecretId) -> Result<bool, OAuthSecretError> {
        let longest = jiff::SignedDuration::try_from(self.limits.timeout + SAVE_TIMEOUT)
            .map_err(anyhow::Error::from)?;
        Ok(self
            .oauth_repo
            .load(id.0)
            .await?
            .and_then(|state| state.refresh_claimed_at)
            .is_some_and(|claimed_at| claimed_at + longest < Timestamp::now()))
    }

    /// Refreshes an expired access token once. `Ok` means that the secret must be read again:
    /// this call saved a token, or the state changed under it.
    async fn refresh<S>(
        self: Arc<Self>,
        id: AgentSecretId,
        environment_id: EnvironmentId,
        deadline: Instant,
        sender: SharedSender<S>,
    ) -> Result<(), OAuthSecretError>
    where
        S: HttpSend<Error = OAuthSecretError> + Send + 'static,
    {
        let Some(state) = self.oauth_repo.load(id.0).await? else {
            return Ok(());
        };
        if state.status != OAuthSecretStatus::Granted || !is_expired(state.access_expires_at) {
            return Ok(());
        }
        // The client secret can need a refresh too, which must not hold this claim open.
        let client_secret = self
            .client_secret(environment_id, &state.definition, deadline, &sender)
            .await?;
        let Some(claim) = self
            .oauth_repo
            .claim_refresh(id.0, state.generation, Timestamp::now().into())
            .await?
        else {
            return Ok(());
        };
        let generation = claim.generation;
        let grant = claim.grant;
        let Some(refresh_token) = grant.refresh_token.clone() else {
            self.end_grant(id, generation).await?;
            return Err(OAuthSecretError::ConsentRequired);
        };

        let prepared = AuthorizationServer::validate(grant.server.clone(), &grant.server.issuer)
            .map_err(OAuthSecretError::from)
            .and_then(|server| client(&server, &state.definition, client_secret.as_ref(), None))
            .and_then(|client| {
                let timeout = deadline.saturating_duration_since(Instant::now());
                // Otherwise this limit could end a connection attempt, and it would be unknown
                // whether the server received the refresh token. The sender needs at most twice
                // the connect timeout to connect: once to resolve the server and admit the
                // request, and once for the connection.
                if timeout <= 2 * self.connect_timeout() {
                    return Err(TransportError::Timeout.into());
                }
                Ok((client, timeout))
            });
        let (client, timeout) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                self.restore(id, generation).await?;
                return Err(error);
            }
        };

        let issued_at = Timestamp::now();
        let issued = client
            .refresh(
                &mut *sender.lock().await,
                &RefreshToken::new(refresh_token.clone()),
                oauth::Limits {
                    timeout,
                    ..self.limits
                },
            )
            .await
            .and_then(|response| {
                Ok(issued_tokens(
                    response,
                    issued_at,
                    Some(&refresh_token),
                    &grant.scopes,
                )?)
            });
        match issued {
            Ok(tokens) => {
                let (grant, token) = self::grant(tokens, grant.authorized_by, grant.server);
                self.save(id, generation, grant, token).await
            }
            // The server did not receive the request.
            Err(
                error @ (OAuthSecretError::AccountUsage(_)
                | OAuthSecretError::Transport(
                    TransportError::Denied
                    | TransportError::NotSent(_)
                    | TransportError::Unreachable,
                )),
            ) => {
                self.restore(id, generation).await?;
                Err(error)
            }
            Err(error) => {
                self.end_grant(id, generation).await?;
                Err(error)
            }
        }
    }

    async fn end_grant(&self, id: AgentSecretId, generation: Uuid) -> Result<(), OAuthSecretError> {
        self.oauth_repo
            .fail_refresh(id.0, generation)
            .await?
            .signal_new_events_available(&self.registry_change_notifier);
        Ok(())
    }

    /// Keeps a refresh token that the server did not receive.
    async fn restore(&self, id: AgentSecretId, generation: Uuid) -> Result<(), OAuthSecretError> {
        self.end_claim(id, || self.oauth_repo.restore_refresh(id.0, generation))
            .await?;
        Ok(())
    }

    async fn save(
        &self,
        id: AgentSecretId,
        generation: Uuid,
        grant: OAuthSecretGrant,
        token: OAuthSecretToken,
    ) -> Result<(), OAuthSecretError> {
        // A `false` result means that the state moved on, so the caller reads it.
        self.end_claim(id, || {
            self.oauth_repo
                .publish_refresh(id.0, generation, grant.clone(), token.clone())
        })
        .await?
        .signal_new_events_available(&self.registry_change_notifier);
        Ok(())
    }

    /// Repeats a write that ends a refresh claim while the database fails. A claim that stays
    /// open costs the grant, because nobody may take it over. Repeating a committed write changes
    /// nothing.
    async fn end_claim<T, F>(
        &self,
        id: AgentSecretId,
        mut write: impl FnMut() -> F,
    ) -> Result<T, AgentSecretRepoError>
    where
        F: Future<Output = Result<T, AgentSecretRepoError>>,
    {
        let deadline = Instant::now() + SAVE_TIMEOUT;
        let mut backoff = Duration::from_millis(50);
        loop {
            match write().await {
                Err(error) if Instant::now() + backoff < deadline => {
                    tracing::warn!(
                        agent_secret_id = %id,
                        %error,
                        "Failed to save the result of an OAuth token refresh, trying again"
                    );
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(1));
                }
                result => return result,
            }
        }
    }

    async fn client_secret<S>(
        self: &Arc<Self>,
        environment_id: EnvironmentId,
        definition: &OAuthDefinition,
        deadline: Instant,
        sender: &SharedSender<S>,
    ) -> Result<Option<ClientSecret>, OAuthSecretError>
    where
        S: HttpSend<Error = OAuthSecretError> + Send + 'static,
    {
        let Some(path) = definition
            .client_secret_path()
            .map_err(anyhow::Error::msg)?
        else {
            return Ok(None);
        };
        let secret = self
            .secret_repo
            .get_for_environment_and_path(environment_id.0, path.0.clone())
            .await?
            .map(AgentSecret::try_from)
            .transpose()?;
        let secret = match secret {
            Some(secret) if secret.oauth.is_some() => {
                self.clone()
                    .usable(secret.id, deadline, sender.clone())
                    .await?
            }
            secret => secret,
        };
        match secret {
            Some(AgentSecret {
                secret_value: Some(SchemaValue::String(value)),
                destinations,
                ..
            }) => Ok(Some(ClientSecret {
                path,
                value,
                destinations,
            })),
            _ => Err(OAuthSecretError::ClientSecretUnavailable(path)),
        }
    }
}

fn has_usable_token(oauth: &AgentSecretOAuth) -> bool {
    oauth.status == OAuthSecretStatus::Granted && !is_expired(oauth.access_expires_at)
}

fn is_expired(expires_at: Option<Timestamp>) -> bool {
    expires_at.is_some_and(|expiry| expiry <= Timestamp::now())
}

/// The client for a server, if its token endpoint may receive the client secret. Only a consent
/// needs the callback URL.
fn client(
    server: &AuthorizationServer,
    definition: &OAuthDefinition,
    client_secret: Option<&ClientSecret>,
    callback: Option<&str>,
) -> Result<OAuthClient, OAuthSecretError> {
    if let Some(secret) = client_secret {
        let endpoint = oauth::https_url(server.token_endpoint())?;
        let host = endpoint.host_str().unwrap_or_default();
        if !secret.destinations.iter().any(|destination| {
            destination.matches(SecretDestinationScheme::Https, host, endpoint.port())
        }) {
            return Err(OAuthSecretError::ClientSecretDestination(
                secret.path.clone(),
            ));
        }
    }
    Ok(server.client(
        &definition.client_id,
        client_secret.map(|secret| secret.value.as_str()),
        callback,
        &definition.resource,
    )?)
}

fn grant(
    tokens: IssuedTokens,
    authorized_by: Uuid,
    server: oauth::AuthorizationServerMetadata,
) -> (OAuthSecretGrant, OAuthSecretToken) {
    (
        OAuthSecretGrant {
            authorized_by,
            server,
            scopes: tokens.scopes,
            refresh_token: tokens.refresh_token,
        },
        OAuthSecretToken {
            access_token: tokens.access_token,
            expires_at: tokens.expires_at,
        },
    )
}

#[cfg(test)]
mod tests;

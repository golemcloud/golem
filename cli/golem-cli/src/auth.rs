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

use crate::command_handler::interactive::prompts_refused;
use crate::config::Config;
use crate::config::{
    AuthenticationConfig, AuthenticationConfigWithSource, AuthenticationSource,
    OAuth2AuthenticationConfig, OAuth2AuthenticationData,
};
use crate::error::LoginRequired;
use crate::error::service::{MapServiceError, ServiceError};
use crate::log::LogColorize;
use crate::log::{log_warn_action, logln, release_held_log};
use anyhow::{Context, bail};
use colored::Colorize;
use golem_client::Security;
use golem_client::api::{
    LoginClient, LoginClientLive, LoginPollOauth2WebflowError, MeClient, MeClientLive,
};
use golem_client::model::{
    OAuth2Provider, OAuth2WebflowData, OAuth2WebflowStart, OAuth2WebflowStartCli, Token,
    TokenWithSecret,
};
use golem_common::model::account::AccountId;
use golem_common::model::auth::TokenSecret;
use golem_common::model::login::OAuth2WebflowStateId;
use indoc::formatdoc;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use tracing::info;

tokio::task_local! {
    static ACTIVE_AUTH_PRESENTER: Arc<dyn AuthPresenter>;
}

#[async_trait::async_trait]
pub trait AuthPresenter: Send + Sync {
    async fn oauth2_started(&self, data: &OAuth2WebflowData);

    async fn oauth2_finished(&self);
}

struct CliAuthPresenter;

#[async_trait::async_trait]
impl AuthPresenter for CliAuthPresenter {
    async fn oauth2_started(&self, data: &OAuth2WebflowData) {
        inform_user(data);
    }

    async fn oauth2_finished(&self) {}
}

pub async fn with_auth_presenter<T>(
    presenter: Arc<dyn AuthPresenter>,
    future: impl Future<Output = T>,
) -> T {
    ACTIVE_AUTH_PRESENTER.scope(presenter, future).await
}

fn active_auth_presenter() -> Arc<dyn AuthPresenter> {
    ACTIVE_AUTH_PRESENTER
        .try_with(Clone::clone)
        .unwrap_or_else(|_| Arc::new(CliAuthPresenter))
}

#[derive(Clone, PartialEq, Debug)]
pub struct Authentication(pub TokenWithSecret);

impl Authentication {
    pub fn from_token_and_secret(token: Token, secret: TokenSecret) -> Self {
        Self(TokenWithSecret {
            id: token.id,
            secret,
            account_id: token.account_id,
            created_at: token.created_at,
            expires_at: token.expires_at,
        })
    }

    pub fn from_oauth2_config(auth: OAuth2AuthenticationData) -> Self {
        Self(TokenWithSecret {
            id: auth.id.into(),
            secret: TokenSecret::trusted(auth.secret.0.clone()),
            account_id: auth.account_id.into(),
            created_at: auth.created_at,
            expires_at: auth.expires_at,
        })
    }

    pub fn header(&self) -> String {
        format!("bearer {}", self.0.secret.secret())
    }

    pub fn account_id(&self) -> &AccountId {
        &self.0.account_id
    }
}

pub struct Auth {
    login_client: LoginClientLive,
}

impl Auth {
    pub fn new(login_client: LoginClientLive) -> Self {
        Self { login_client }
    }

    pub async fn authenticate(
        &self,
        token_override: Option<String>,
        auth_config: &AuthenticationConfigWithSource,
        config_dir: &Path,
    ) -> anyhow::Result<Authentication> {
        match token_override {
            Some(secret) => {
                let secret = TokenSecret::trusted(secret);
                Ok(Authentication::from_token_and_secret(
                    self.token_details(&secret).await?,
                    secret,
                ))
            }
            None => match &auth_config.authentication {
                AuthenticationConfig::Static(inner) => {
                    let secret = TokenSecret::trusted(inner.secret.0.clone());
                    Ok(Authentication::from_token_and_secret(
                        self.token_details(&secret).await?,
                        secret,
                    ))
                }
                AuthenticationConfig::OAuth2(inner) => {
                    if let Some(data) = &inner.data {
                        let authentication = Authentication::from_oauth2_config(data.clone());

                        match self.token_details(&authentication.0.secret).await {
                            Ok(_) => Ok(authentication),
                            Err(err) if err.is_auth_unauthorized() => {
                                log_warn_action(
                                    "Re-authenticating",
                                    "user, stored token is no longer valid",
                                );
                                self.oauth2(&auth_config.source, config_dir).await
                            }
                            Err(err) => Err(err.into()),
                        }
                    } else {
                        self.oauth2(&auth_config.source, config_dir).await
                    }
                }
            },
        }
    }

    fn save_auth(
        &self,
        token: TokenWithSecret,
        auth_source: &AuthenticationSource,
        config_dir: &Path,
    ) -> anyhow::Result<()> {
        match auth_source {
            AuthenticationSource::Profile(profile_name) => {
                let found = Config::update_profile(profile_name, config_dir, |profile| {
                    profile.auth = AuthenticationConfig::from_token_with_secret(token);
                })
                .with_context(|| format!("Failed to save auth token for profile {profile_name}"))?;
                if !found {
                    bail!(
                        "Can't find profile {} in config",
                        profile_name.0.log_color_highlight()
                    );
                }
            }
            AuthenticationSource::ApplicationEnvironment(app_env_id) => {
                Config::update_application_environment(app_env_id, config_dir, |config| {
                    config.auth = OAuth2AuthenticationConfig::from_token_with_secret(token);
                })
                .with_context(|| {
                    format!("Failed to save auth token for application environment: {app_env_id}")
                })?;
            }
        }

        Ok(())
    }

    async fn oauth2(
        &self,
        auth_source: &AuthenticationSource,
        config_dir: &Path,
    ) -> anyhow::Result<Authentication> {
        if prompts_refused() {
            bail!(LoginRequired {
                login: match auth_source {
                    AuthenticationSource::Profile(profile) => format!("profile {profile}"),
                    AuthenticationSource::ApplicationEnvironment(environment) => format!(
                        "environment {}/{}",
                        environment.application_name.0, environment.environment_name.0
                    ),
                },
            });
        }
        let data = self.start_oauth2().await?;
        let presenter = active_auth_presenter();
        presenter.oauth2_started(&data).await;
        let token = self.complete_oauth2(data.state).await;
        presenter.oauth2_finished().await;
        let token = token?;
        self.save_auth(token.clone(), auth_source, config_dir)?;
        Ok(Authentication(token))
    }

    async fn token_details(&self, token_secret: &TokenSecret) -> Result<Token, ServiceError> {
        info!("Getting token info");
        let mut context = self.login_client.context.clone();
        context.security_token = Security::Bearer(token_secret.secret().to_string());

        let client = MeClientLive { context };

        client.current_login_token().await.map_service_error()
    }

    async fn start_oauth2(&self) -> anyhow::Result<OAuth2WebflowData> {
        info!("Start OAuth2 workflow");
        Ok(self
            .login_client
            .start_oauth_2_webflow(&OAuth2WebflowStart::Cli(OAuth2WebflowStartCli {
                provider: OAuth2Provider::Github,
            }))
            .await
            .map_service_error()?)
    }

    async fn complete_oauth2(
        &self,
        state: OAuth2WebflowStateId,
    ) -> anyhow::Result<TokenWithSecret> {
        use tokio::time::{Duration, sleep};

        info!("Complete OAuth2 workflow");
        let mut attempts = 0;
        let max_attempts = 60;
        let delay = Duration::from_secs(1);

        loop {
            let status = self.login_client.poll_oauth_2_webflow(&state.0).await;
            match status {
                Ok(token) => return Ok(token),
                Err(err) => match err {
                    golem_client::Error::Item(LoginPollOauth2WebflowError::Error202(_)) => {
                        attempts += 1;
                        if attempts >= max_attempts {
                            bail!("OAuth2 workflow timeout")
                        }

                        sleep(delay).await;
                    }
                    _ => return Err(ServiceError::from(err).into()),
                },
            }
        }
    }
}

fn inform_user(data: &OAuth2WebflowData) {
    // The link has to be seen while the CLI waits for it to be used.
    release_held_log();
    let url = &data.url.underline();

    logln(formatdoc! {
        "
        ┌────────────────────────────────────────┐
        │       Authenticate with GitHub         │
        │                                        │
        │  Visit the following URL in a browser  │
        │                                        │
        └────────────────────────────────────────┘
        {url}
        ──────────────────────────────────────────
        "
    });

    logln("Waiting for authentication...");
}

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

//! The parts of the OAuth authorization code flow that MCP imports and OAuth-backed secrets share.

use golem_mcp_import::oauth::{self, AuthorizationServer};
use golem_mcp_import::transport::TransportError;
use jiff::Timestamp;
use oauth2::{AuthorizationCode, TokenResponse};

/// Values decoded once from the provider callback; descriptions are not retained.
pub struct OAuthCallback {
    pub state: String,
    pub issuer: Option<String>,
    pub code: Option<String>,
    pub error: Option<String>,
}

pub(crate) enum CallbackRejection {
    /// The callback comes from another authorization server.
    Issuer(TransportError),
    ConsentDenied,
    Invalid,
}

impl OAuthCallback {
    /// Returns the code after checking which server sent the callback.
    pub(crate) fn code(
        &self,
        server: &AuthorizationServer,
    ) -> Result<AuthorizationCode, CallbackRejection> {
        oauth::validate_callback_issuer(
            server.issuer(),
            server.requires_callback_issuer(),
            self.issuer.as_deref(),
        )
        .map_err(CallbackRejection::Issuer)?;
        match (&self.code, &self.error) {
            (Some(code), None) if !code.is_empty() => Ok(AuthorizationCode::new(code.clone())),
            (None, Some(_)) => Err(CallbackRejection::ConsentDenied),
            _ => Err(CallbackRejection::Invalid),
        }
    }
}

/// Only the hash of the callback state is stored. Each flow uses its own `context`.
pub(crate) fn state_hash(context: &str, state: &str) -> Vec<u8> {
    blake3::derive_key(context, state.as_bytes()).to_vec()
}

pub(crate) struct IssuedTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub scopes: Vec<String>,
    pub expires_at: Option<Timestamp>,
}

/// Reads a token response. A server may omit the refresh token and the scopes when they did not
/// change, so the previous ones are kept.
pub(crate) fn issued_tokens(
    response: oauth2::basic::BasicTokenResponse,
    issued_at: Timestamp,
    previous_refresh_token: Option<&str>,
    previous_scopes: &[String],
) -> Result<IssuedTokens, TransportError> {
    let expires_at = response
        .expires_in()
        .map(|duration| {
            jiff::SignedDuration::try_from(duration)
                .ok()
                .and_then(|duration| issued_at.checked_add(duration).ok())
                .ok_or_else(|| TransportError::Protocol("invalid OAuth token expiry".into()))
        })
        .transpose()?;
    if expires_at.is_some_and(|expiry| expiry <= Timestamp::now()) {
        return Err(TransportError::Protocol(
            "OAuth provider issued an expired token".into(),
        ));
    }
    Ok(IssuedTokens {
        access_token: response.access_token().secret().clone(),
        refresh_token: response
            .refresh_token()
            .map(|token| token.secret().clone())
            .or_else(|| previous_refresh_token.map(str::to_owned)),
        scopes: response
            .scopes()
            .map(|scopes| scopes.iter().map(|scope| scope.to_string()).collect())
            .unwrap_or_else(|| previous_scopes.to_vec()),
        expires_at,
    })
}

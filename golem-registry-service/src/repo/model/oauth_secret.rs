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

use golem_common::schema::config::OAuthDefinition;
use golem_mcp_import::oauth::AuthorizationServerMetadata;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::fmt::{Debug, Formatter};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OAuthSecretStatus {
    /// No consent has completed for the current definition.
    PendingConsent,
    Granted,
    /// One caller owns the refresh token until it saves, restores or fails its claim.
    Refreshing,
    /// The refresh token was rejected, or it is unknown whether the server consumed it.
    ReauthorizationRequired,
    Disconnected,
}

impl OAuthSecretStatus {
    pub(crate) fn parse(value: &str) -> anyhow::Result<Self> {
        match value {
            "pending-consent" => Ok(Self::PendingConsent),
            "granted" => Ok(Self::Granted),
            "refreshing" => Ok(Self::Refreshing),
            "reauthorization-required" => Ok(Self::ReauthorizationRequired),
            "disconnected" => Ok(Self::Disconnected),
            other => anyhow::bail!("invalid OAuth secret status: {other}"),
        }
    }
}

/// What a refresh needs. The access token is not here: it is the value of a secret revision.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthSecretGrant {
    pub authorized_by: Uuid,
    pub server: AuthorizationServerMetadata,
    pub scopes: Vec<String>,
    pub refresh_token: Option<String>,
}

/// A started consent, stored until its callback arrives.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthSecretConsent {
    pub authorized_by: Uuid,
    pub server: AuthorizationServerMetadata,
    pub scopes: Vec<String>,
    pub redirect_url: String,
    pub pkce_verifier: String,
}

/// The access token of a completed consent or refresh.
#[derive(Clone, PartialEq, Eq)]
pub struct OAuthSecretToken {
    pub access_token: String,
    pub expires_at: Option<Timestamp>,
}

macro_rules! redacted_debug {
    ($type:ty, $name:literal) => {
        impl Debug for $type {
            fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
                f.write_str(concat!($name, " { ..redacted.. }"))
            }
        }
    };
}

redacted_debug!(OAuthSecretGrant, "OAuthSecretGrant");
redacted_debug!(OAuthSecretConsent, "OAuthSecretConsent");
redacted_debug!(OAuthSecretToken, "OAuthSecretToken");

#[derive(Clone, Debug, PartialEq)]
pub struct OAuthSecretState {
    pub definition: OAuthDefinition,
    /// Identifies this definition; every definition change makes a new one.
    pub definition_id: Uuid,
    pub status: OAuthSecretStatus,
    /// Identifies the grant and its refresh claim for compare-and-swap.
    pub generation: Uuid,
    pub access_expires_at: Option<Timestamp>,
    pub refresh_claimed_at: Option<Timestamp>,
    /// The oldest revision that a live read may still return. `None` allows none.
    pub usable_from_revision: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct OAuthSecretConsentClaim {
    pub consent_id: Uuid,
    pub consent: OAuthSecretConsent,
}

#[derive(Clone, Debug)]
pub struct OAuthSecretRefreshClaim {
    pub generation: Uuid,
    pub grant: OAuthSecretGrant,
}

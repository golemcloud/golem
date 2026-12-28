// Copyright 2024-2025 Golem Cloud
//
// Licensed under the Golem Source License v1.0 (the "License");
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

use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretOAuthDto, AgentSecretOwner, AgentSecretRevision,
    CanonicalAgentSecretPath, OAuthDefinition, OAuthSecretStatus, SecretDestination,
    SecretSelector,
};
use golem_common::model::environment::EnvironmentId;
use golem_common::schema::graph::SchemaGraph;
use golem_common::schema::schema_value::SchemaValue;
use jiff::Timestamp;
use uuid::Uuid;

/// In-memory representation of an agent secret.
///
/// `secret_type` is a [`SchemaGraph`] (whose `root` is the secret's type
/// and `defs` carry any named composites) and `secret_value` is an optional
/// [`SchemaValue`] bound to that graph. Persisted repo blobs store these
/// schema types directly via `BinaryCodec`.
///
/// The wire formats (REST DTO and gRPC) are schema-native as well, so the
/// conversions below are structural pass-throughs.
#[derive(Debug, Clone)]
pub struct AgentSecret {
    pub id: AgentSecretId,
    pub owner: AgentSecretOwner,
    /// Applies only to environment-owned secrets; agent- and tool-owned revisions store no destinations.
    pub destinations: Vec<SecretDestination>,
    pub environment_id: EnvironmentId,
    pub path: CanonicalAgentSecretPath,
    pub revision: AgentSecretRevision,
    pub secret_type: SchemaGraph,
    /// The access token of an OAuth-backed secret, or `None` while its consent is pending.
    pub secret_value: Option<SchemaValue>,
    /// Present only for OAuth-backed secrets. It describes the secret now, also on a read of an
    /// older revision.
    pub oauth: Option<AgentSecretOAuth>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AgentSecretOAuth {
    pub definition: OAuthDefinition,
    pub status: OAuthSecretStatus,
    /// Changes when a consent completes and when a refresh starts, also when the refresh returns
    /// the same access token. A caller may report an access token as unauthorized only if the
    /// status was `Granted` when it read this generation: during a refresh, this is already the
    /// generation of the next token.
    pub grant_generation: Uuid,
    pub access_expires_at: Option<Timestamp>,
    /// Set only by a live read of the current revision that found no usable access token. The
    /// secret then has no value.
    pub refusal: Option<OAuthSecretRefusal>,
}

/// Why a new request cannot use an OAuth-backed secret now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthSecretRefusal {
    /// Only a new consent helps.
    ConsentPending,
    /// The token request failed or was refused before it was sent, or another caller's refresh
    /// did not end in time.
    TokenEndpoint,
}

impl From<AgentSecret> for golem_common::model::agent_secret::AgentSecretDto {
    fn from(value: AgentSecret) -> Self {
        Self {
            id: value.id,
            environment_id: value.environment_id,
            path: value.path,
            revision: value.revision,
            secret_type: value.secret_type,
            has_value: value.secret_value.is_some() || value.oauth.is_some(),
            destinations: value
                .destinations
                .into_iter()
                .map(|d| d.to_string())
                .collect(),
            oauth: value.oauth.map(|oauth| AgentSecretOAuthDto {
                definition: oauth.definition,
                status: oauth.status,
                access_expires_at: oauth.access_expires_at,
            }),
        }
    }
}

impl TryFrom<AgentSecret> for golem_api_grpc::proto::golem::registry::AgentSecret {
    type Error = String;

    fn try_from(value: AgentSecret) -> Result<Self, Self::Error> {
        Ok(Self {
            agent_secret_id: Some(value.id.into()),
            owner: Some(value.owner.into()),
            destinations: value
                .destinations
                .into_iter()
                .map(|d| d.to_string())
                .collect(),
            environment_id: Some(value.environment_id.into()),
            path: value.path.0,
            revision: value.revision.into(),
            secret_type: Some(value.secret_type.into()),
            secret_value: value.secret_value.map(TryInto::try_into).transpose()?,
            oauth: value.oauth.map(Into::into),
        })
    }
}

impl TryFrom<golem_api_grpc::proto::golem::registry::AgentSecret> for AgentSecret {
    type Error = String;
    fn try_from(
        value: golem_api_grpc::proto::golem::registry::AgentSecret,
    ) -> Result<Self, Self::Error> {
        let secret_type: SchemaGraph = value
            .secret_type
            .ok_or("Missing secret_type field")?
            .try_into()
            .map_err(|e| format!("Failed to decode secret_type SchemaGraph: {e}"))?;
        let secret_value = value
            .secret_value
            .map(|pv| -> Result<SchemaValue, String> {
                pv.try_into()
                    .map_err(|e| format!("Failed to decode secret_value SchemaValue: {e}"))
            })
            .transpose()?;

        Ok(Self {
            id: value
                .agent_secret_id
                .ok_or("Missing agent_secret_id field")?
                .try_into()?,
            owner: value.owner.ok_or("Missing owner field")?.try_into()?,
            destinations: value
                .destinations
                .into_iter()
                .map(|d| d.parse().map_err(|e| format!("Invalid destination: {e}")))
                .collect::<Result<_, _>>()?,
            environment_id: value
                .environment_id
                .ok_or("Missing environment_id field")?
                .try_into()?,
            path: CanonicalAgentSecretPath(value.path),
            revision: AgentSecretRevision::try_from(value.revision)?,
            secret_type,
            secret_value,
            oauth: value.oauth.map(TryInto::try_into).transpose()?,
        })
    }
}

impl From<AgentSecretOAuth> for golem_api_grpc::proto::golem::registry::AgentSecretOAuth {
    fn from(value: AgentSecretOAuth) -> Self {
        use golem_api_grpc::proto::golem::registry::{
            OAuthDefinition as ProtoDefinition, OAuthSecretRefusal as ProtoRefusal,
            OAuthSecretStatus as ProtoStatus,
        };
        let status = match value.status {
            OAuthSecretStatus::PendingConsent => ProtoStatus::PendingConsent,
            OAuthSecretStatus::Granted => ProtoStatus::Granted,
            OAuthSecretStatus::Refreshing => ProtoStatus::Refreshing,
            OAuthSecretStatus::ReauthorizationRequired => ProtoStatus::ReauthorizationRequired,
            OAuthSecretStatus::Disconnected => ProtoStatus::Disconnected,
        };
        Self {
            definition: Some(ProtoDefinition {
                authorization_server: value.definition.authorization_server,
                client_id: value.definition.client_id,
                client_secret: value.definition.client_secret.map(|secret| secret.path),
                scopes: value.definition.scopes,
                resource: value.definition.resource,
            }),
            status: status.into(),
            grant_generation: Some(value.grant_generation.into()),
            access_expires_at: value.access_expires_at.map(|at| prost_types::Timestamp {
                seconds: at.as_second(),
                nanos: at.subsec_nanosecond(),
            }),
            refusal: value.refusal.map(|refusal| {
                match refusal {
                    OAuthSecretRefusal::ConsentPending => ProtoRefusal::ConsentPending,
                    OAuthSecretRefusal::TokenEndpoint => ProtoRefusal::TokenEndpoint,
                }
                .into()
            }),
        }
    }
}

impl TryFrom<golem_api_grpc::proto::golem::registry::AgentSecretOAuth> for AgentSecretOAuth {
    type Error = String;

    fn try_from(
        value: golem_api_grpc::proto::golem::registry::AgentSecretOAuth,
    ) -> Result<Self, Self::Error> {
        use golem_api_grpc::proto::golem::registry::{
            OAuthSecretRefusal as ProtoRefusal, OAuthSecretStatus as ProtoStatus,
        };
        let status = match value.status() {
            ProtoStatus::PendingConsent => OAuthSecretStatus::PendingConsent,
            ProtoStatus::Granted => OAuthSecretStatus::Granted,
            ProtoStatus::Refreshing => OAuthSecretStatus::Refreshing,
            ProtoStatus::ReauthorizationRequired => OAuthSecretStatus::ReauthorizationRequired,
            ProtoStatus::Disconnected => OAuthSecretStatus::Disconnected,
            ProtoStatus::Unspecified => return Err("Missing OAuth secret status".to_string()),
        };
        let refusal = value
            .refusal
            .map(|_| match value.refusal() {
                ProtoRefusal::ConsentPending => Ok(OAuthSecretRefusal::ConsentPending),
                ProtoRefusal::TokenEndpoint => Ok(OAuthSecretRefusal::TokenEndpoint),
                ProtoRefusal::Unspecified => Err("Invalid OAuth secret refusal"),
            })
            .transpose()?;
        let definition = value.definition.ok_or("Missing OAuth definition")?;
        Ok(Self {
            definition: OAuthDefinition {
                authorization_server: definition.authorization_server,
                client_id: definition.client_id,
                client_secret: definition.client_secret.map(|path| SecretSelector { path }),
                scopes: definition.scopes,
                resource: definition.resource,
            },
            status,
            grant_generation: value
                .grant_generation
                .ok_or("Missing OAuth grant generation")?
                .into(),
            access_expires_at: value
                .access_expires_at
                .map(|at| {
                    Timestamp::new(at.seconds, at.nanos)
                        .map_err(|error| format!("Invalid access token expiry: {error}"))
                })
                .transpose()?,
            refusal,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::tool::ToolName;
    use golem_common::model::{AgentFingerprint, AgentId};
    use golem_common::schema::SchemaType;
    use test_r::test;

    #[test]
    fn management_projection_reports_presence_without_values() {
        for value in [
            None,
            Some(SchemaValue::Bool(false)),
            Some(SchemaValue::String(String::new())),
            Some(SchemaValue::Option { inner: None }),
            Some(SchemaValue::String("private-marker".to_string())),
        ] {
            let has_value = value.is_some();
            let secret = AgentSecret {
                id: AgentSecretId::new(),
                owner: AgentSecretOwner::Environment,
                destinations: vec!["https://*.example.com:8443".parse().unwrap()],
                environment_id: EnvironmentId::new(),
                path: CanonicalAgentSecretPath(vec!["credential".to_string()]),
                revision: AgentSecretRevision::INITIAL,
                secret_type: SchemaGraph::anonymous(SchemaType::string()),
                secret_value: value,
                oauth: None,
            };
            let domain = golem_common::model::agent_secret::AgentSecretDto::from(secret);
            let domain_json = serde_json::to_value(&domain).unwrap();
            let external = golem_common::model::external_agent_secret::AgentSecretDto::from(domain);
            for json in [domain_json, serde_json::to_value(external).unwrap()] {
                assert_eq!(json["hasValue"], has_value);
                assert_eq!(
                    json["destinations"],
                    serde_json::json!(["https://*.example.com:8443"])
                );
                assert!(json.get("secretValue").is_none());
                assert!(!json.to_string().contains("private-marker"));
            }
        }
    }

    fn oauth(status: OAuthSecretStatus, access_expires_at: Option<Timestamp>) -> AgentSecretOAuth {
        AgentSecretOAuth {
            definition: OAuthDefinition {
                authorization_server: "https://login.example.com".to_string(),
                client_id: "client".to_string(),
                client_secret: Some(SecretSelector {
                    path: "login.clientSecret".to_string(),
                }),
                scopes: vec!["read".to_string(), "write".to_string()],
                resource: "https://api.example.com/v1".to_string(),
            },
            status,
            grant_generation: Uuid::new_v4(),
            access_expires_at,
            refusal: None,
        }
    }

    #[test]
    fn oauth_state_survives_the_wire_and_counts_as_a_value() {
        let expiry = Some(Timestamp::new(1_800_000_000, 250_000_000).unwrap());
        let consent_pending = Some(OAuthSecretRefusal::ConsentPending);
        let token_endpoint = Some(OAuthSecretRefusal::TokenEndpoint);
        for (status, expiry, value, refusal) in [
            (
                OAuthSecretStatus::PendingConsent,
                None,
                None,
                consent_pending,
            ),
            (OAuthSecretStatus::Granted, expiry, Some("access"), None),
            (OAuthSecretStatus::Refreshing, expiry, Some("access"), None),
            (
                OAuthSecretStatus::ReauthorizationRequired,
                None,
                None,
                token_endpoint,
            ),
            (OAuthSecretStatus::Disconnected, None, Some("access"), None),
        ] {
            let secret = AgentSecret {
                id: AgentSecretId::new(),
                owner: AgentSecretOwner::Environment,
                destinations: vec![],
                environment_id: EnvironmentId::new(),
                path: CanonicalAgentSecretPath(vec!["github".to_string()]),
                revision: AgentSecretRevision::INITIAL,
                secret_type: SchemaGraph::anonymous(SchemaType::string()),
                secret_value: value.map(|value| SchemaValue::String(value.to_string())),
                oauth: Some(AgentSecretOAuth {
                    refusal,
                    ..oauth(status, expiry)
                }),
            };
            let wire: golem_api_grpc::proto::golem::registry::AgentSecret =
                secret.clone().try_into().unwrap();
            let decoded = AgentSecret::try_from(wire).unwrap();
            assert_eq!(decoded.oauth, secret.oauth);
            assert_eq!(decoded.secret_value, secret.secret_value);
            assert!(golem_common::model::agent_secret::AgentSecretDto::from(secret).has_value);
        }
    }

    #[test]
    fn agent_secret_wire_preserves_owner_and_destinations() {
        for owner in [
            AgentSecretOwner::Environment,
            AgentSecretOwner::Agent {
                agent_id: AgentId::from_parts(7, 19),
                fingerprint: AgentFingerprint(uuid::Uuid::new_v4()),
            },
            AgentSecretOwner::Tool {
                tool_name: ToolName::try_from("test-tool").unwrap(),
            },
        ] {
            let secret = AgentSecret {
                id: AgentSecretId::new(),
                environment_id: EnvironmentId::new(),
                path: CanonicalAgentSecretPath(vec!["stripe".to_string()]),
                revision: AgentSecretRevision::INITIAL.next().unwrap(),
                owner: owner.clone(),
                destinations: vec!["https://*.example.com:8443".parse().unwrap()],
                secret_type: SchemaGraph::anonymous(SchemaType::string()),
                secret_value: Some(SchemaValue::String("value".to_string())),
                oauth: None,
            };
            let wire: golem_api_grpc::proto::golem::registry::AgentSecret =
                secret.clone().try_into().unwrap();
            assert_eq!(wire.destinations, vec!["https://*.example.com:8443"]);
            let decoded: AgentSecret = wire.clone().try_into().unwrap();
            assert_eq!(decoded.owner, owner);
            assert_eq!(decoded.destinations, secret.destinations);
            assert_eq!(decoded.id, secret.id);
            assert_eq!(decoded.revision, secret.revision);
            assert_eq!(decoded.secret_value, secret.secret_value);
            let mut invalid = wire.clone();
            invalid.owner = None;
            assert!(AgentSecret::try_from(invalid).is_err());
            let mut invalid = wire;
            invalid.destinations = vec!["http://*.example.com".to_string()];
            assert!(AgentSecret::try_from(invalid).is_err());
        }
    }
}

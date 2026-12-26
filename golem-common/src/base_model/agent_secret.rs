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

use super::optional_field_update::OptionalFieldUpdate;
use crate::base_model::card::{host_pattern_subsumes, normalize_host_pattern};
use crate::base_model::environment::EnvironmentId;
use crate::base_model::render_config_path;
use crate::base_model::tool::ToolName;
use crate::base_model::{AgentFingerprint, AgentId};
use crate::schema::{SchemaGraph, SchemaValue};
use crate::{
    declare_enums, declare_revision, declare_structs, declare_transparent_newtypes, newtype_uuid,
};
use jiff::Timestamp;
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt::Display;
use std::str::FromStr;

newtype_uuid!(
    AgentSecretId,
    golem_api_grpc::proto::golem::registry::AgentSecretId
);

declare_revision!(AgentSecretRevision);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentSecretOwner {
    Environment,
    Agent {
        agent_id: AgentId,
        fingerprint: AgentFingerprint,
    },
    Tool {
        tool_name: ToolName,
    },
}

#[cfg(feature = "full")]
impl From<AgentSecretOwner> for golem_api_grpc::proto::golem::registry::AgentSecretOwner {
    fn from(value: AgentSecretOwner) -> Self {
        use golem_api_grpc::proto::golem::registry::{
            AgentSecretAgentOwner, agent_secret_owner::Owner,
        };
        Self {
            owner: Some(match value {
                AgentSecretOwner::Environment => Owner::Environment(()),
                AgentSecretOwner::Agent {
                    agent_id,
                    fingerprint,
                } => Owner::Agent(AgentSecretAgentOwner {
                    agent_id: Some(agent_id.into()),
                    fingerprint: Some(fingerprint.0.into()),
                }),
                AgentSecretOwner::Tool { tool_name } => Owner::ToolName(tool_name.to_string()),
            }),
        }
    }
}

#[cfg(feature = "full")]
impl TryFrom<golem_api_grpc::proto::golem::registry::AgentSecretOwner> for AgentSecretOwner {
    type Error = String;

    fn try_from(
        value: golem_api_grpc::proto::golem::registry::AgentSecretOwner,
    ) -> Result<Self, Self::Error> {
        use golem_api_grpc::proto::golem::registry::agent_secret_owner::Owner;
        match value.owner.ok_or("Missing secret owner")? {
            Owner::Environment(()) => Ok(Self::Environment),
            Owner::Agent(owner) => {
                let agent_id: AgentId =
                    owner.agent_id.ok_or("Missing owner agent ID")?.try_into()?;
                if !agent_id.is_issued() || agent_id.type_id().is_none() {
                    return Err("Invalid secret agent owner identity".to_string());
                }
                Ok(Self::Agent {
                    agent_id,
                    fingerprint: AgentFingerprint(
                        owner.fingerprint.ok_or("Missing owner fingerprint")?.into(),
                    ),
                })
            }
            Owner::ToolName(name) => Ok(Self::Tool {
                tool_name: ToolName::try_from(name.as_str())?,
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentSecretRevisionSelector {
    Current,
    Fixed(AgentSecretRevision),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentSecretReadMode {
    Live,
    Historical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SecretDestinationScheme {
    Http,
    Https,
    Ws,
    Wss,
}

impl SecretDestinationScheme {
    fn default_port(self) -> u16 {
        match self {
            Self::Http | Self::Ws => 80,
            Self::Https | Self::Wss => 443,
        }
    }
}

impl FromStr for SecretDestinationScheme {
    type Err = SecretDestinationParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "http" => Ok(Self::Http),
            "https" => Ok(Self::Https),
            "ws" => Ok(Self::Ws),
            "wss" => Ok(Self::Wss),
            _ => Err(SecretDestinationParseError),
        }
    }
}

impl Display for SecretDestinationScheme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Http => "http",
            Self::Https => "https",
            Self::Ws => "ws",
            Self::Wss => "wss",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum SecretDestination {
    Any,
    Origin {
        scheme: SecretDestinationScheme,
        host: String,
        port: Option<u16>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("Invalid secret destination: expected * or an http, https, ws or wss origin")]
pub struct SecretDestinationParseError;

fn normalize_destination_host(host: &str) -> Result<String, SecretDestinationParseError> {
    let host = match url::Host::parse(host.trim()).map_err(|_| SecretDestinationParseError)? {
        url::Host::Domain(host) => host,
        url::Host::Ipv4(ip) => ip.to_string(),
        url::Host::Ipv6(_) => return Err(SecretDestinationParseError),
    };
    normalize_host_pattern(&host, &host).map_err(|_| SecretDestinationParseError)
}

impl FromStr for SecretDestination {
    type Err = SecretDestinationParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value == "*" {
            return Ok(Self::Any);
        }
        let (scheme, authority) = value.split_once("://").ok_or(SecretDestinationParseError)?;
        let scheme = scheme.parse::<SecretDestinationScheme>()?;
        let authority = authority.strip_suffix('/').unwrap_or(authority);
        if authority.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || matches!(
                    c,
                    '/' | '\\' | '?' | '#' | '@' | '[' | ']' | '<' | '>' | '^' | '|' | '%'
                )
        }) {
            return Err(SecretDestinationParseError);
        }
        let (host, port) = match authority.split_once(':') {
            Some((host, port)) => {
                if port.is_empty() || !port.bytes().all(|c| c.is_ascii_digit()) {
                    return Err(SecretDestinationParseError);
                }
                (
                    host,
                    Some(
                        port.parse::<u16>()
                            .ok()
                            .filter(|port| *port != 0)
                            .ok_or(SecretDestinationParseError)?,
                    ),
                )
            }
            None => (authority, None),
        };
        let host = normalize_destination_host(host)?;
        if host == "*"
            || (matches!(
                scheme,
                SecretDestinationScheme::Http | SecretDestinationScheme::Ws
            ) && host.contains('*'))
        {
            return Err(SecretDestinationParseError);
        }
        Ok(Self::Origin {
            scheme,
            host,
            port: port.filter(|port| *port != scheme.default_port()),
        })
    }
}

impl SecretDestination {
    pub fn matches(&self, scheme: SecretDestinationScheme, host: &str, port: Option<u16>) -> bool {
        if host.chars().any(|c| {
            c.is_control()
                || matches!(
                    c,
                    '/' | '\\' | '?' | '#' | '@' | '[' | ']' | '<' | '>' | '^' | '|' | '%'
                )
        }) {
            return false;
        }
        let Ok(host) = normalize_destination_host(host) else {
            return false;
        };
        if host.contains('*') {
            return false;
        }
        let port = port.unwrap_or(scheme.default_port());
        match self {
            Self::Any => {
                matches!(
                    scheme,
                    SecretDestinationScheme::Https | SecretDestinationScheme::Wss
                ) && port == 443
            }
            Self::Origin {
                scheme: expected_scheme,
                host: expected_host,
                port: expected_port,
            } => {
                scheme == *expected_scheme
                    && port == expected_port.unwrap_or(expected_scheme.default_port())
                    && host_pattern_subsumes(expected_host, &host)
            }
        }
    }
}

impl Display for SecretDestination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Any => f.write_str("*"),
            Self::Origin { scheme, host, port } => {
                write!(f, "{scheme}://{host}")?;
                if let Some(port) = port.filter(|port| *port != scheme.default_port()) {
                    write!(f, ":{port}")?;
                }
                Ok(())
            }
        }
    }
}

impl TryFrom<String> for SecretDestination {
    type Error = SecretDestinationParseError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<SecretDestination> for String {
    fn from(value: SecretDestination) -> Self {
        value.to_string()
    }
}

declare_transparent_newtypes! {
    /// Agent secret path with exact, case-sensitive segments.
    #[cfg_attr(feature = "full", oai(to_header = false))]
    pub struct AgentSecretPath(pub Vec<String>);

    /// Stored agent secret identity, preserving every path segment exactly.
    #[derive(Eq, Hash, PartialOrd, Ord)]
    #[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
    #[cfg_attr(feature = "full", desert(transparent))]
    #[cfg_attr(feature = "full", oai(to_header = false))]
    pub struct CanonicalAgentSecretPath(pub Vec<String>);
}

impl CanonicalAgentSecretPath {
    #[cfg(feature = "full")]
    pub fn from_segments(value: &[String]) -> Self {
        Self(value.to_vec())
    }
}

impl Display for CanonicalAgentSecretPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", render_config_path(&self.0))
    }
}

#[cfg(feature = "full")]
impl From<AgentSecretPath> for CanonicalAgentSecretPath {
    fn from(value: AgentSecretPath) -> Self {
        Self(value.0)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase", deny_unknown_fields))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OAuthDefinition {
    pub authorization_server: String,
    pub client_id: String,
    #[serde(
        default,
        deserialize_with = "supplied_value",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "full", oai(skip_serializing_if_is_none))]
    pub client_secret: Option<SecretSelector>,
    pub scopes: Vec<String>,
    pub resource: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(deny_unknown_fields))]
#[serde(deny_unknown_fields)]
pub struct SecretSelector {
    #[serde(rename = "$secret")]
    #[cfg_attr(feature = "full", oai(rename = "$secret"))]
    pub path: String,
}

#[cfg(feature = "full")]
impl OAuthDefinition {
    /// The path of the secret in the same environment that holds the client secret.
    pub fn client_secret_path(&self) -> Result<Option<CanonicalAgentSecretPath>, String> {
        self.client_secret
            .as_ref()
            .map(|selector| {
                crate::schema::config::parse_catalog_path(&selector.path)
                    .map(CanonicalAgentSecretPath)
            })
            .transpose()
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.authorization_server.is_empty()
            || self.client_id.is_empty()
            || self.resource.is_empty()
            || self.scopes.iter().any(String::is_empty)
        {
            return Err("OAuth names, resource and scopes must not be empty".to_string());
        }
        self.client_secret_path().map(|_| ())
    }

    /// Whether consent for one definition also covers the other. The order of scopes has no
    /// meaning.
    pub fn is_equivalent(&self, other: &Self) -> bool {
        let scopes = |definition: &Self| {
            definition
                .scopes
                .iter()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>()
        };
        self.authorization_server == other.authorization_server
            && self.client_id == other.client_id
            && self.client_secret == other.client_secret
            && self.resource == other.resource
            && scopes(self) == scopes(other)
    }
}

/// Accepts a missing field but not an explicit null.
pub(crate) fn supplied_value<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

declare_enums! {
    #[derive(derive_more::FromStr)]
    #[from_str(rename_all = "kebab-case")]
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
}

crate::declare_datetime_struct! {
    crate::base_model::agent_secret::AgentSecretOAuthDto,
    [
        /// The definition and state of an OAuth-backed secret, without its tokens.
    ],
    [],
    [],
    pub struct AgentSecretOAuthDto {
        pub definition: OAuthDefinition,
        pub status: OAuthSecretStatus,
        /// When the current access token expires, if the authorization server told.
        pub access_expires_at: Option<Timestamp> => Option<crate::model::poem::datetime::OpenApiTimestamp>,
    }
}

declare_structs! {
    pub struct AgentSecretDto {
        pub id: AgentSecretId,
        pub environment_id: EnvironmentId,
        pub path: CanonicalAgentSecretPath,
        pub revision: AgentSecretRevision,
        pub secret_type: SchemaGraph,
        pub has_value: bool,
        pub destinations: Vec<String>,
        pub oauth: Option<AgentSecretOAuthDto>,
    }

    pub struct AgentSecretCreation {
        pub path: AgentSecretPath,
        pub secret_type: SchemaGraph,
        pub secret_value: Option<SchemaValue>,
        pub oauth: Option<OAuthDefinition>,
    }

    pub struct AgentSecretUpdate {
        pub current_revision: AgentSecretRevision,
        pub secret_value: OptionalFieldUpdate<SchemaValue>,
        pub oauth: Option<OAuthDefinition>,
    }
}

#[cfg(test)]
mod destination {
    use super::*;
    use test_r::test;

    #[cfg(feature = "full")]
    #[test]
    fn secret_path_segments_are_exact_but_config_paths_normalize() {
        use crate::base_model::agent_config::CanonicalAgentConfigPath;

        let spellings = ["MySecret", "mySecret", "my_secret"];
        let paths = spellings.map(|spelling| vec![spelling.to_string()]);
        for (path, spelling) in paths.iter().zip(spellings) {
            assert_eq!(CanonicalAgentSecretPath::from_segments(path).0, [spelling]);
            assert_eq!(
                CanonicalAgentConfigPath::from_path_in_unknown_casing(path).0,
                ["mySecret"]
            );
        }
    }

    #[test]
    fn matching() {
        use SecretDestinationScheme::*;
        for (destination, scheme, host, port, expected) in [
            ("https://*.example.com", Https, "a.example.com", None, true),
            ("https://*.example.com", Https, "example.com", None, false),
            (
                "https://*.example.com",
                Https,
                "a.b.example.com",
                None,
                false,
            ),
            ("*", Https, "x.org", None, true),
            ("*", Wss, "x.org", None, true),
            ("*", Http, "x.org", None, false),
            ("*", Ws, "x.org", None, false),
            ("*", Https, "x.org", Some(8443), false),
            ("https://api.x.com", Https, "api.x.com", Some(443), true),
            ("https://api.x.com", Https, "api.x.com", Some(8443), false),
            ("https://api.x.com", Http, "api.x.com", None, false),
            ("http://localhost:8080", Http, "localhost", Some(8080), true),
            (
                "http://localhost:8080",
                Http,
                "localhost",
                Some(8081),
                false,
            ),
            ("HTTPS://API.X.COM.", Https, "api.x.com", None, true),
            ("https://*.example.com", Https, "A.Example.COM.", None, true),
            ("https://*.example.com", Https, "*.example.com", None, false),
            (
                "https://*.example.com",
                Https,
                "＊.example.com",
                None,
                false,
            ),
            ("*", Https, "＊.example.com", None, false),
            ("*", Https, "[::1]", None, false),
            ("*", Https, "", None, false),
            ("*", Https, "example.com\\private", None, false),
            ("*", Https, "exa\0mple.com", None, false),
            ("*", Https, "xn--", None, false),
        ] {
            assert_eq!(
                destination
                    .parse::<SecretDestination>()
                    .unwrap()
                    .matches(scheme, host, port),
                expected,
                "{destination}, {scheme}://{host}:{port:?}"
            );
        }
    }

    #[test]
    fn canonical_hosts() {
        use SecretDestinationScheme::Https;

        for (input, canonical, targets) in [
            (
                "https://bücher.example",
                "https://xn--bcher-kva.example",
                ["xn--bcher-kva.example", "BÜCHER.example"],
            ),
            (
                "https://BÜCHER.example",
                "https://xn--bcher-kva.example",
                ["xn--bcher-kva.example", "bücher.example"],
            ),
            (
                "https://*.bücher.example",
                "https://*.xn--bcher-kva.example",
                ["a.xn--bcher-kva.example", "a.BÜCHER.example"],
            ),
            (
                "https://0x7f.0.0.1",
                "https://127.0.0.1",
                ["127.0.0.1", "0x7f.0.0.1"],
            ),
            ("https://127.1", "https://127.0.0.1", ["127.0.0.1", "127.1"]),
            (
                "https://0177.0.0.1",
                "https://127.0.0.1",
                ["127.0.0.1", "0177.0.0.1"],
            ),
            (
                "https://2130706433",
                "https://127.0.0.1",
                ["127.0.0.1", "2130706433"],
            ),
        ] {
            let destination: SecretDestination = input.parse().unwrap();
            assert_eq!(destination.to_string(), canonical);
            assert_eq!(serde_json::to_value(&destination).unwrap(), canonical);
            for target in targets {
                assert!(
                    destination.matches(Https, target, None),
                    "{input}, {target}"
                );
            }
        }
        let mut destinations = [
            "https://bücher.example",
            "https://BÜCHER.example",
            "https://xn--bcher-kva.example",
            "https://0x7f.0.0.1",
            "https://127.0.0.1",
        ]
        .map(|input| input.parse::<SecretDestination>().unwrap())
        .to_vec();
        destinations.sort_by_cached_key(ToString::to_string);
        destinations.dedup();
        assert_eq!(
            destinations
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["https://127.0.0.1", "https://xn--bcher-kva.example"]
        );
    }

    #[test]
    fn parsing() {
        for input in [
            "https://x.com:1-2",
            "https://[::1]",
            "ftp://x.com",
            "x.com",
            "http://*",
            "ws://*",
            "https://*",
            "wss://*",
            "http://*.internal",
            "ws://*.internal",
            "https://x.com/path",
            "https://x.com//",
            "https://x.com?x",
            "https://x.com#x",
            "https://user@x.com",
            "https://x.com:abc",
            "https://x.com:",
            "https://x.com:0",
            "https://x.com:000",
            "https://x.com:65536",
            "https://",
            "https:// x.com",
            "https://a*b.com",
            "https://example.com\\private",
            "https://exa\0mple.com",
            "https://exa<mple.com",
            "https://exa|mple.com",
            "https://exa%mple.com",
            "https://xn--",
            "https://\u{fffd}.example",
            "https://\u{200d}.example",
        ] {
            assert!(input.parse::<SecretDestination>().is_err(), "{input}");
            assert!(serde_json::from_value::<SecretDestination>(serde_json::json!(input)).is_err());
        }
        for (input, canonical) in [
            ("HTTPS://API.X.COM.:443/", "https://api.x.com"),
            ("https://x.com:443", "https://x.com"),
            ("https://x.com:1", "https://x.com:1"),
            ("https://x.com:65535", "https://x.com:65535"),
            ("http://localhost:8080/", "http://localhost:8080"),
            ("ws://localhost:80", "ws://localhost"),
            ("wss://*.example.com:443", "wss://*.example.com"),
            ("https://127.0.0.1", "https://127.0.0.1"),
            ("*", "*"),
        ] {
            let destination: SecretDestination = input.parse().unwrap();
            assert_eq!(destination.to_string(), canonical);
            assert_eq!(serde_json::to_value(&destination).unwrap(), canonical);
            assert_eq!(
                serde_json::from_value::<SecretDestination>(serde_json::json!(input)).unwrap(),
                destination
            );
        }
    }
}

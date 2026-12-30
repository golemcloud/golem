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

use super::security_scheme::SecuritySchemeName;
use crate::base_model::agent::AgentTypeName;
use crate::base_model::diff;
use crate::base_model::domain_registration::Domain;
use crate::base_model::environment::EnvironmentId;
use crate::base_model::tool::ToolName;
use crate::{declare_enums, declare_revision, declare_structs, declare_unions, newtype_uuid};
use jiff::Timestamp;
use std::collections::BTreeMap;

newtype_uuid!(HttpApiDeploymentId);

declare_revision!(HttpApiDeploymentRevision);

declare_enums! {
    #[derive(Default)]
    #[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
    #[cfg_attr(feature = "full", desert(evolution()))]
    pub enum HttpApiDeploymentScheme {
        Http,
        #[default]
        Https,
    }
}

impl HttpApiDeploymentScheme {
    pub fn origin(self, domain: &Domain) -> String {
        format!("{self}://{domain}")
    }
}

declare_unions! {
    #[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
    #[cfg_attr(feature = "full", desert(evolution()))]
    pub enum HttpApiDeploymentAgentSecurity {
        TestSessionHeader(TestSessionHeaderAgentSecurity),
        SecurityScheme(SecuritySchemeAgentSecurity)
    }
}

declare_structs! {
    #[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
    #[cfg_attr(feature = "full", desert(evolution()))]
    /// Header that can be used to provide the oidc session directly to the agent through http apis.
    /// Failure to provide the header will result in a 401 response.
    pub struct TestSessionHeaderAgentSecurity {
        pub header_name: String
    }

    #[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
    #[cfg_attr(feature = "full", desert(evolution()))]
    /// OIDC security scheme in the environment that should be used for the agent.
    /// If the requested security scheme does not exist in the environment, the route will be disabled at runtime.
    pub struct SecuritySchemeAgentSecurity {
        pub security_scheme: SecuritySchemeName
    }

    #[derive(Default)]
    #[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
    #[cfg_attr(feature = "full", desert(evolution()))]
    pub struct HttpApiDeploymentAgentOptions {
        /// Security option to use for all agent methods that require auth.
        /// Failure to provide a security option for an agent that requires one will lead to a deployment failure.
        pub security: Option<HttpApiDeploymentAgentSecurity>
    }

    #[derive(Default)]
    #[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
    #[serde(deny_unknown_fields)]
    #[cfg_attr(feature = "full", oai(deny_unknown_fields))]
    pub struct HttpApiDeploymentToolOptions {
        pub security_scheme: Option<SecuritySchemeName>,
        pub include: Option<Vec<String>>,
        pub exclude: Option<Vec<String>>,
        /// Code-declared route policy entries. These entries do not select routes.
        pub routes: Option<BTreeMap<String, HttpApiDeploymentToolRouteOptions>>,
    }

    #[derive(Default)]
    #[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
    #[serde(deny_unknown_fields)]
    #[cfg_attr(feature = "full", oai(deny_unknown_fields))]
    /// An empty route policy object. Route-level overrides are not supported.
    pub struct HttpApiDeploymentToolRouteOptions {}

    pub struct HttpApiDeploymentCreation {
        pub domain: Domain,
        /// Public scheme advertised in OpenAPI. Does not configure the HTTP listener.
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub scheme: HttpApiDeploymentScheme,
        pub webhooks_prefix: String,
        pub openapi_endpoint_prefix: String,
        pub agents: BTreeMap<AgentTypeName, HttpApiDeploymentAgentOptions>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub tools: BTreeMap<ToolName, HttpApiDeploymentToolOptions>
    }

    pub struct HttpApiDeploymentUpdate {
        pub current_revision: HttpApiDeploymentRevision,
        pub scheme: Option<HttpApiDeploymentScheme>,
        pub webhook_prefix: Option<String>,
        pub openapi_endpoint_prefix: Option<String>,
        pub agents: Option<BTreeMap<AgentTypeName, HttpApiDeploymentAgentOptions>>,
        pub tools: Option<BTreeMap<ToolName, HttpApiDeploymentToolOptions>>
    }
}

crate::declare_datetime_struct! {
    crate::base_model::http_api_deployment::HttpApiDeployment,
    [],
    [],
    [],
    pub struct HttpApiDeployment {
        pub id: HttpApiDeploymentId,
        pub revision: HttpApiDeploymentRevision,
        pub environment_id: EnvironmentId,
        pub domain: Domain,
        pub scheme: HttpApiDeploymentScheme,
        pub hash: diff::Hash,
        pub agents: BTreeMap<AgentTypeName, HttpApiDeploymentAgentOptions>,
        pub tools: BTreeMap<ToolName, HttpApiDeploymentToolOptions>,
        pub webhooks_prefix: String,
        pub openapi_endpoint_prefix: String,
        pub created_at: Timestamp => crate::model::poem::datetime::OpenApiTimestamp,
    }
}

impl HttpApiDeploymentCreation {
    pub fn default_webhooks_prefix() -> String {
        "/webhooks/".to_string()
    }

    pub fn default_openapi_endpoint_prefix() -> String {
        "/".to_string()
    }

    fn normalize_path_prefix(path: &str, trailing_slash: bool) -> String {
        let trimmed = path.trim_matches('/');

        if trimmed.is_empty() {
            "/".to_string()
        } else if trailing_slash {
            format!("/{trimmed}/")
        } else {
            format!("/{trimmed}")
        }
    }

    pub fn normalize_webhooks_prefix(webhooks_prefix: String) -> String {
        Self::normalize_path_prefix(&webhooks_prefix, true)
    }

    pub fn normalize_openapi_endpoint_prefix(openapi_endpoint_prefix: String) -> String {
        Self::normalize_path_prefix(&openapi_endpoint_prefix, true)
    }
}

#[cfg(test)]
mod tests {
    use super::{Domain, HttpApiDeploymentCreation, HttpApiDeploymentScheme};
    use test_r::test;

    #[test]
    fn http_tool_policy_rejects_unsupported_settings() {
        for (route, valid) in [
            (serde_json::json!({}), true),
            (serde_json::json!({"securityScheme": "login"}), false),
        ] {
            let json = serde_json::json!({
                "domain": "ledger.example.com", "webhooksPrefix": "/webhooks/",
                "openapiEndpointPrefix": "/docs/", "agents": {},
                "tools": {"ledger": {"routes": {"ledger.post": route}}}
            });
            assert_eq!(
                serde_json::from_value::<HttpApiDeploymentCreation>(json.clone()).is_ok(),
                valid
            );
            #[cfg(feature = "full")]
            {
                use poem_openapi::types::ParseFromJSON;
                assert_eq!(
                    HttpApiDeploymentCreation::parse_from_json(Some(json)).is_ok(),
                    valid
                );
            }
        }
        let unsupported = serde_json::json!({"securitySchemeOverride": "login"});
        assert!(
            serde_json::from_value::<super::HttpApiDeploymentToolOptions>(unsupported.clone())
                .is_err()
        );
        #[cfg(feature = "full")]
        {
            use poem_openapi::types::ParseFromJSON;
            assert!(
                super::HttpApiDeploymentToolOptions::parse_from_json(Some(unsupported)).is_err()
            );
        }
    }

    #[test]
    fn http_api_deployment_scheme_defaults_and_validates() {
        let mut json = serde_json::json!({
            "domain": "example.com:8443", "webhooksPrefix": "/webhooks/",
            "openapiEndpointPrefix": "/docs/", "agents": {}
        });
        let default: HttpApiDeploymentCreation = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(default.scheme, HttpApiDeploymentScheme::Https);
        assert_eq!(
            default.scheme.origin(&default.domain),
            "https://example.com:8443"
        );
        json["scheme"] = "http".into();
        let http: HttpApiDeploymentCreation = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(
            http.scheme.origin(&Domain("localhost:9006".into())),
            "http://localhost:9006"
        );
        for invalid in ["ftp", "HTTP", "http://example.com"] {
            json["scheme"] = invalid.into();
            assert!(serde_json::from_value::<HttpApiDeploymentCreation>(json.clone()).is_err());
        }
    }

    #[test]
    fn normalize_openapi_endpoint_treats_root_variants_as_root_prefix() {
        assert_eq!(
            HttpApiDeploymentCreation::normalize_openapi_endpoint_prefix("".to_string()),
            "/".to_string()
        );
        assert_eq!(
            HttpApiDeploymentCreation::normalize_openapi_endpoint_prefix("/".to_string()),
            "/".to_string()
        );
        assert_eq!(
            HttpApiDeploymentCreation::normalize_openapi_endpoint_prefix("///".to_string()),
            "/".to_string()
        );
    }

    #[test]
    fn normalize_openapi_endpoint_canonicalizes_slashes() {
        assert_eq!(
            HttpApiDeploymentCreation::normalize_openapi_endpoint_prefix("docs".to_string()),
            "/docs/".to_string()
        );
        assert_eq!(
            HttpApiDeploymentCreation::normalize_openapi_endpoint_prefix("/docs".to_string()),
            "/docs/".to_string()
        );
        assert_eq!(
            HttpApiDeploymentCreation::normalize_openapi_endpoint_prefix(
                "/docs/specs/".to_string()
            ),
            "/docs/specs/".to_string()
        );
    }

    #[test]
    fn normalize_webhooks_url_treats_root_variants_as_root_prefix() {
        assert_eq!(
            HttpApiDeploymentCreation::normalize_webhooks_prefix("".to_string()),
            "/".to_string()
        );
        assert_eq!(
            HttpApiDeploymentCreation::normalize_webhooks_prefix("/".to_string()),
            "/".to_string()
        );
        assert_eq!(
            HttpApiDeploymentCreation::normalize_webhooks_prefix("///".to_string()),
            "/".to_string()
        );
    }

    #[test]
    fn normalize_webhooks_url_canonicalizes_slashes() {
        assert_eq!(
            HttpApiDeploymentCreation::normalize_webhooks_prefix("webhooks".to_string()),
            "/webhooks/".to_string()
        );
        assert_eq!(
            HttpApiDeploymentCreation::normalize_webhooks_prefix("/webhooks".to_string()),
            "/webhooks/".to_string()
        );
        assert_eq!(
            HttpApiDeploymentCreation::normalize_webhooks_prefix("/webhooks/v2/".to_string()),
            "/webhooks/v2/".to_string()
        );
    }
}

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

use crate::custom_api::openapi::OpenApiDocument;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::{BinarySource, TextSource};
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::environment::EnvironmentId;
use golem_common::schema::SchemaValue;
use golem_service_base::custom_api::{
    CallAgentBehaviour, CallToolBehaviour, CorsOptions, CorsPreflightBehaviour,
    CreateAgentBehaviour, MountBehaviour, OpenApiSpecBehaviour, OpenApiSpecFormat, RouteMatch,
    SecuritySchemeDetails, SessionFromHeaderRouteSecurity, WebhookCallbackBehaviour,
};
use golem_service_base::custom_api::{PathSegment, RouteBehaviour, RouteId};
use http::{HeaderMap, StatusCode};
use jiff::Timestamp;
use openidconnect::Scope;
use openidconnect::core::CoreIdTokenClaims;
use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct OidcSession {
    pub subject: String,
    pub issuer: String,

    pub email: Option<String>,
    pub name: Option<String>,
    pub email_verified: Option<bool>,
    pub given_name: Option<String>,
    pub family_name: Option<String>,
    pub picture: Option<String>,
    pub preferred_username: Option<String>,

    pub claims: CoreIdTokenClaims,
    pub scopes: HashSet<Scope>,
    pub expires_at: Timestamp,
}

impl OidcSession {
    pub fn is_expired(&self) -> bool {
        Timestamp::now() >= self.expires_at
    }

    pub fn scopes(&self) -> &HashSet<Scope> {
        &self.scopes
    }
}

#[derive(Debug)]
pub struct RichCompiledRoute {
    pub account_id: AccountId,
    pub account_email: AccountEmail,
    pub environment_id: EnvironmentId,
    pub deployment_revision: DeploymentRevision,
    pub route_id: RouteId,
    pub route_match: RouteMatch,
    pub path: Vec<PathSegment>,
    pub behavior: RichRouteBehaviour,
    pub security: RichRouteSecurity,
    pub cors: CorsOptions,
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum RichRouteBehaviour {
    CallAgent(CallAgentBehaviour),
    CallTool(CallToolBehaviour),
    CreateAgent(CreateAgentBehaviour),
    CorsPreflight(CorsPreflightBehaviour),
    WebhookCallback(WebhookCallbackBehaviour),
    OpenApiSpec(OpenApiSpecBehaviour),
    OidcCallback(OidcCallbackBehaviour),
    OidcPkceAuthorize(OidcPkceBehaviour),
    OidcPkceToken(OidcPkceBehaviour),
    Mount(MountBehaviour),
}

impl From<RouteBehaviour> for RichRouteBehaviour {
    fn from(value: RouteBehaviour) -> Self {
        match value {
            RouteBehaviour::CallAgent(inner) => Self::CallAgent(inner),
            RouteBehaviour::CallTool(inner) => Self::CallTool(inner),
            RouteBehaviour::CreateAgent(inner) => Self::CreateAgent(inner),
            RouteBehaviour::CorsPreflight(inner) => Self::CorsPreflight(inner),
            RouteBehaviour::WebhookCallback(inner) => Self::WebhookCallback(inner),
            RouteBehaviour::OpenApiSpec(inner) => Self::OpenApiSpec(inner),
            RouteBehaviour::Mount(inner) => Self::Mount(inner),
        }
    }
}

#[derive(Debug)]
pub struct OidcCallbackBehaviour {
    pub security_scheme: Arc<SecuritySchemeDetails>,
}

#[derive(Debug)]
pub struct OidcPkceBehaviour {
    pub security_scheme: Arc<SecuritySchemeDetails>,
}

#[derive(Debug, Clone)]
pub enum RichRouteSecurity {
    None,
    SessionFromHeader(SessionFromHeaderRouteSecurity),
    SecurityScheme(RichSecuritySchemeRouteSecurity),
    Unavailable,
}

#[derive(Debug, Clone)]
pub struct RichSecuritySchemeRouteSecurity {
    pub security_scheme: Arc<SecuritySchemeDetails>,
}

#[derive(Debug)]
pub struct RouteExecutionResult {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: ResponseBody,
}

#[allow(clippy::large_enum_variant)]
pub enum ResponseBody {
    NoBody,
    PoemBody {
        body: poem::Body,
        content_type: Option<&'static str>,
    },
    ComponentModelJsonBody {
        body: golem_common::schema::TypedSchemaValue,
    },
    UnstructuredBinaryBody {
        body: BinarySource,
    },
    UnstructuredTextBody {
        body: TextSource,
    },
    OpenApiSchema {
        spec: Arc<OpenApiDocument>,
        format: OpenApiSpecFormat,
    },
    Stream(poem::Body),
}

impl fmt::Debug for ResponseBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResponseBody::NoBody => f.debug_struct("NoBody").finish(),
            ResponseBody::PoemBody { .. } => f.write_str("PoemBody"),
            ResponseBody::ComponentModelJsonBody { body } => f
                .debug_struct("ComponentModelJsonBody")
                .field("body", body)
                .finish(),
            ResponseBody::UnstructuredBinaryBody { .. } => f.write_str("UnstructuredBinaryBody"),
            ResponseBody::UnstructuredTextBody { .. } => f.write_str("UnstructuredTextBody"),
            ResponseBody::OpenApiSchema { spec, format } => f
                .debug_struct("OpenApiSchema")
                .field("spec", spec)
                .field("format", format)
                .finish(),
            ResponseBody::Stream(_) => f.write_str("Stream"),
        }
    }
}

/// A raw unstructured-binary request body. Unlike [`BinarySource`], the MIME
/// type is optional: a request without a `Content-Type` header carries no MIME
/// type, and that absence must be preserved (lenient MIME handling — a missing
/// MIME type is always allowed and surfaces to the guest as `None`, rather than
/// being defaulted to `application/octet-stream`).
pub struct RawBinaryBody {
    pub data: Vec<u8>,
    pub mime_type: Option<String>,
}

pub enum ParsedRequestBody {
    Unused,
    JsonBody(SchemaValue),
    // Always Some initially, will be None after being consumed by handler code
    UnstructuredBinary(Option<RawBinaryBody>),
    // Always Some initially, will be None after being consumed by handler code
    UnstructuredText(Option<TextSource>),
}

impl fmt::Debug for ParsedRequestBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParsedRequestBody::Unused => f.write_str("Unused"),
            ParsedRequestBody::JsonBody(value) => f.debug_tuple("JsonBody").field(value).finish(),
            ParsedRequestBody::UnstructuredBinary(_) => f.write_str("UnstructuredBinary"),
            ParsedRequestBody::UnstructuredText(_) => f.write_str("UnstructuredText"),
        }
    }
}

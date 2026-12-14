// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1. See LICENSE for details.

use super::types::SerializableHttpErrorCode;
use crate::base_model::card::network_target::NormalizedHttpTarget;
use desert_rust::BinaryCodec;
use golem_schema_derive::{FromSchema, IntoSchema};

pub const EGRESS_AUTH_PREFIX: &str = "golem-egress-auth: ";

#[derive(Debug, Clone, Copy, PartialEq, Eq, BinaryCodec, IntoSchema, FromSchema)]
#[desert(evolution())]
pub enum EgressAuthKind {
    Destination,
    Hold,
    Network,
    DeletedRevision,
    ConsentPending,
    BodyTooLarge,
    TokenEndpoint,
}

pub enum EgressAuthContext<'a> {
    None,
    Path(&'a [String]),
    Origin(&'a NormalizedHttpTarget),
    Bound(u64),
}

impl EgressAuthKind {
    pub const ALL: [Self; 7] = [
        Self::Destination,
        Self::Hold,
        Self::Network,
        Self::DeletedRevision,
        Self::ConsentPending,
        Self::BodyTooLarge,
        Self::TokenEndpoint,
    ];

    pub const fn literal(self) -> &'static str {
        match self {
            Self::Destination => "destination",
            Self::Hold => "hold",
            Self::Network => "network",
            Self::DeletedRevision => "deleted-revision",
            Self::ConsentPending => "consent-pending",
            Self::BodyTooLarge => "body-too-large",
            Self::TokenEndpoint => "token-endpoint",
        }
    }

    pub fn http_error(self, context: EgressAuthContext<'_>) -> SerializableHttpErrorCode {
        let message = match (self, context) {
            (Self::Destination, EgressAuthContext::Origin(origin)) => {
                safe_origin(origin).map(|origin| format!("secret is not allowed at {origin}"))
            }
            (Self::Hold, EgressAuthContext::Path(path)) => {
                safe_path(path).map(|path| format!("hold is not permitted for {path}"))
            }
            (Self::Network, EgressAuthContext::Origin(origin)) => safe_origin(origin)
                .map(|origin| format!("network access is not permitted to {origin}")),
            (Self::DeletedRevision, EgressAuthContext::Path(path)) => {
                safe_path(path).map(|path| format!("the recorded revision of {path} was deleted"))
            }
            (Self::ConsentPending, EgressAuthContext::Path(path)) => {
                safe_path(path).map(|path| format!("consent is pending for {path}"))
            }
            (Self::BodyTooLarge, EgressAuthContext::Bound(bound)) => {
                Some(format!("request body exceeds the {bound}-byte limit"))
            }
            (Self::TokenEndpoint, EgressAuthContext::Origin(origin)) => safe_origin(origin)
                .map(|origin| format!("token endpoint request failed at {origin}")),
            _ => None,
        };
        let message = message.as_deref().unwrap_or(match self {
            Self::Destination => "secret is not allowed at the destination",
            Self::Hold => "hold is not permitted for the secret",
            Self::Network => "network access is not permitted",
            Self::DeletedRevision => "the recorded secret revision was deleted",
            Self::ConsentPending => "secret consent is pending",
            Self::BodyTooLarge => "request body exceeds the limit",
            Self::TokenEndpoint => "token endpoint request failed",
        });
        SerializableHttpErrorCode::InternalError(Some(format!(
            "{EGRESS_AUTH_PREFIX}{}: {message}",
            self.literal()
        )))
    }

    pub fn from_http_error(error: &SerializableHttpErrorCode) -> Option<Self> {
        let SerializableHttpErrorCode::InternalError(Some(text)) = error else {
            return None;
        };
        let (kind, message) = text.strip_prefix(EGRESS_AUTH_PREFIX)?.split_once(": ")?;
        if message.is_empty() {
            return None;
        }
        Self::ALL.into_iter().find(|case| case.literal() == kind)
    }
}

fn safe_path(path: &[String]) -> Option<String> {
    if path.is_empty() || path.len() > 256 {
        return None;
    }
    let mut len = path.len() - 1;
    for segment in path {
        len = len.checked_add(segment.len())?;
        if len > 256
            || segment.is_empty()
            || !segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return None;
        }
    }
    Some(path.join("."))
}

fn safe_origin(origin: &NormalizedHttpTarget) -> Option<String> {
    if !matches!(origin.scheme.as_str(), "http" | "https" | "ws" | "wss")
        || origin.host.is_empty()
        || origin.host.len() > 253
        || !origin.host.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'[' | b']' | b':')
        })
    {
        return None;
    }
    let host = url::Host::parse(&origin.host).ok()?;
    Some(format!("{}://{host}:{}", origin.scheme, origin.port))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base_model::card::network_target::http_target;
    use test_r::test;

    #[test]
    fn egress_auth_context_omits_sensitive_and_unbounded_parts() {
        let mut origin = http_target("https://example.test:8443/path-secret?query-secret").unwrap();
        assert_eq!(
            EgressAuthKind::Destination.http_error(EgressAuthContext::Origin(&origin)),
            SerializableHttpErrorCode::InternalError(Some(
                "golem-egress-auth: destination: secret is not allowed at https://example.test:8443".into()
            ))
        );
        for host in ["user:password@example.test".into(), "x".repeat(254)] {
            origin.host = host;
            assert_eq!(
                EgressAuthKind::Destination.http_error(EgressAuthContext::Origin(&origin)),
                SerializableHttpErrorCode::InternalError(Some(
                    "golem-egress-auth: destination: secret is not allowed at the destination"
                        .into()
                ))
            );
        }
        for path in [vec!["a\nsecret".into()], vec!["x".repeat(256), "y".into()]] {
            assert_eq!(
                EgressAuthKind::Hold.http_error(EgressAuthContext::Path(&path)),
                SerializableHttpErrorCode::InternalError(Some(
                    "golem-egress-auth: hold: hold is not permitted for the secret".into()
                ))
            );
        }
        assert_eq!(
            EgressAuthKind::ConsentPending
                .http_error(EgressAuthContext::Path(&["GitHub".into(), "u_1".into()])),
            SerializableHttpErrorCode::InternalError(Some(
                "golem-egress-auth: consent-pending: consent is pending for GitHub.u_1".into()
            ))
        );
        assert_eq!(
            EgressAuthKind::BodyTooLarge.http_error(EgressAuthContext::Bound(12345)),
            SerializableHttpErrorCode::InternalError(Some(
                "golem-egress-auth: body-too-large: request body exceeds the 12345-byte limit"
                    .into()
            ))
        );
    }

    #[test]
    fn egress_auth_parser_only_accepts_the_exact_internal_error_grammar() {
        for error in [
            SerializableHttpErrorCode::HttpRequestDenied,
            SerializableHttpErrorCode::InternalError(None),
        ] {
            assert_eq!(EgressAuthKind::from_http_error(&error), None);
        }
        for message in [
            "ordinary internal error",
            "golem-egress-authx: hold: denied",
            "golem-egress-auth: unknown: denied",
            "golem-egress-auth: hold:denied",
            "golem-egress-auth: hold: ",
            "golem-egress-auth: Hold: denied",
        ] {
            assert_eq!(
                EgressAuthKind::from_http_error(&SerializableHttpErrorCode::InternalError(Some(
                    message.into()
                )),),
                None
            );
        }
    }
}

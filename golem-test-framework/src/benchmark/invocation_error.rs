// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1

use golem_common::model::invocation_session_public::PublicErrorCode;
use serde::{Deserialize, Serialize};

/// A condition that makes performance samples from a benchmark run unusable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum InvalidReason {
    Cap { cap: String },
    Authentication { route: String, status: u16 },
}

impl std::fmt::Display for InvalidReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cap { cap } => write!(f, "cap exhausted: {cap}"),
            Self::Authentication { route, status } => {
                write!(f, "authentication refused for {route} (HTTP {status})")
            }
        }
    }
}

impl std::error::Error for InvalidReason {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvocationErrorClass {
    Invalid(InvalidReason),
    Failure,
    Overloaded,
}

pub fn classify_client_error(error: &anyhow::Error, route: &str) -> InvocationErrorClass {
    if let Some(reason) = error.downcast_ref::<InvalidReason>() {
        return InvocationErrorClass::Invalid(reason.clone());
    }
    if let Some(error) = error.downcast_ref::<golem_client::Error<golem_client::api::AgentError>>()
    {
        match error {
            golem_client::Error::Item(golem_client::api::AgentError::Error422(body))
                if body.code == "LIMIT_EXCEEDED" =>
            {
                return InvocationErrorClass::Invalid(InvalidReason::Cap {
                    cap: body.error.chars().take(256).collect(),
                });
            }
            _ => {}
        }
        return classify_invocation_error(error.status_code(), route);
    }
    if let Some(error) = error.downcast_ref::<reqwest::Error>() {
        return classify_invocation_error(error.status().map(|status| status.as_u16()), route);
    }
    if let Some(error) = error.downcast_ref::<golem_client::Error<golem_client::api::WorkerError>>()
    {
        if let golem_client::Error::Item(golem_client::api::WorkerError::Error422(body)) = error
            && body.code == "LIMIT_EXCEEDED"
        {
            return InvocationErrorClass::Invalid(InvalidReason::Cap {
                cap: body.error.chars().take(256).collect(),
            });
        }
        return classify_invocation_error(error.status_code(), route);
    }
    if let Some(error) =
        error.downcast_ref::<golem_client::invocation_session::SessionTransportError>()
    {
        use golem_client::invocation_session::SessionTransportError;
        let mut error = error;
        while let SessionTransportError::Unreachable { last_cause, .. } = error {
            error = last_cause;
        }
        match error {
            SessionTransportError::Rejected { code, .. } => {
                return classify_public_error(*code, route);
            }
            SessionTransportError::Connect(tokio_tungstenite::tungstenite::Error::Http(
                response,
            )) => {
                return classify_invocation_error(Some(response.status().as_u16()), route);
            }
            _ => {}
        }
    }
    classify_invocation_error(None, route)
}

pub fn classify_public_error(code: PublicErrorCode, route: &str) -> InvocationErrorClass {
    let status = match code {
        PublicErrorCode::AuthenticationFailed | PublicErrorCode::TokenInvalid => Some(401),
        PublicErrorCode::Unauthorized => Some(403),
        _ => None,
    };
    classify_invocation_error(status, route)
}

/// Classify protocol evidence, not formatted errors or guest-provided text.
pub fn classify_invocation_error(status: Option<u16>, route: &str) -> InvocationErrorClass {
    match status {
        Some(status @ (401 | 403)) => {
            InvocationErrorClass::Invalid(InvalidReason::Authentication {
                route: route
                    .split(['?', '#'])
                    .next()
                    .unwrap()
                    .chars()
                    .take(256)
                    .collect(),
                status,
            })
        }
        Some(503) => InvocationErrorClass::Overloaded,
        _ => InvocationErrorClass::Failure,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    fn generated_client_and_session_errors_keep_structured_evidence() {
        use golem_client::invocation_session::SessionTransportError;
        use golem_client::{Error, api::AgentError};
        use golem_common::model::invocation_session_public::{
            PublicStreamError, PublicStreamOutcome,
        };
        let limit = |code: &str| {
            anyhow::Error::new(Error::Item(AgentError::Error422(
            serde_json::from_value(serde_json::json!({"code": code, "error": "Limit exceeded: monthly compute exhausted"})).unwrap(),
        )))
        };
        assert_eq!(
            classify_client_error(&limit("LIMIT_EXCEEDED"), "/call"),
            InvocationErrorClass::Invalid(InvalidReason::Cap {
                cap: "Limit exceeded: monthly compute exhausted".into()
            })
        );
        assert_eq!(
            classify_client_error(&limit("INVALID_REQUEST"), "/call"),
            InvocationErrorClass::Failure
        );
        let rejected = golem_client::invocation_session::SessionTransportError::Rejected {
            code: PublicErrorCode::Unauthorized,
            message: "refused".into(),
        };
        assert_eq!(
            classify_client_error(&anyhow::Error::new(rejected).context("receive"), "/session"),
            InvocationErrorClass::Invalid(InvalidReason::Authentication {
                route: "/session".into(),
                status: 403
            })
        );
        assert_eq!(
            classify_public_error(PublicErrorCode::InvocationFailed, "/session"),
            InvocationErrorClass::Failure
        );
        let message = "monthly compute exhausted".to_string();
        for error in [
            SessionTransportError::Rejected {
                code: PublicErrorCode::ResourceExhausted,
                message: message.clone(),
            },
            SessionTransportError::StreamTerminal {
                role: "stdout",
                outcome: Box::new(PublicStreamOutcome::Failed {
                    error: PublicStreamError::ResourceExhausted {
                        message: message.clone(),
                    },
                }),
            },
            SessionTransportError::InputStreamFailed {
                sequence: 1,
                error: Box::new(PublicStreamError::ResourceExhausted { message }),
            },
        ] {
            assert_eq!(
                classify_client_error(&anyhow::Error::new(error), "/session"),
                InvocationErrorClass::Failure
            );
        }
        assert_eq!(
            classify_client_error(
                &anyhow::anyhow!("HTTP 401 monthly compute exhausted"),
                "/call"
            ),
            InvocationErrorClass::Failure
        );
    }

    #[test]
    fn invocation_errors_require_protocol_evidence() {
        for cap in ["compute", "memory", "durable storage", "ephemeral storage"] {
            let message = format!("Limit exceeded: monthly {cap} exhausted");
            let body = serde_json::json!({"code": "LIMIT_EXCEEDED", "error": message});
            let errors = [
                anyhow::Error::new(golem_client::Error::Item(
                    golem_client::api::AgentError::Error422(
                        serde_json::from_value(body.clone()).unwrap(),
                    ),
                )),
                anyhow::Error::new(golem_client::Error::Item(
                    golem_client::api::WorkerError::Error422(serde_json::from_value(body).unwrap()),
                )),
            ];
            for error in errors {
                assert_eq!(
                    classify_client_error(&error, "/call"),
                    InvocationErrorClass::Invalid(InvalidReason::Cap {
                        cap: message.clone()
                    })
                );
            }
        }
        for status in [401, 403] {
            assert_eq!(
                classify_invocation_error(Some(status), "/anonymous"),
                InvocationErrorClass::Invalid(InvalidReason::Authentication {
                    route: "/anonymous".into(),
                    status,
                })
            );
        }
        assert_eq!(
            classify_invocation_error(Some(503), "/call"),
            InvocationErrorClass::Overloaded
        );
        for reason in [
            "suspended",
            "timed out",
            "guest error 401",
            "monthly compute exhausted",
        ] {
            assert_eq!(
                classify_client_error(&anyhow::anyhow!(reason), "/call"),
                InvocationErrorClass::Failure
            );
        }
        assert_eq!(
            classify_public_error(PublicErrorCode::ResourceExhausted, "/session"),
            InvocationErrorClass::Failure
        );
        assert_eq!(
            classify_invocation_error(Some(429), "/call"),
            InvocationErrorClass::Failure
        );
    }
}

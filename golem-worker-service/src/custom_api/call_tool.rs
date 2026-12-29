// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1 (https://license.golem.cloud/LICENSE).

use super::call_agent::caller_from_request;
use super::error::RequestHandlerError;
use super::route_resolver::ResolvedRouteEntry;
use super::{ParsedRequestBody, ResponseBody, RichRequest, RouteExecutionResult};
use crate::service::worker::{PublicToolSessionStart, StartedPublicAgentSession, WorkerService};
use anyhow::anyhow;
use futures::StreamExt;
use golem_api_grpc::invocation_session_protocol::InvocationSessionState;
use golem_api_grpc::proto::golem::worker::{
    InvocationRequest, StreamDirection, ToolByteStreamRole, invocation_response,
    invocation_session_completion, invocation_session_result,
};
use golem_common::model::durable_stream::StreamTerminal;
use golem_common::model::invocation_session_public::{
    PublicErrorCode, PublicNativeToolTarget, PublicTypedValue,
};
use golem_common::model::oplog::PublicExternalToolResult;
use golem_common::model::{IdempotencyKey, InvocationRequestKey};
use golem_common::schema::public_json::{PublicSchemaValueError, encode_public_schema_value};
use golem_common::schema::validation::{is_equivalent_cross_graph, validate_value};
use golem_common::schema::{SchemaType, SchemaValue};
use golem_service_base::custom_api::{CallToolBehaviour, RequestBodySchema};
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::auth::surface::Surface;
use http::{HeaderMap, StatusCode};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

pub struct CallToolHandler {
    worker_service: Arc<WorkerService>,
}

impl CallToolHandler {
    pub fn new(worker_service: Arc<WorkerService>) -> Self {
        Self { worker_service }
    }

    pub async fn handle(
        &self,
        request: &mut RichRequest,
        resolved: &ResolvedRouteEntry,
        behaviour: &CallToolBehaviour,
    ) -> Result<RouteExecutionResult, RequestHandlerError> {
        let value = if matches!(
            behaviour.input.graph.resolve_ref(&behaviour.input.graph.root),
            Ok(SchemaType::Record { fields, .. }) if fields.is_empty()
        ) {
            SchemaValue::Record { fields: vec![] }
        } else {
            let ParsedRequestBody::JsonBody(value) = request
                .parse_request_body(&RequestBodySchema::JsonBody {
                    expected: behaviour.input.clone(),
                })
                .await?
            else {
                return Err(RequestHandlerError::invariant_violated(
                    "missing tool input",
                ));
            };
            value
        };
        let input = PublicTypedValue {
            graph: behaviour.input.graph.clone(),
            value: encode_public_schema_value(
                &behaviour.input.graph,
                &behaviour.input.graph.root,
                &value,
                |_, _| {
                    Err(PublicSchemaValueError::new(
                        PublicErrorCode::UnsupportedValue,
                        "HTTP tool input cannot contain capabilities",
                    ))
                },
            )
            .map_err(|error| RequestHandlerError::JsonBodyParsingFailed {
                errors: vec![error.to_string()],
            })?,
        };
        let (_sender, receiver) = mpsc::channel::<InvocationRequest>(1);
        let session = self
            .worker_service
            .invoke_internal_tool_session_v1(
                PublicToolSessionStart {
                    environment_id: resolved.route.environment_id,
                    application: behaviour.application_name.0.clone(),
                    environment: behaviour.environment_name.0.clone(),
                    target: PublicNativeToolTarget::Standalone {},
                    tool_name: behaviour.tool_name.to_string(),
                    command_path: behaviour.command_path.clone(),
                    input,
                    stdin: false,
                    stdout: false,
                    stderr: behaviour.stderr,
                    idempotency_key: IdempotencyKey::fresh().value,
                    attempt_id: uuid::Uuid::new_v4(),
                    expected_deployment_revision: Some(resolved.route.deployment_revision),
                    refuse_provisioned_files: false,
                    env_overlay: Default::default(),
                },
                Box::pin(ReceiverStream::new(receiver)),
                AuthCtx::System,
                caller_from_request(request)?,
                InvocationRequestKey::external(None, None),
                |_| Ok(()),
                Surface::HttpRoute,
            )
            .await
            .map_err(|error| invalid_session(format!("tool admission failed: {error:?}")))?;
        let result = collect_session(session, behaviour.stderr).await?;
        let body = match result {
            PublicExternalToolResult::Failure(_) => {
                return Ok(RouteExecutionResult {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    headers: HeaderMap::new(),
                    body: ResponseBody::NoBody,
                });
            }
            PublicExternalToolResult::Success(result) => match (&behaviour.result, result.result) {
                (None, None) => ResponseBody::PoemBody {
                    body: poem::Body::from_string("null".into()),
                    content_type: Some("application/json"),
                },
                (Some(expected), Some(value)) => {
                    if !is_equivalent_cross_graph(
                        value.graph(),
                        &value.graph().root,
                        &expected.graph,
                        &expected.graph.root,
                    ) {
                        return Err(invalid_session(
                            "tool result schema differs from the deployed schema",
                        ));
                    }
                    validate_value(value.graph(), &value.graph().root, value.value()).map_err(
                        |error| invalid_session(format!("invalid tool result: {error:?}")),
                    )?;
                    ResponseBody::ComponentModelJsonBody { body: *value }
                }
                _ => {
                    return Err(invalid_session(
                        "tool result does not match the deployed command",
                    ));
                }
            },
        };
        let mut headers = HeaderMap::new();
        for header in &behaviour.response_headers {
            headers.append(
                http::HeaderName::from_bytes(header.name.as_bytes())
                    .map_err(|_| invalid_session("invalid compiled response header name"))?,
                header
                    .value
                    .parse()
                    .map_err(|_| invalid_session("invalid compiled response header value"))?,
            );
        }
        Ok(RouteExecutionResult {
            status: StatusCode::OK,
            headers,
            body,
        })
    }
}

fn invalid_session(message: impl std::fmt::Display) -> RequestHandlerError {
    RequestHandlerError::InternalError(anyhow!("HTTP tool session failed: {message}"))
}

async fn collect_session(
    mut session: StartedPublicAgentSession,
    stderr: bool,
) -> Result<PublicExternalToolResult, RequestHandlerError> {
    let mut state = InvocationSessionState::default();
    state
        .validate_trusted_request(&session.initial_request)
        .map_err(invalid_session)?;
    let mut stderr_stream = None;
    let mut stderr_finished = !stderr;
    let mut stderr_failed = false;
    let mut result = None;
    while let Some(response) = session.responses.next().await {
        let response = response.map_err(invalid_session)?;
        state
            .validate_response(&response)
            .map_err(invalid_session)?;
        match response.response {
            Some(invocation_response::Response::Accepted(accepted)) => {
                if accepted.stream_mappings.len() != usize::from(stderr)
                    || accepted.stream_mappings.iter().any(|mapping| {
                        mapping.tool_byte_stream_role != Some(ToolByteStreamRole::Stderr as i32)
                    })
                {
                    return Err(invalid_session(
                        "tool byte stream mappings differ from the request",
                    ));
                }
                stderr_stream = accepted
                    .stream_mappings
                    .first()
                    .map(|mapping| mapping.transport_stream_id);
            }
            Some(invocation_response::Response::OutputItem(item)) => {
                if stderr_stream != Some(item.transport_stream_id) {
                    return Err(invalid_session("unexpected tool output stream"));
                }
                if item.packed_u8.is_empty()
                    && !matches!(
                        item.value
                            .map(SchemaValue::try_from)
                            .transpose()
                            .map_err(invalid_session)?,
                        Some(SchemaValue::U8(_))
                    )
                {
                    return Err(invalid_session("tool stderr contains a non-byte value"));
                }
                // Explicit plain-mode stderr is internal and is drained without buffering.
            }
            Some(invocation_response::Response::StreamEnd(end)) => {
                if stderr_stream != Some(end.transport_stream_id)
                    || end.direction != StreamDirection::Output as i32
                {
                    return Err(invalid_session("unexpected tool stream terminal"));
                }
                let terminal = StreamTerminal::try_from(
                    end.outcome
                        .ok_or_else(|| invalid_session("missing stderr terminal outcome"))?,
                )
                .map_err(invalid_session)?;
                stderr_failed = !matches!(terminal, StreamTerminal::Finished);
                stderr_finished = true;
            }
            Some(invocation_response::Response::Result(value)) => {
                let Some(invocation_session_result::Result::ToolResult(value)) = value.result
                else {
                    return Err(invalid_session("tool returned an agent result"));
                };
                result = Some(PublicExternalToolResult::try_from(value).map_err(invalid_session)?);
            }
            Some(invocation_response::Response::Finished(completion)) => {
                if !stderr_finished || stderr_failed {
                    return Err(invalid_session("tool stderr did not finish successfully"));
                }
                if !matches!(
                    completion.outcome,
                    Some(invocation_session_completion::Outcome::Success(_))
                ) {
                    return Err(invalid_session("tool invocation failed"));
                }
                return result.ok_or_else(|| invalid_session("tool completed without a result"));
            }
            Some(invocation_response::Response::Rejected(_)) => {
                return Err(invalid_session("tool invocation rejected"));
            }
            _ => return Err(invalid_session("unexpected tool session frame")),
        }
    }
    Err(invalid_session("tool session ended before completion"))
}

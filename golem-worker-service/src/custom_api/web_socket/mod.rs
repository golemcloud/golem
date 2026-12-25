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

//! `webSocket` routes. Each connection is one invocation: its messages are the items of the
//! invocation's item streams.
//!
//! The handshake decides for the route caller and starts the invocation before it answers, so a
//! refused client never has an open socket, and the `101` names the invocation.

mod bridge;
mod messages;

use super::call_agent::{
    CallAgentHandler, caller_from_request, route_agent_binding, validate_query_parameters,
};
use super::durable_streams::{decide_start, response, streaming_method_input};
use super::error::RequestHandlerError;
use super::http_session::{HttpSession, HttpSessionError, HttpSessionEvent, HttpSessionLimits};
use super::raw_handler::{accepted_invocation, map_session_error};
use super::route_authority::RouteAuthority;
use super::route_resolver::ResolvedRouteEntry;
use super::{ResponseBody, RichRequest, RouteExecutionResult};
use crate::config::InvocationSessionConfig;
use crate::metrics::{ActiveHttpApiStream, HttpApiStreamKind};
use crate::service::worker::{AgentBinding, WorkerService};
use golem_api_grpc::proto::golem::worker as proto;
use golem_common::model::agent::InvocationFreshnessDisposition;
use golem_common::model::{AgentId, InvocationRequestKey};
use golem_service_base::custom_api::CallAgentBehaviour;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::auth::surface::Surface;
use http::{HeaderValue, StatusCode, header};
use messages::ItemStreams;
use poem::web::websocket::WebSocket;
use poem::{FromRequest, IntoResponse, RequestBody};
use std::sync::Arc;

pub(super) struct WebSocketHandler {
    worker_service: Arc<WorkerService>,
    call_agent: Arc<CallAgentHandler>,
    limits: HttpSessionLimits,
    config: InvocationSessionConfig,
    route_authority: Arc<RouteAuthority>,
}

/// An invocation that a connection serves, whatever its target is. The input streams of `start`
/// have the transport IDs 0, 1, … in the order of `inputs`.
struct Served {
    agent: AgentId,
    start: proto::InvocationStart,
    inputs: ItemStreams,
    outputs: ItemStreams,
}

impl WebSocketHandler {
    pub(super) fn new(
        worker_service: Arc<WorkerService>,
        call_agent: Arc<CallAgentHandler>,
        limits: HttpSessionLimits,
        config: InvocationSessionConfig,
        route_authority: Arc<RouteAuthority>,
    ) -> Self {
        Self {
            worker_service,
            call_agent,
            limits,
            config,
            route_authority,
        }
    }

    /// Serves a handshake on the `webSocket` route of an agent method.
    pub(super) async fn handle(
        &self,
        request: &mut RichRequest,
        route: &ResolvedRouteEntry,
        behaviour: &CallAgentBehaviour,
    ) -> Result<RouteExecutionResult, RequestHandlerError> {
        // Browsers do not apply CORS to a WebSocket, so the server has to check the origin.
        if let Some(origin) = request.origin()?
            && !route
                .route
                .cors
                .allowed_patterns
                .iter()
                .any(|pattern| pattern.matches(origin))
        {
            return Ok(response(StatusCode::FORBIDDEN));
        }
        let Ok(web_socket) =
            WebSocket::from_request(&request.underlying, &mut RequestBody::default()).await
        else {
            return Ok(upgrade_required());
        };
        validate_query_parameters(request, behaviour, &[])?;
        let (mut start, agent_id) = self.method_start(request, route, behaviour).await?;
        if let Some(denied) = decide_start(
            &self.worker_service,
            &self.route_authority,
            request,
            route,
            behaviour,
            &agent_id,
            &mut start,
        )
        .await?
        {
            return Ok(denied);
        }
        let served = Served {
            agent: agent_id,
            start,
            inputs: ItemStreams::inputs(&behaviour.method_input).map_err(anyhow::Error::msg)?,
            outputs: ItemStreams::outputs(&behaviour.expected_agent_response)
                .map_err(anyhow::Error::msg)?,
        };
        self.upgrade(web_socket, request, route, served).await
    }

    async fn method_start(
        &self,
        request: &mut RichRequest,
        route: &ResolvedRouteEntry,
        behaviour: &CallAgentBehaviour,
    ) -> Result<(proto::InvocationStart, AgentId), RequestHandlerError> {
        let binding = route_agent_binding(request, route, &behaviour.agent_selection, |_| {
            AgentBinding::Fresh
        })?;
        let constructor = if matches!(binding, AgentBinding::Id(_)) {
            None
        } else {
            Some(CallAgentHandler::route_constructor(
                route,
                &behaviour.agent_type,
                &behaviour.constructor_input,
                &behaviour.constructor_parameters,
            )?)
        };
        let input = streaming_method_input(&self.call_agent, request, route, behaviour).await?;
        // A reconnection is a new invocation, so the key is new for each connection.
        let request_key = InvocationRequestKey::external(None, None);
        let (target, _, freshness) = self
            .worker_service
            .bound_invocation_target(
                behaviour.component_id,
                &behaviour.agent_type,
                constructor.as_ref(),
                binding,
                &request_key,
                &behaviour.method_name,
                &AuthCtx::System,
                Surface::HttpRoute,
            )
            .await?;
        let mut start = proto::InvocationStart {
            method_name: Some(behaviour.method_name.clone()),
            input: Some(input),
            allow_streams: true,
            input_ends_with_connection: true,
            request_key: Some(request_key.into()),
            context: Some(proto::InvocationContext {
                parent: None,
                env: Default::default(),
                tracing: Some(request.invocation_context().into()),
            }),
            auth_ctx: Some(AuthCtx::System.into()),
            caller: Some(caller_from_request(request)?.into()),
            environment_id: Some(route.route.environment_id.into()),
            component_owner_account_id: Some(route.route.account_id.into()),
            mode: proto::AgentInvocationMode::Await as i32,
            freshness_disposition: match freshness {
                InvocationFreshnessDisposition::MayExist => {
                    proto::InvocationFreshnessDisposition::MayExist
                }
                InvocationFreshnessDisposition::KnownFresh => {
                    proto::InvocationFreshnessDisposition::KnownFresh
                }
            } as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            ..Default::default()
        };
        target.apply(&mut start);
        Ok((start, target.agent_id))
    }

    /// Starts the invocation and answers the handshake once the executor has accepted it. The
    /// caller has decided that the start is allowed.
    async fn upgrade(
        &self,
        web_socket: WebSocket,
        request: &mut RichRequest,
        route: &ResolvedRouteEntry,
        served: Served,
    ) -> Result<RouteExecutionResult, RequestHandlerError> {
        let mut session = HttpSession::connect(
            served.agent,
            served.start,
            self.worker_service.clone(),
            self.limits.clone(),
        )
        .map_err(map_session_error)?;
        // A busy agent accepts the invocation long before it runs it, and names it already then.
        let accepted = match session.events.recv().await {
            Some(HttpSessionEvent::QueuedAccepted(accepted))
            | Some(HttpSessionEvent::Accepted(accepted)) => accepted,
            Some(HttpSessionEvent::Error(HttpSessionError::Rejected(Some(error)))) => {
                return Err(RequestHandlerError::AgentInvocationFailed((*error).into()));
            }
            Some(HttpSessionEvent::Error(error)) => {
                tracing::warn!(?error, "WebSocket route invocation could not start");
                return Err(map_session_error(error));
            }
            _ => return Err(RequestHandlerError::RawBadGateway),
        };
        request.accepted_invocation =
            Some(accepted_invocation(accepted, route.route.environment_id)?);

        let config = self.config.clone();
        let (inputs, outputs) = (served.inputs, served.outputs);
        let upgraded = web_socket
            .config(config.websocket.websocket_config())
            .on_upgrade(move |socket| async move {
                let _active = ActiveHttpApiStream::open(HttpApiStreamKind::WebSocketRoute);
                bridge::serve(session, socket, inputs, outputs, &config).await;
            })
            .into_response();
        Ok(RouteExecutionResult {
            status: upgraded.status(),
            headers: upgraded.headers().clone(),
            body: ResponseBody::NoBody,
        })
    }
}

/// The answer to a request that is not a WebSocket handshake of the supported version.
fn upgrade_required() -> RouteExecutionResult {
    let mut result = response(StatusCode::UPGRADE_REQUIRED);
    for (name, value) in [
        (header::CONNECTION, "upgrade"),
        (header::UPGRADE, "websocket"),
        (header::SEC_WEBSOCKET_VERSION, "13"),
    ] {
        result.headers.insert(name, HeaderValue::from_static(value));
    }
    result
}

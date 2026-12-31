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

//! `sse` routes: a `GET` starts an invocation and streams its one output to a plain
//! `EventSource`, and a `GET` with `Last-Event-ID` resumes that stream and never starts anything.
//!
//! Such an invocation is a stream session whose ID only the event IDs carry. An event ID is a
//! signed [`RouteCursor`]. An ID that this route did not issue, an invocation that no longer
//! exists, and a caller without the read grant all get the same answer.
//!
//! [`DurableStreamsHandler::handle_sse`] owns this protocol for every kind of target. An
//! [`SseTarget`] owns what depends on the target: its arguments, its agent and its access
//! decisions.

use super::super::error::RequestHandlerError;
use super::super::route_resolver::ResolvedRouteEntry;
use super::super::{ResponseBody, RichRequest, RouteExecutionResult};
use super::access::decide_start;
use super::load::LiveReaderPermit;
use super::read::sse_body;
use super::sse_events::{sse_events, sse_start_event};
use super::{
    DurableStreamsHandler, MAX_BYTES, MAX_ITEMS, rejection_response, response,
    route_stream_load_key,
};
use crate::custom_api::call_agent::validate_query_parameters;
use crate::invocation_session_token::RouteCursor;
use crate::metrics::{ActiveHttpApiStream, HttpApiStreamKind};
use crate::service::worker::{AcceptedInvocation, RoutedTarget};
use futures::StreamExt;
use golem_api_grpc::proto::golem::worker::InvocationStart;
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    ReadStreamSlotRequest, ReadStreamSlotSuccess, StreamSlotReadAdmission,
};
use golem_common::model::durable_stream::durable_stream_route_scope;
use golem_common::model::invocation_session_public::new_durable_stream_session_id;
use golem_common::model::{AgentId, InvocationId, OwnedInvocationId};
use golem_service_base::custom_api::{CallAgentBehaviour, PathSegment};
use golem_service_base::model::auth::AuthCtx;
use http::{HeaderName, HeaderValue, StatusCode};
use sha2::{Digest, Sha256};
use std::future::Future;
use uuid::Uuid;

const LAST_EVENT_ID: HeaderName = HeaderName::from_static("last-event-id");

/// What an `sse` route invokes. Its invocations are stream sessions with one output stream.
///
/// A start calls [`prepare_start`](Self::prepare_start), [`decide_start`](Self::decide_start) and
/// [`accept_start`](Self::accept_start), in this order. A resume calls
/// [`find_agent`](Self::find_agent) and [`decide_read`](Self::decide_read). Both decisions return
/// the answer of a denial.
pub trait SseTarget: Sync {
    /// A prepared start.
    type Start: Send;

    /// The method that the route invokes. A read finds only invocations of this method.
    fn method_name(&self) -> &str;

    /// Reads the arguments of a new invocation in `session`, and selects the agent that runs it.
    /// Starts nothing.
    fn prepare_start(
        &self,
        handler: &DurableStreamsHandler,
        request: &mut RichRequest,
        route: &ResolvedRouteEntry,
        session: &str,
    ) -> impl Future<Output = Result<(AgentId, Self::Start), RequestHandlerError>> + Send;

    fn decide_start(
        &self,
        handler: &DurableStreamsHandler,
        request: &RichRequest,
        route: &ResolvedRouteEntry,
        agent_id: &AgentId,
        start: &mut Self::Start,
    ) -> impl Future<Output = Result<Option<RouteExecutionResult>, RequestHandlerError>> + Send;

    /// Starts the invocation and returns its ID.
    fn accept_start(
        &self,
        handler: &DurableStreamsHandler,
        request: &mut RichRequest,
        route: &ResolvedRouteEntry,
        session: &str,
        start: Self::Start,
    ) -> impl Future<Output = Result<Uuid, RequestHandlerError>> + Send;

    /// The agent that the URL of `request` selects for the invocation of `session` in `scope`.
    fn find_agent(
        &self,
        handler: &DurableStreamsHandler,
        request: &RichRequest,
        route: &ResolvedRouteEntry,
        scope: &str,
        session: &str,
    ) -> impl Future<Output = Result<AgentId, RequestHandlerError>> + Send;

    /// Decides whether the caller may read the invocation that `resolved` describes.
    fn decide_read(
        &self,
        handler: &DurableStreamsHandler,
        request: &RichRequest,
        route: &ResolvedRouteEntry,
        agent_id: &AgentId,
        resolved: &ReadStreamSlotSuccess,
    ) -> impl Future<Output = Result<Option<RouteExecutionResult>, RequestHandlerError>> + Send;
}

impl SseTarget for CallAgentBehaviour {
    type Start = (RoutedTarget, InvocationStart);

    fn method_name(&self) -> &str {
        &self.method_name
    }

    async fn prepare_start(
        &self,
        handler: &DurableStreamsHandler,
        request: &mut RichRequest,
        route: &ResolvedRouteEntry,
        session: &str,
    ) -> Result<(AgentId, Self::Start), RequestHandlerError> {
        // Only a start reads the method's arguments. A resume keeps the URL of its start, which a
        // later deployment of the route can bind in another way.
        validate_query_parameters(request, self, &[])?;
        let target = handler
            .session_target(request, route, self, &super::route_scope(route), session)
            .await?;
        let start = handler
            .invocation_start(request, route, self, &target, session)
            .await?;
        Ok((target.agent_id, (target, start)))
    }

    async fn decide_start(
        &self,
        handler: &DurableStreamsHandler,
        request: &RichRequest,
        route: &ResolvedRouteEntry,
        agent_id: &AgentId,
        (_, start): &mut Self::Start,
    ) -> Result<Option<RouteExecutionResult>, RequestHandlerError> {
        decide_start(
            &handler.worker_service,
            &handler.route_authority,
            request,
            route,
            self,
            agent_id,
            false,
            start,
        )
        .await
    }

    async fn accept_start(
        &self,
        handler: &DurableStreamsHandler,
        request: &mut RichRequest,
        route: &ResolvedRouteEntry,
        session: &str,
        (target, start): Self::Start,
    ) -> Result<Uuid, RequestHandlerError> {
        let created = handler
            .create_started(request, route, &target, session, None, start)
            .await?;
        Ok(created
            .invocation_key
            .ok_or_else(|| anyhow::anyhow!("created stream session has no invocation identity"))?
            .into())
    }

    async fn find_agent(
        &self,
        handler: &DurableStreamsHandler,
        request: &RichRequest,
        route: &ResolvedRouteEntry,
        scope: &str,
        session: &str,
    ) -> Result<AgentId, RequestHandlerError> {
        Ok(handler
            .session_target(request, route, self, scope, session)
            .await?
            .agent_id)
    }

    async fn decide_read(
        &self,
        handler: &DurableStreamsHandler,
        request: &RichRequest,
        route: &ResolvedRouteEntry,
        agent_id: &AgentId,
        resolved: &ReadStreamSlotSuccess,
    ) -> Result<Option<RouteExecutionResult>, RequestHandlerError> {
        handler
            .decide_read(request, route, self, agent_id, resolved, false)
            .await
    }
}

impl DurableStreamsHandler {
    /// Serves a `GET` of an `sse` route that invokes `target`.
    pub async fn handle_sse(
        &self,
        request: &mut RichRequest,
        route: &ResolvedRouteEntry,
        target: &impl SseTarget,
    ) -> Result<RouteExecutionResult, RequestHandlerError> {
        let mut event_ids = request.headers().get_all(LAST_EVENT_ID).iter();
        match (event_ids.next(), event_ids.next()) {
            (None, _) => self.start_events(request, route, target).await,
            (Some(event_id), None) => {
                let cursor = event_id
                    .to_str()
                    .ok()
                    .and_then(|event_id| self.cursor_keys.verify_route_cursor(event_id).ok())
                    .filter(|cursor| *cursor.route() == route_digest(&route.route.path));
                match cursor {
                    Some(cursor) => self.resume_events(request, route, target, cursor).await,
                    None => Ok(response(StatusCode::NOT_FOUND)),
                }
            }
            (Some(_), Some(_)) => Ok(response(StatusCode::NOT_FOUND)),
        }
    }

    async fn start_events(
        &self,
        request: &mut RichRequest,
        route: &ResolvedRouteEntry,
        target: &impl SseTarget,
    ) -> Result<RouteExecutionResult, RequestHandlerError> {
        let session = new_durable_stream_session_id();
        let (agent_id, mut start) = target.prepare_start(self, request, route, &session).await?;
        if let Some(denied) = target
            .decide_start(self, request, route, &agent_id, &mut start)
            .await?
        {
            return Ok(denied);
        }
        // A reader over the limit is refused before it starts an invocation.
        let permit = match self.event_reader_permit(route, &agent_id, &session) {
            Ok(permit) => permit,
            Err(rejected) => return Ok(rejected),
        };
        let invocation_id = target
            .accept_start(self, request, route, &session, start)
            .await?;
        let cursor = RouteCursor::new(
            route_digest(&route.route.path),
            route.route.deployment_revision.get(),
            route.route.route_id as u64,
            session,
            invocation_id,
        );
        let start_event = sse_start_event(
            &self
                .cursor_keys
                .sign_route_cursor(&cursor)
                .map_err(anyhow::Error::from)?,
        );
        let read = event_read(route, target.method_name(), &agent_id, &cursor);
        Ok(self.events(agent_id, read, cursor, permit, start_event))
    }

    async fn resume_events(
        &self,
        request: &mut RichRequest,
        route: &ResolvedRouteEntry,
        target: &impl SseTarget,
        cursor: RouteCursor,
    ) -> Result<RouteExecutionResult, RequestHandlerError> {
        let agent_id = target
            .find_agent(
                self,
                request,
                route,
                &cursor_scope(route, &cursor),
                cursor.session(),
            )
            .await?;
        let read = event_read(route, target.method_name(), &agent_id, &cursor);
        let resolved = self
            .read_slot_request(
                &agent_id,
                ReadStreamSlotRequest {
                    from_offset: Vec::new(),
                    max_items: 0,
                    wait_millis: 0,
                    admission: StreamSlotReadAdmission::Head as i32,
                    invocation_key: None,
                    await_outcome: false,
                    ..read.clone()
                },
            )
            .await?;
        // A cursor of another agent of the route finds no session or another invocation.
        let Some(resolved) =
            resolved.filter(|resolved| resolved.invocation_key == read.invocation_key)
        else {
            return Ok(response(StatusCode::NOT_FOUND));
        };
        // The end event carries the invocation's outcome and result, so the whole resume needs
        // the invocation, not only its stream.
        if let Some(denied) = target
            .decide_read(self, request, route, &agent_id, &resolved)
            .await?
        {
            return Ok(denied);
        }
        request.accepted_invocation = Some(AcceptedInvocation {
            id: OwnedInvocationId::new(agent_id, InvocationId(cursor.invocation_id())),
            environment_id: route.route.environment_id,
        });
        if cursor.ended() {
            // The answer that makes an `EventSource` stop reconnecting.
            return Ok(response(StatusCode::NO_CONTENT));
        }
        let permit = match self.event_reader_permit(route, &agent_id, cursor.session()) {
            Ok(permit) => permit,
            Err(rejected) => return Ok(rejected),
        };
        Ok(self.events(agent_id, read, cursor, permit, Vec::new()))
    }

    fn event_reader_permit(
        &self,
        route: &ResolvedRouteEntry,
        agent_id: &AgentId,
        session: &str,
    ) -> Result<LiveReaderPermit, RouteExecutionResult> {
        let key = route_stream_load_key(
            route.route.environment_id,
            route.route.deployment_revision,
            route.route.route_id,
            agent_id,
            session,
            "",
        );
        self.limiter
            .try_acquire_reader(&key, None)
            .map_err(rejection_response)
    }

    /// The response that sends `prelude` and then the events of the slot that `read` names, from
    /// its offset.
    fn events(
        &self,
        agent_id: AgentId,
        mut read: ReadStreamSlotRequest,
        cursor: RouteCursor,
        permit: LiveReaderPermit,
        prelude: Vec<u8>,
    ) -> RouteExecutionResult {
        read.wait_millis = self.long_poll_timeout.as_millis() as u64;
        let keys = self.cursor_keys.clone();
        let events = sse_body(
            self.worker_service.clone(),
            agent_id,
            read,
            None,
            (
                Some(permit),
                ActiveHttpApiStream::open(HttpApiStreamKind::RouteSse),
            ),
            move |batch| {
                sse_events(batch, |offset, ended| {
                    Ok(keys
                        .sign_route_cursor(&cursor.at(offset, ended))
                        .map_err(anyhow::Error::from)?)
                })
            },
        );
        let mut result = response(StatusCode::OK);
        result.headers.insert(
            HeaderName::from_static("x-content-type-options"),
            HeaderValue::from_static("nosniff"),
        );
        result.body = ResponseBody::PoemBody {
            body: poem::Body::from_bytes_stream(
                futures::stream::iter((!prelude.is_empty()).then(|| Ok(prelude.into())))
                    .chain(events),
            ),
            content_type: Some("text/event-stream"),
        };
        result
    }
}

/// The digest of the route's path without the names of its variables, which a later deployment can
/// change while the URL of a started stream still selects the route. Literals are percent-encoded,
/// so that a literal with braces differs from a variable.
fn route_digest(path: &[PathSegment]) -> [u8; 32] {
    let mut digest = Sha256::new();
    for segment in path {
        match segment {
            PathSegment::Literal { value } => {
                digest.update(format!("/{}", urlencoding::encode(value)))
            }
            PathSegment::Variable { .. } => digest.update("/{}"),
            PathSegment::CatchAll { .. } => digest.update("/{*}"),
        }
    }
    digest.finalize().into()
}

/// The scope that the invocation's session was created in, which a later deployment of the route
/// does not change.
fn cursor_scope(route: &ResolvedRouteEntry, cursor: &RouteCursor) -> String {
    durable_stream_route_scope(
        &route.route.environment_id.to_string(),
        &cursor.deployment_revision().to_string(),
        &cursor.route_id().to_string(),
    )
}

/// The read of the invocation's output from the position of `cursor`.
fn event_read(
    route: &ResolvedRouteEntry,
    method_name: &str,
    agent_id: &AgentId,
    cursor: &RouteCursor,
) -> ReadStreamSlotRequest {
    ReadStreamSlotRequest {
        agent_id: Some((*agent_id).into()),
        environment_id: Some(route.route.environment_id.into()),
        auth_ctx: Some(AuthCtx::System.into()),
        route_scope: cursor_scope(route, cursor),
        session: cursor.session().to_owned(),
        // The invocation's only slot. The executor finds it in the component revision that the
        // invocation runs, because a later deployment can give the slot another name.
        slot: String::new(),
        from_offset: cursor.offset().to_vec(),
        max_items: MAX_ITEMS,
        max_bytes: MAX_BYTES,
        wait_millis: 0,
        expected_method: method_name.to_owned(),
        admission: StreamSlotReadAdmission::Continuation as i32,
        invocation_key: Some(cursor.invocation_id().into()),
        await_outcome: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    fn a_route_digest_distinguishes_segment_kinds_but_not_variable_names() {
        let literal = |value: &str| PathSegment::Literal {
            value: value.into(),
        };
        let variable = |name: &str| PathSegment::Variable {
            display_name: name.into(),
        };
        let catch_all = |name: &str| PathSegment::CatchAll {
            display_name: name.into(),
        };
        let digest = |segment| route_digest(&[literal("events"), segment]);

        assert_eq!(digest(variable("count")), digest(variable("limit")));
        assert_eq!(digest(catch_all("path")), digest(catch_all("rest")));

        let different = [
            variable("id"),
            catch_all("id"),
            literal("id"),
            literal("{}"),
            literal("{*}"),
            literal("{id}"),
            literal("%7B%7D"),
            literal("%7B%2A%7D"),
        ]
        .map(digest);
        for (index, one) in different.iter().enumerate() {
            assert!(!different[..index].contains(one), "{index}");
        }
    }
}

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

use super::super::error::RequestHandlerError;
use super::super::route_resolver::ResolvedRouteEntry;
use super::super::{ResponseBody, RichRequest, RouteExecutionResult};
use super::encoding::{sse_events, sse_start_event};
use super::load::LiveReaderPermit;
use super::read::sse_body;
use super::{
    DurableStreamsHandler, MAX_BYTES, MAX_ITEMS, rejection_response, response,
    route_stream_load_key,
};
use crate::custom_api::call_agent::validate_query_parameters;
use crate::invocation_session_token::RouteCursor;
use crate::metrics::{ActiveHttpApiStream, HttpApiStreamKind};
use crate::service::worker::AcceptedInvocation;
use futures::StreamExt;
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    ReadStreamSlotRequest, StreamSlotReadAdmission,
};
use golem_common::model::durable_stream::durable_stream_route_scope;
use golem_common::model::invocation_session_public::new_durable_stream_session_id;
use golem_common::model::{AgentId, InvocationId, OwnedInvocationId};
use golem_common::schema::{OutputSchema, SchemaType};
use golem_service_base::custom_api::{CallAgentBehaviour, PathSegment};
use golem_service_base::model::auth::AuthCtx;
use http::{HeaderName, HeaderValue, StatusCode};
use uuid::Uuid;

const LAST_EVENT_ID: HeaderName = HeaderName::from_static("last-event-id");

impl DurableStreamsHandler {
    /// Serves a `GET` of an `sse` route.
    pub async fn handle_sse(
        &self,
        request: &mut RichRequest,
        route: &ResolvedRouteEntry,
        behaviour: &CallAgentBehaviour,
    ) -> Result<RouteExecutionResult, RequestHandlerError> {
        let mut event_ids = request.headers().get_all(LAST_EVENT_ID).iter();
        match (event_ids.next(), event_ids.next()) {
            (None, _) => self.start_events(request, route, behaviour).await,
            (Some(event_id), None) => {
                let cursor = event_id
                    .to_str()
                    .ok()
                    .and_then(|event_id| self.cursor_keys.verify_route_cursor(event_id).ok())
                    .filter(|cursor| cursor.route == route_template(&route.route.path));
                match cursor {
                    Some(cursor) => self.resume_events(request, route, behaviour, cursor).await,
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
        behaviour: &CallAgentBehaviour,
    ) -> Result<RouteExecutionResult, RequestHandlerError> {
        // Only a start reads the method's arguments. A resume keeps the URL of its start, which a
        // later deployment of the route can bind in another way.
        validate_query_parameters(request, behaviour, &[])?;
        let session = new_durable_stream_session_id();
        let target = self
            .session_target(
                request,
                route,
                behaviour,
                &super::route_scope(route),
                &session,
            )
            .await?;
        let mut start = self
            .invocation_start(request, route, behaviour, &target, &session)
            .await?;
        if let Some(denied) = self
            .decide_start(request, route, behaviour, &target.agent_id, &mut start)
            .await?
        {
            return Ok(denied);
        }
        let mut cursor = RouteCursor {
            route: route_template(&route.route.path),
            deployment_revision: route.route.deployment_revision.get(),
            route_id: route.route.route_id as u64,
            session,
            invocation_id: Uuid::nil(),
            offset: Vec::new(),
            ended: false,
        };
        // A reader over the limit is refused before it starts an invocation.
        let permit = match self.event_reader_permit(route, &target.agent_id, &cursor) {
            Ok(permit) => permit,
            Err(rejected) => return Ok(rejected),
        };
        let created = self
            .create_started(request, route, &target, &cursor.session, None, start)
            .await?;
        cursor.invocation_id = created
            .invocation_key
            .ok_or_else(|| anyhow::anyhow!("created stream session has no invocation identity"))?
            .into();
        let start_event = sse_start_event(&self.event_id(&cursor)?);
        let read = event_read(route, behaviour, &target.agent_id, &cursor)?;
        Ok(self.events(target.agent_id, read, cursor, permit, start_event))
    }

    async fn resume_events(
        &self,
        request: &mut RichRequest,
        route: &ResolvedRouteEntry,
        behaviour: &CallAgentBehaviour,
        cursor: RouteCursor,
    ) -> Result<RouteExecutionResult, RequestHandlerError> {
        let agent_id = self
            .session_target(
                request,
                route,
                behaviour,
                &cursor_scope(route, &cursor),
                &cursor.session,
            )
            .await?
            .agent_id;
        let read = event_read(route, behaviour, &agent_id, &cursor)?;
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
        if let Some(denied) = self
            .decide_read(request, route, behaviour, &agent_id, &resolved, false)
            .await?
        {
            return Ok(denied);
        }
        request.accepted_invocation = Some(AcceptedInvocation {
            id: OwnedInvocationId::new(agent_id, InvocationId(cursor.invocation_id)),
            environment_id: route.route.environment_id,
        });
        if cursor.ended {
            // The answer that makes an `EventSource` stop reconnecting.
            return Ok(response(StatusCode::NO_CONTENT));
        }
        let permit = match self.event_reader_permit(route, &agent_id, &cursor) {
            Ok(permit) => permit,
            Err(rejected) => return Ok(rejected),
        };
        Ok(self.events(agent_id, read, cursor, permit, Vec::new()))
    }

    fn event_reader_permit(
        &self,
        route: &ResolvedRouteEntry,
        agent_id: &AgentId,
        cursor: &RouteCursor,
    ) -> Result<LiveReaderPermit, RouteExecutionResult> {
        let key = route_stream_load_key(
            route.route.environment_id,
            route.route.deployment_revision,
            route.route.route_id,
            agent_id,
            &cursor.session,
            "",
        );
        self.limiter
            .try_acquire_reader(&key, None)
            .map_err(rejection_response)
    }

    /// The response that sends `prelude` and then the events of the slot that `read` names, from
    /// its offset. It knows only the slot, so it serves any target whose output is a slot.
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
                    let cursor = RouteCursor {
                        offset: offset.to_vec(),
                        ended,
                        ..cursor.clone()
                    };
                    Ok(keys
                        .sign_route_cursor(&cursor)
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

    fn event_id(&self, cursor: &RouteCursor) -> Result<String, RequestHandlerError> {
        Ok(self
            .cursor_keys
            .sign_route_cursor(cursor)
            .map_err(anyhow::Error::from)?)
    }
}

/// The path of the route without the names of its variables, which a later deployment can change
/// while the URL of a started stream still selects the route. Literals are percent-encoded, so that
/// a literal with braces differs from a variable.
fn route_template(path: &[PathSegment]) -> String {
    path.iter()
        .map(|segment| match segment {
            PathSegment::Literal { value } => format!("/{}", urlencoding::encode(value)),
            PathSegment::Variable { .. } => "/{}".to_string(),
            PathSegment::CatchAll { .. } => "/{*}".to_string(),
        })
        .collect()
}

/// The scope that the invocation's session was created in, which a later deployment of the route
/// does not change.
fn cursor_scope(route: &ResolvedRouteEntry, cursor: &RouteCursor) -> String {
    durable_stream_route_scope(
        &route.route.environment_id.to_string(),
        &cursor.deployment_revision.to_string(),
        &cursor.route_id.to_string(),
    )
}

/// The read of the route's output from the position of `cursor`.
fn event_read(
    route: &ResolvedRouteEntry,
    behaviour: &CallAgentBehaviour,
    agent_id: &AgentId,
    cursor: &RouteCursor,
) -> Result<ReadStreamSlotRequest, RequestHandlerError> {
    Ok(ReadStreamSlotRequest {
        agent_id: Some((*agent_id).into()),
        environment_id: Some(route.route.environment_id.into()),
        auth_ctx: Some(AuthCtx::System.into()),
        route_scope: cursor_scope(route, cursor),
        session: cursor.session.clone(),
        slot: output_slot(behaviour)?.to_owned(),
        from_offset: cursor.offset.clone(),
        max_items: MAX_ITEMS,
        max_bytes: MAX_BYTES,
        wait_millis: 0,
        expected_method: behaviour.method_name.clone(),
        admission: StreamSlotReadAdmission::Continuation as i32,
        invocation_key: Some(cursor.invocation_id.into()),
        await_outcome: true,
    })
}

/// The slot of the method's one output stream, which the deployment checked: the result, or one
/// field of the result record.
fn output_slot(behaviour: &CallAgentBehaviour) -> Result<&str, RequestHandlerError> {
    let output = &behaviour.expected_agent_response;
    let resolve = |ty| {
        output
            .graph
            .resolve_ref(ty)
            .map_err(|error| anyhow::anyhow!(error.to_string()))
    };
    if let OutputSchema::Single(ty) = &output.output_schema {
        match resolve(ty)? {
            SchemaType::Stream { .. } => return Ok("$result"),
            SchemaType::Record { fields, .. } => {
                for field in fields {
                    if matches!(resolve(&field.body)?, SchemaType::Stream { .. }) {
                        return Ok(&field.name);
                    }
                }
            }
            _ => {}
        }
    }
    Err(anyhow::anyhow!("sse route has no output stream").into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    fn a_route_template_distinguishes_segment_kinds_but_not_variable_names() {
        let literal = |value: &str| PathSegment::Literal {
            value: value.into(),
        };
        let variable = |name: &str| PathSegment::Variable {
            display_name: name.into(),
        };
        let catch_all = |name: &str| PathSegment::CatchAll {
            display_name: name.into(),
        };
        let template = |segment| route_template(&[literal("events"), segment]);

        assert_eq!(template(variable("count")), template(variable("limit")));
        assert_eq!(template(catch_all("path")), template(catch_all("rest")));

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
        .map(template);
        for (index, one) in different.iter().enumerate() {
            assert!(!different[..index].contains(one), "{one}");
        }
    }
}

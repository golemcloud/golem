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

//! `GET`/`HEAD` of a single stream slot: catch-up pages, long-poll and SSE
//! live reads, and conditional revalidation of closed pages.

use super::super::error::RequestHandlerError;
use super::super::route_resolver::ResolvedRouteEntry;
use super::super::{ResponseBody, RichRequest, RichRouteSecurity, RouteExecutionResult};
use super::encoding::{
    data_response, etag, live_cursor, metadata_response, offset_text, sse_batch,
};
use super::load::LiveReaderPermit;
use super::session::declared_slot;
use super::{
    DurableStreamsHandler, MAX_BYTES, MAX_ITEMS, rejection_response, response, route_method,
    route_stream_load_key,
};
use crate::metrics::{ActiveHttpApiStream, HttpApiStreamKind};
use crate::service::worker::WorkerService;
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    ReadStreamSlotRequest, ReadStreamSlotSuccess, StreamSlotReadAdmission,
};
use golem_common::model::durable_stream::StreamOffset;
use golem_common::model::{AgentId, OplogIndex};
use golem_service_base::custom_api::{CallAgentBehaviour, DurableStreamRepresentation};
use golem_service_base::model::auth::AuthCtx;
use http::{HeaderName, HeaderValue, Method, StatusCode};
use std::str::FromStr;
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Live {
    LongPoll,
    Sse,
}

impl DurableStreamsHandler {
    pub(super) async fn read(
        &self,
        request: &RichRequest,
        route: &ResolvedRouteEntry,
        behaviour: &CallAgentBehaviour,
        agent_id: &AgentId,
        session: String,
        slot: String,
    ) -> Result<RouteExecutionResult, RequestHandlerError> {
        let declared_slot = declared_slot(behaviour, &slot)?.ok_or_else(|| {
            anyhow::anyhow!("request resolved to undeclared stream slot '{slot}'")
        })?;
        if request.underlying.method() == Method::HEAD {
            let Some(read) = self
                .read_slot(route, agent_id, &session, &slot, Vec::new(), 0, 0)
                .await?
            else {
                return Ok(response(StatusCode::NOT_FOUND));
            };
            if let Some(denied) = self
                .decide_read(request, route, behaviour, agent_id, &read, true)
                .await?
            {
                return Ok(denied);
            }
            return metadata_response(&read, true, declared_slot);
        }
        if ["offset", "live", "cursor"].iter().any(|key| {
            request
                .query_params()
                .get(*key)
                .is_some_and(|values| values.len() != 1)
        }) {
            return Ok(response(StatusCode::BAD_REQUEST));
        }
        let live = match single_query_param(request, "live") {
            None => None,
            Some("long-poll") => Some(Live::LongPoll),
            Some("sse") => Some(Live::Sse),
            Some(_) => return Ok(response(StatusCode::BAD_REQUEST)),
        };
        let cursor = match single_query_param(request, "cursor") {
            Some(value) => match value.parse::<u64>() {
                Ok(value) if value <= u64::MAX - 180 => Some(value),
                _ => return Ok(response(StatusCode::BAD_REQUEST)),
            },
            None => None,
        };
        let offset = single_query_param(request, "offset").unwrap_or("-1");
        // The decision needs the slot's stream, so a read that changes nothing resolves it
        // first; a denied read never refreshes the session's TTL.
        let Some(resolved) = self
            .read_slot(route, agent_id, &session, &slot, Vec::new(), 0, 0)
            .await?
        else {
            return Ok(response(StatusCode::NOT_FOUND));
        };
        if let Some(denied) = self
            .decide_read(request, route, behaviour, agent_id, &resolved, true)
            .await?
        {
            return Ok(denied);
        }
        let stream_key = format!("{}:{agent_id}:{session}:{slot}", route.route.environment_id);
        let permit = if live.is_some() {
            let route_key = route_stream_load_key(
                route.route.environment_id,
                route.route.deployment_revision,
                super::route_family_id(route),
                agent_id,
                &session,
                &slot,
            );
            let route_limit = behaviour
                .durable_streams
                .as_ref()
                .and_then(|policy| policy.load.as_ref())
                .and_then(|load| load.max_concurrent_readers_per_stream)
                .map(|limit| limit as usize);
            match self.limiter.try_acquire_reader(&route_key, route_limit) {
                Ok(permit) => Some(permit),
                Err(rejection) => return Ok(rejection_response(rejection)),
            }
        } else {
            if let Err(rejection) = self.limiter.check_catch_up(&stream_key) {
                return Ok(rejection_response(rejection));
            }
            None
        };
        let mut tail = None;
        let mut pinned_invocation_key = None;
        let from = match offset {
            "-1" => Vec::new(),
            "now" => {
                let Some(mut head) = self
                    .read_slot_admitted(
                        route,
                        agent_id,
                        &session,
                        &slot,
                        Vec::new(),
                        0,
                        0,
                        StreamSlotReadAdmission::TouchingOriginGet,
                        resolved.invocation_key,
                    )
                    .await?
                else {
                    return Ok(response(StatusCode::NOT_FOUND));
                };
                if head.tombstoned {
                    return Ok(response(StatusCode::GONE));
                }
                head.next_offset = head.head_offset.clone();
                head.up_to_date = true;
                let from = head.head_offset.clone();
                pinned_invocation_key = head.invocation_key;
                tail = Some(head);
                from
            }
            value => match StreamOffset::from_str(value) {
                Ok(v) if v == StreamOffset::new(OplogIndex::NONE, 0) => Vec::new(),
                Ok(v) => v.as_bytes().to_vec(),
                Err(_) => return Ok(response(StatusCode::BAD_REQUEST)),
            },
        };
        let wait = live
            .map(|_| self.long_poll_timeout.as_millis() as u64)
            .unwrap_or(0);
        let start_offset = offset_text(&from)?;
        let read = match tail {
            Some(head) if live != Some(Live::LongPoll) || head.closed => head,
            _ => match self
                .read_slot_admitted(
                    route,
                    agent_id,
                    &session,
                    &slot,
                    from,
                    MAX_ITEMS,
                    wait,
                    if pinned_invocation_key.is_some() {
                        StreamSlotReadAdmission::Continuation
                    } else {
                        StreamSlotReadAdmission::TouchingOriginGet
                    },
                    pinned_invocation_key.or(resolved.invocation_key),
                )
                .await?
            {
                Some(read) => read,
                None => return Ok(response(StatusCode::NOT_FOUND)),
            },
        };
        if read.tombstoned {
            return Ok(response(StatusCode::GONE));
        }
        if live == Some(Live::LongPoll) && read.items.is_empty() {
            let mut r = metadata_response(&read, false, declared_slot)?;
            r.status = StatusCode::NO_CONTENT;
            r.headers.insert(
                HeaderName::from_static("stream-cursor"),
                HeaderValue::from(live_cursor(cursor)?),
            );
            return Ok(r);
        }
        if live == Some(Live::Sse) {
            let mut result = metadata_response(&read, false, declared_slot)?;
            result.headers.insert(
                http::header::CONTENT_TYPE,
                HeaderValue::from_static("text/event-stream"),
            );
            if declared_slot.representation == DurableStreamRepresentation::Bytes {
                result.headers.insert(
                    HeaderName::from_static("stream-sse-data-encoding"),
                    HeaderValue::from_static("base64"),
                );
            }
            let read_request = ReadStreamSlotRequest {
                agent_id: Some((*agent_id).into()),
                environment_id: Some(route.route.environment_id.into()),
                auth_ctx: Some(AuthCtx::System.into()),
                route_scope: super::route_scope(route),
                session,
                slot,
                from_offset: Vec::new(),
                max_items: MAX_ITEMS,
                max_bytes: MAX_BYTES,
                wait_millis: wait,
                expected_method: route_method(route).to_owned(),
                admission: StreamSlotReadAdmission::Continuation as i32,
                invocation_key: read.invocation_key,
                await_outcome: false,
            };
            let representation = declared_slot.representation;
            let mut cursor = cursor;
            result.body = ResponseBody::PoemBody {
                body: poem::Body::from_bytes_stream(sse_body(
                    self.worker_service.clone(),
                    *agent_id,
                    read_request,
                    Some(read),
                    (
                        permit,
                        ActiveHttpApiStream::open(HttpApiStreamKind::DurableStreamSse),
                    ),
                    move |batch| {
                        let data = sse_batch(batch, &mut cursor, representation)?;
                        Ok((data, batch.closed && batch.up_to_date))
                    },
                )),
                content_type: Some("text/event-stream"),
            };
            return Ok(result);
        }
        let sensitive = !matches!(route.route.security, RichRouteSecurity::None);
        let mut result = data_response(&read, sensitive, declared_slot)?;
        let etag = etag(&read, &start_offset, &read.next_offset)?;
        result.headers.insert(
            http::header::ETAG,
            etag.parse().map_err(anyhow::Error::from)?,
        );
        if live.is_some() {
            result.headers.insert(
                http::header::CACHE_CONTROL,
                HeaderValue::from_static("no-store"),
            );
            result.headers.insert(
                HeaderName::from_static("stream-cursor"),
                HeaderValue::from(live_cursor(cursor)?),
            );
        } else if read.closed && if_none_match_hits(request, &etag) {
            result.status = StatusCode::NOT_MODIFIED;
            result.body = ResponseBody::NoBody;
        }
        Ok(result)
    }
}

fn single_query_param<'a>(request: &'a RichRequest, key: &str) -> Option<&'a str> {
    request
        .query_params()
        .get(key)
        .and_then(|v| v.first())
        .map(String::as_str)
}

fn if_none_match_hits(request: &RichRequest, etag: &str) -> bool {
    request
        .headers()
        .get_all(http::header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|v| v.trim() == "*" || v.trim().trim_start_matches("W/") == etag)
}

/// Streams the SSE frames that `encode` makes of each batch, starting with
/// `first` when it was already fetched, and keeps reading from the executor
/// until `encode` reports the last batch or the stream disappears. `held` is
/// held for the life of the body.
pub(super) fn sse_body(
    service: Arc<WorkerService>,
    agent_id: AgentId,
    read_request: ReadStreamSlotRequest,
    first: Option<ReadStreamSlotSuccess>,
    held: (Option<LiveReaderPermit>, ActiveHttpApiStream),
    encode: impl FnMut(&ReadStreamSlotSuccess) -> Result<(Vec<u8>, bool), RequestHandlerError>
    + Send
    + 'static,
) -> impl futures::Stream<Item = std::io::Result<bytes::Bytes>> + Send + 'static {
    futures::stream::try_unfold(
        (first, read_request, held, false, encode),
        move |(next, mut request, held, done, mut encode)| {
            let service = service.clone();
            let agent_id = agent_id;
            async move {
                if done {
                    return Ok(None);
                }
                let batch = match next {
                    Some(batch) => batch,
                    None => match service
                        .read_stream_slot(&agent_id, request.clone())
                        .await
                        .map_err(std::io::Error::other)?
                    {
                        Some(batch) => batch,
                        None => return Ok(None),
                    },
                };
                if batch.tombstoned {
                    return Ok(None);
                }
                request.from_offset = batch.next_offset.clone();
                let (data, last) = encode(&batch).map_err(std::io::Error::other)?;
                Ok::<_, std::io::Error>(Some((
                    bytes::Bytes::from(data),
                    (None, request, held, last, encode),
                )))
            }
        },
    )
}

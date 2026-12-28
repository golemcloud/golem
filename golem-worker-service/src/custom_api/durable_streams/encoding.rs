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

//! Translation of a stream slot read into its HTTP wire representation: offset
//! text, metadata headers, page bodies, SSE frames and live cursors.

use super::super::error::RequestHandlerError;
use super::super::{ResponseBody, RouteExecutionResult};
use super::expiry::{add_expiry_headers, cache_control};
use super::response;
use golem_api_grpc::proto::golem::workerexecutor::v1::{ReadStreamSlotSuccess, stream_slot_item};
use golem_common::model::OplogIndex;
use golem_common::model::durable_stream::StreamOffset;
use golem_common::schema::SchemaValue;
use golem_schema::proto::golem::schema::SchemaValue as ProtoSchemaValue;
use golem_schema::schema::render::{RenderError, to_json_value};
use golem_service_base::custom_api::{DurableStreamRepresentation, DurableStreamSlot};
use http::{HeaderName, HeaderValue, StatusCode};
use prost::Message;
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) fn offset_text(v: &[u8]) -> Result<String, RequestHandlerError> {
    let offset = if v.is_empty() {
        StreamOffset::new(OplogIndex::NONE, 0)
    } else {
        let bytes = v
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid internal stream offset length"))?;
        StreamOffset::from_bytes(bytes).map_err(anyhow::Error::msg)?
    };
    Ok(offset.to_string())
}

pub(super) fn etag(
    r: &ReadStreamSlotSuccess,
    start: &str,
    end: &[u8],
) -> Result<String, RequestHandlerError> {
    Ok(format!(
        "\"{}:{}:{}\"",
        r.stream_identity,
        start,
        offset_text(end)?
    ))
}

/// Response describing the stream without any items. With `head` set, the
/// response is for a HEAD request: it has no body and reports the head offset
/// and current EOF state instead of a paging position.
pub(super) fn metadata_response(
    r: &ReadStreamSlotSuccess,
    head: bool,
    slot: &DurableStreamSlot,
) -> Result<RouteExecutionResult, RequestHandlerError> {
    if r.tombstoned {
        return Ok(response(StatusCode::GONE));
    }
    let mut out = response(StatusCode::OK);
    headers(&mut out, r, head, slot)?;
    out.headers.insert(
        http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    if head {
        add_expiry_headers(&mut out, &r.expiry_policy);
    }
    out.headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    out.headers.insert(
        http::header::ETAG,
        etag(r, &offset_text(&[])?, &r.head_offset)?
            .parse()
            .map_err(anyhow::Error::from)?,
    );
    if head {
        out.headers.insert(
            HeaderName::from_static("stream-next-offset"),
            offset_text(&r.head_offset)?
                .parse()
                .map_err(anyhow::Error::from)?,
        );
    }
    if !head {
        out.body = ResponseBody::PoemBody {
            body: poem::Body::empty(),
            content_type: None,
        };
    }
    Ok(out)
}

fn headers(
    out: &mut RouteExecutionResult,
    r: &ReadStreamSlotSuccess,
    head: bool,
    slot: &DurableStreamSlot,
) -> Result<(), RequestHandlerError> {
    out.headers.insert(
        http::header::CONTENT_TYPE,
        slot.content_type.parse().map_err(anyhow::Error::from)?,
    );
    out.headers.insert(
        HeaderName::from_static("stream-next-offset"),
        offset_text(&r.next_offset)?
            .parse()
            .map_err(anyhow::Error::from)?,
    );
    if r.closed && (head || r.up_to_date) {
        out.headers.insert(
            HeaderName::from_static("stream-closed"),
            HeaderValue::from_static("true"),
        );
    }
    if r.cancelled && (head || r.up_to_date) {
        out.headers.insert(
            HeaderName::from_static("stream-cancelled"),
            HeaderValue::from_static("true"),
        );
    }
    if r.up_to_date {
        out.headers.insert(
            HeaderName::from_static("stream-up-to-date"),
            HeaderValue::from_static("true"),
        );
    }
    Ok(())
}

/// One page of items. A closed historic page (not yet up to date) is immutable
/// and cacheable; every other page must not be cached.
pub(super) fn data_response(
    r: &ReadStreamSlotSuccess,
    sensitive: bool,
    slot: &DurableStreamSlot,
) -> Result<RouteExecutionResult, RequestHandlerError> {
    let body = render_items(r, slot.representation)?;
    let mut out = response(StatusCode::OK);
    out.body = ResponseBody::PoemBody {
        body: poem::Body::from_bytes(body.into()),
        content_type: None,
    };
    headers(&mut out, r, false, slot)?;
    out.headers.insert(
        http::header::CACHE_CONTROL,
        cache_control(
            &r.expiry_policy,
            r.expiry_deadline_millis,
            !sensitive && r.closed && !r.up_to_date,
        )
        .parse()
        .map_err(anyhow::Error::from)?,
    );
    Ok(out)
}

fn render_items(
    r: &ReadStreamSlotSuccess,
    representation: DurableStreamRepresentation,
) -> Result<Vec<u8>, RequestHandlerError> {
    if r.queued {
        return Ok(if representation == DurableStreamRepresentation::Bytes {
            Vec::new()
        } else {
            b"[]".to_vec()
        });
    }
    if representation == DurableStreamRepresentation::Bytes {
        let mut bytes = Vec::new();
        for item in &r.items {
            let Some(stream_slot_item::Content::PackedU8(value)) = &item.content else {
                return Err(
                    anyhow::anyhow!("binary stream item is not a packed byte payload").into(),
                );
            };
            bytes.extend_from_slice(value);
        }
        return Ok(bytes);
    }
    let items = json_items(r)?
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .map_err(anyhow::Error::msg)?;
    serde_json::to_vec(&items).map_err(|e| anyhow::anyhow!(e).into())
}

/// The public JSON of each item of a JSON slot. A valid item can have none, such as a NaN.
fn json_items(
    r: &ReadStreamSlotSuccess,
) -> Result<Vec<Result<serde_json::Value, RenderError>>, RequestHandlerError> {
    let graph = r
        .element_schema
        .clone()
        .ok_or_else(|| anyhow::anyhow!("stream schema missing"))?
        .try_into()
        .map_err(|e| anyhow::anyhow!("invalid stream schema: {e}"))?;
    let mut values = Vec::new();
    for item in &r.items {
        let Some(stream_slot_item::Content::Value(bytes)) = &item.content else {
            return Err(anyhow::anyhow!("JSON stream item is not a schema value").into());
        };
        let proto = ProtoSchemaValue::decode(bytes.as_slice()).map_err(anyhow::Error::from)?;
        let value: SchemaValue = proto.try_into().map_err(anyhow::Error::msg)?;
        values.push(to_json_value(&graph, &graph.root, &value));
    }
    Ok(values)
}

/// Encodes one batch as SSE frames: an optional `data` event followed by a
/// `control` event. Binary payloads are base64 encoded. Until the stream is
/// closed and up to date the control event carries a fresh live cursor, which
/// is stored back into `cursor` for the next batch.
pub(super) fn sse_batch(
    r: &ReadStreamSlotSuccess,
    cursor: &mut Option<u64>,
    representation: DurableStreamRepresentation,
) -> Result<Vec<u8>, RequestHandlerError> {
    use base64::Engine;
    let binary = representation == DurableStreamRepresentation::Bytes;
    let mut body = String::new();
    if !r.items.is_empty() {
        let bytes = render_items(r, representation)?;
        let data = if binary {
            base64::engine::general_purpose::STANDARD.encode(bytes)
        } else {
            String::from_utf8(bytes).map_err(anyhow::Error::from)?
        };
        body.push_str("event: data\ndata: ");
        body.push_str(&data);
        body.push_str("\n\n");
    }
    let mut control = serde_json::json!({
        "streamNextOffset": offset_text(&r.next_offset)?,
        "upToDate": r.up_to_date,
    });
    if r.closed && r.up_to_date {
        control["streamClosed"] = true.into();
    } else {
        let next = live_cursor(*cursor)?;
        control["streamCursor"] = next.to_string().into();
        *cursor = Some(next);
    }
    body.push_str(&format!("event: control\ndata: {control}\n\n",));
    Ok(body.into_bytes())
}

/// Encodes one batch for an `sse` route: one unnamed event per item, and after the last item the
/// event that ends the stream. That is `failure` with the public `stream-error` JSON, or `end`
/// with the invocation's outcome and, as `result`, the fields of the method's result record that
/// contain no stream. A batch without an event is a comment that keeps the connection alive.
///
/// An item or a result that has no public JSON also ends the stream with `failure`, after the
/// items before it, because every later read of it would fail in the same way.
///
/// `event_id` gives the event ID of the reader's position after an item, and whether the reader
/// then has the whole stream. Returns the frames, and whether they end the stream.
pub(super) fn sse_events(
    r: &ReadStreamSlotSuccess,
    event_id: impl Fn(&[u8], bool) -> Result<String, RequestHandlerError>,
) -> Result<(Vec<u8>, bool), RequestHandlerError> {
    let mut body = String::new();
    if !r.items.is_empty() {
        for (item, json) in r.items.iter().zip(json_items(r)?) {
            match json {
                Ok(json) => {
                    let id = event_id(&item.offset, false)?;
                    push_event(&mut body, None, &id, Some(&json.to_string()));
                }
                Err(error) => {
                    let id = event_id(&item.offset, true)?;
                    let failure = failure_json(no_public_json("a stream item", error))?;
                    push_event(&mut body, Some("failure"), &id, Some(&failure.to_string()));
                    return Ok((body.into_bytes(), true));
                }
            }
        }
    }
    let end = if r.closed && r.up_to_date {
        end_event(r)?
    } else {
        None
    };
    if let Some((name, json)) = &end {
        let id = event_id(&r.next_offset, true)?;
        push_event(&mut body, Some(name), &id, Some(&json.to_string()));
    } else if r.items.is_empty() {
        body.push_str(":\n\n");
    }
    Ok((body.into_bytes(), end.is_some()))
}

/// The event that an `sse` route sends when it accepts the invocation. It has no data, so an
/// `EventSource` stores its ID without dispatching anything.
pub(super) fn sse_start_event(id: &str) -> Vec<u8> {
    let mut body = String::new();
    push_event(&mut body, None, id, None);
    body.into_bytes()
}

/// Appends one event. A line of `data` ends at any of the line ends that SSE recognizes, and the
/// reader joins the lines with a line feed.
fn push_event(body: &mut String, name: Option<&str>, id: &str, data: Option<&str>) {
    if let Some(name) = name {
        body.push_str(&format!("event: {name}\n"));
    }
    body.push_str(&format!("id: {id}\n"));
    if let Some(data) = data {
        for line in data.replace("\r\n", "\n").split(['\n', '\r']) {
            body.push_str(&format!("data: {line}\n"));
        }
    }
    body.push('\n');
}

/// The name and the data of the event that ends an `sse` stream whose items were all read.
/// `None` while the invocation of a stream that did not fail still runs, and for a batch with items
/// of a completed one, because only the read after the last item returns the result.
fn end_event(
    r: &ReadStreamSlotSuccess,
) -> Result<Option<(&'static str, serde_json::Value)>, RequestHandlerError> {
    use golem_api_grpc::proto::golem::workerexecutor::v1::stream_slot_invocation_outcome::Outcome;
    use golem_common::model::durable_stream::{StreamError, StreamTerminal};
    use golem_common::schema::TypedSchemaValue;
    use golem_service_base::error::worker_executor::WorkerExecutorError;

    let terminal = r
        .terminal
        .clone()
        .map(StreamTerminal::try_from)
        .transpose()
        .map_err(anyhow::Error::msg)?;
    let outcome = r
        .outcome
        .as_ref()
        .and_then(|outcome| outcome.outcome.clone());
    let error = match (terminal, outcome) {
        (Some(StreamTerminal::Failed(error)), _) => error,
        (_, None) => return Ok(None),
        // The invocation failed, so the output is not known to be complete.
        (_, Some(Outcome::Failed(error))) => {
            match WorkerExecutorError::try_from(error).map_err(anyhow::Error::msg)? {
                WorkerExecutorError::InvocationCancelled => StreamError::Cancelled,
                error => StreamError::Trapped(invocation_failure_text(error)),
            }
        }
        (Some(StreamTerminal::Finished), Some(Outcome::Completed(_))) if !r.items.is_empty() => {
            return Ok(None);
        }
        (Some(StreamTerminal::Finished), Some(Outcome::Completed(_))) => {
            let mut end = serde_json::json!({"outcome": {"kind": "completed"}});
            if let Some(parts) = r.value_parts.clone() {
                let parts = TypedSchemaValue::try_from(parts).map_err(anyhow::Error::msg)?;
                match to_json_value(parts.graph(), parts.root_type(), parts.value()) {
                    Ok(result) => end["result"] = result,
                    Err(error) => {
                        let failure = failure_json(no_public_json("the result", error))?;
                        return Ok(Some(("failure", failure)));
                    }
                }
            }
            return Ok(Some(("end", end)));
        }
        (Some(StreamTerminal::ConsumerCancelled { details }), Some(Outcome::Completed(_))) => {
            StreamError::Interrupted(
                details.unwrap_or_else(|| "the output stream was cancelled".into()),
            )
        }
        (None, Some(Outcome::Completed(_))) => {
            StreamError::Interrupted("the output stream has no recorded end".into())
        }
    };
    Ok(Some(("failure", failure_json(error)?)))
}

fn no_public_json(
    what: &str,
    error: RenderError,
) -> golem_common::model::durable_stream::StreamError {
    golem_common::model::durable_stream::StreamError::Interrupted(format!(
        "{what} has no JSON representation: {error}"
    ))
}

/// The public `stream-error` JSON of `error`.
fn failure_json(
    error: golem_common::model::durable_stream::StreamError,
) -> Result<serde_json::Value, RequestHandlerError> {
    use golem_common::model::durable_stream::StreamTerminal;
    use golem_common::model::invocation_session_public::PublicStreamOutcome;
    match PublicStreamOutcome::try_from(StreamTerminal::Failed(error))
        .map_err(anyhow::Error::msg)?
    {
        PublicStreamOutcome::Failed { error } => {
            Ok(serde_json::to_value(error).map_err(anyhow::Error::from)?)
        }
        PublicStreamOutcome::Finished | PublicStreamOutcome::ConsumerCancelled { .. } => {
            unreachable!("a failed terminal has a failed public outcome")
        }
    }
}

pub(super) fn live_cursor(previous: Option<u64>) -> Result<u64, RequestHandlerError> {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(anyhow::Error::from)?
        .as_secs();
    interval_cursor(seconds, previous, fastrand::u64(1..=180))
}

/// The public JSON form of a stream terminal: `finished`, `failed` with the `stream-error` case
/// as its `error`, or `consumer-cancelled`. The invocation session protocol uses the same form
/// for its stream ends.
pub(super) fn stream_terminal_json(
    terminal: golem_api_grpc::proto::golem::worker::StreamTerminal,
) -> Result<serde_json::Value, RequestHandlerError> {
    use golem_common::model::durable_stream::StreamTerminal;
    use golem_common::model::invocation_session_public::PublicStreamOutcome;
    let terminal = StreamTerminal::try_from(terminal).map_err(anyhow::Error::msg)?;
    let public = PublicStreamOutcome::try_from(terminal).map_err(anyhow::Error::msg)?;
    Ok(serde_json::to_value(public).map_err(anyhow::Error::from)?)
}

/// The public JSON form of an ended invocation's outcome. A failure shows the same error text
/// as a read of the invocation's result through the invocation API.
pub(super) fn invocation_outcome_json(
    outcome: golem_api_grpc::proto::golem::workerexecutor::v1::StreamSlotInvocationOutcome,
) -> Result<serde_json::Value, RequestHandlerError> {
    use golem_api_grpc::proto::golem::workerexecutor::v1::stream_slot_invocation_outcome::Outcome;
    use golem_service_base::error::worker_executor::WorkerExecutorError;
    match outcome
        .outcome
        .ok_or_else(|| anyhow::anyhow!("invocation outcome has no case"))?
    {
        Outcome::Completed(_) => Ok(serde_json::json!({"kind": "completed"})),
        Outcome::Failed(error) => {
            let error = WorkerExecutorError::try_from(error).map_err(anyhow::Error::msg)?;
            Ok(serde_json::json!({"kind": "failed", "error": invocation_failure_text(error)}))
        }
    }
}

fn invocation_failure_text(
    error: golem_service_base::error::worker_executor::WorkerExecutorError,
) -> String {
    use crate::service::worker::{WorkerServiceError, recorded_failure};
    use golem_common::SafeDisplay;
    let error = WorkerServiceError::GolemError(error);
    recorded_failure(&error)
        .map(|failure| failure.error)
        .unwrap_or_else(|| error.to_safe_string())
}

fn interval_cursor(
    seconds: u64,
    previous: Option<u64>,
    jitter: u64,
) -> Result<u64, RequestHandlerError> {
    // Protocol epoch: October 9, 2024; each cursor interval is 20 seconds.
    let interval = seconds.saturating_sub(1_728_432_000) / 20;
    match previous {
        Some(previous) if previous >= interval => previous
            .checked_add(jitter)
            .ok_or_else(|| anyhow::anyhow!("live cursor overflow").into()),
        _ => Ok(interval),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_api_grpc::proto::golem::workerexecutor::v1::StreamSlotItem;
    use golem_common::schema::{
        NamedFieldType, ResultSpec, ResultValuePayload, SchemaGraph, SchemaType,
        schema_value_to_proto_with_streams,
    };
    use std::str::FromStr;
    use test_r::test;

    fn binary_batch() -> ReadStreamSlotSuccess {
        ReadStreamSlotSuccess {
            content_type: "application/octet-stream".into(),
            items: vec![StreamSlotItem {
                offset: Vec::new(),
                content: Some(stream_slot_item::Content::PackedU8(vec![0, 255, 10, 13])),
            }],
            stream_identity: "identity".into(),
            ..Default::default()
        }
    }

    fn slot(representation: DurableStreamRepresentation, content_type: &str) -> DurableStreamSlot {
        DurableStreamSlot {
            canonical_name: "$result".into(),
            public_name: "responses".into(),
            direction: golem_service_base::custom_api::DurableStreamSlotDirection::Output,
            content_type: content_type.into(),
            representation,
        }
    }

    fn binary_slot() -> DurableStreamSlot {
        slot(
            DurableStreamRepresentation::Bytes,
            "application/octet-stream",
        )
    }

    fn control(batch: &ReadStreamSlotSuccess) -> serde_json::Value {
        let text = String::from_utf8(
            sse_batch(batch, &mut None, DurableStreamRepresentation::Bytes).unwrap(),
        )
        .unwrap();
        let control = text.split("event: control\ndata: ").nth(1).unwrap();
        serde_json::from_str(control.trim()).unwrap()
    }

    #[test]
    fn binary_sse_encodes_payload_not_control() {
        let batch = binary_batch();
        let text = String::from_utf8(
            sse_batch(&batch, &mut None, DurableStreamRepresentation::Bytes).unwrap(),
        )
        .unwrap();
        assert!(text.starts_with("event: data\ndata: AP8KDQ==\n\n"));
        let control = control(&batch);
        assert_eq!(control["upToDate"], false);
        assert!(control["streamCursor"].is_string());
        assert!(control.get("streamClosed").is_none());
    }

    #[test]
    fn custom_binary_mime_preserves_raw_bytes_and_uses_base64_sse() {
        let mut batch = binary_batch();
        batch.items[0].content = Some(stream_slot_item::Content::PackedU8(vec![
            0xe2, 0x82, 0xac, 0xe2, 0x82,
        ]));
        let slot = slot(
            DurableStreamRepresentation::Bytes,
            "application/vnd.golem.fragment",
        );

        assert_eq!(
            render_items(&batch, slot.representation).unwrap(),
            vec![0xe2, 0x82, 0xac, 0xe2, 0x82]
        );
        assert_eq!(
            metadata_response(&batch, true, &slot).unwrap().headers[&http::header::CONTENT_TYPE],
            "application/vnd.golem.fragment"
        );
        assert_eq!(
            data_response(&batch, false, &slot).unwrap().headers[&http::header::CONTENT_TYPE],
            "application/vnd.golem.fragment"
        );
        let sse =
            String::from_utf8(sse_batch(&batch, &mut None, slot.representation).unwrap()).unwrap();
        assert!(sse.starts_with("event: data\ndata: 4oKs4oI=\n\n"));
    }

    #[test]
    fn cursor_is_decimal() {
        let cursor = control(&binary_batch())["streamCursor"]
            .as_str()
            .expect("open SSE control event must include a cursor")
            .to_owned();

        assert!(
            !cursor.is_empty() && cursor.bytes().all(|byte| byte.is_ascii_digit()),
            "PROTOCOL.md section 10.1 requires a decimal interval number, got {cursor:?}"
        );
    }

    #[test]
    fn live_cursor_intervals_and_echo_progression() {
        assert_eq!(interval_cursor(1_728_432_019, None, 7).unwrap(), 0);
        assert_eq!(interval_cursor(1_728_432_020, None, 7).unwrap(), 1);
        assert_eq!(interval_cursor(1_728_432_200, Some(9), 7).unwrap(), 10);
        assert_eq!(interval_cursor(1_728_432_200, Some(10), 7).unwrap(), 17);
        assert_eq!(interval_cursor(1_728_432_200, Some(80), 7).unwrap(), 87);
        assert!(interval_cursor(1_728_432_200, Some(u64::MAX), 7).is_err());

        let mut cursor = Some(1_000_000_000);
        for _ in 0..3 {
            let previous = cursor.unwrap();
            let bytes = sse_batch(
                &binary_batch(),
                &mut cursor,
                DurableStreamRepresentation::Bytes,
            )
            .unwrap();
            let text = String::from_utf8(bytes).unwrap();
            let control: serde_json::Value =
                serde_json::from_str(text.split("event: control\ndata: ").nth(1).unwrap().trim())
                    .unwrap();
            let next = control["streamCursor"]
                .as_str()
                .unwrap()
                .parse::<u64>()
                .unwrap();
            assert!(next > previous && next <= previous + 180);
            assert_eq!(cursor, Some(next));
        }
    }

    #[test]
    fn rendering_rejects_mixed_payloads_instead_of_dropping_items() {
        let mut batch = binary_batch();
        batch.items.push(StreamSlotItem {
            offset: Vec::new(),
            content: Some(stream_slot_item::Content::Value(Vec::new())),
        });
        assert!(render_items(&batch, DurableStreamRepresentation::Bytes).is_err());
        assert!(sse_batch(&batch, &mut None, DurableStreamRepresentation::Bytes).is_err());
        batch.content_type = "application/json".into();
        batch.element_schema = Some(SchemaGraph::anonymous(SchemaType::string()).into());
        assert!(render_items(&batch, DurableStreamRepresentation::Json).is_err());
        batch.items[0].content = None;
        assert!(render_items(&batch, DurableStreamRepresentation::Json).is_err());
    }

    #[test]
    fn json_sse_preserves_unicode_and_escapes_message_newlines() {
        let values = ["árvíz\nline two", "quotes: \" and \\"];
        let batch = ReadStreamSlotSuccess {
            content_type: "application/json".into(),
            element_schema: Some(SchemaGraph::anonymous(SchemaType::string()).into()),
            items: values
                .iter()
                .map(|value| StreamSlotItem {
                    offset: Vec::new(),
                    content: Some(stream_slot_item::Content::Value(
                        schema_value_to_proto_with_streams(
                            SchemaValue::String((*value).into()),
                            |stream| stream.take_host_endpoint::<u64>(),
                        )
                        .unwrap()
                        .encode_to_vec(),
                    )),
                })
                .collect(),
            ..Default::default()
        };
        let expected = serde_json::json!(["árvíz\nline two", "quotes: \" and \\"]);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(
                &render_items(&batch, DurableStreamRepresentation::Json).unwrap(),
            )
            .unwrap(),
            expected
        );
        let text = String::from_utf8(
            sse_batch(&batch, &mut None, DurableStreamRepresentation::Json).unwrap(),
        )
        .unwrap();
        let data = text
            .strip_prefix("event: data\ndata: ")
            .unwrap()
            .split("\n\n")
            .next()
            .unwrap();
        assert!(!data.contains('\n'));
        assert!(data.contains("árvíz"));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(data).unwrap(),
            expected
        );
    }

    /// The events of an SSE body, read as an `EventSource` reads them: name, ID and data.
    fn read_events(body: Vec<u8>) -> Vec<(Option<String>, Option<String>, Option<String>)> {
        let text = String::from_utf8(body).unwrap();
        assert!(text.ends_with("\n\n"), "{text:?}");
        text.trim_end_matches('\n')
            .split("\n\n")
            .map(|block| {
                let (mut name, mut id, mut data) = (None, None, Vec::new());
                for line in block.split(['\n', '\r']) {
                    match line.split_once(": ").unwrap_or((line, "")) {
                        ("event", value) => name = Some(value.to_string()),
                        ("id", value) => id = Some(value.to_string()),
                        ("data", value) => data.push(value),
                        _ => assert!(line.starts_with(':'), "{line:?}"),
                    }
                }
                (name, id, (!data.is_empty()).then(|| data.join("\n")))
            })
            .collect()
    }

    fn string_items(values: &[&str]) -> ReadStreamSlotSuccess {
        ReadStreamSlotSuccess {
            content_type: "application/json".into(),
            element_schema: Some(SchemaGraph::anonymous(SchemaType::string()).into()),
            next_offset: vec![values.len() as u8],
            items: values
                .iter()
                .enumerate()
                .map(|(index, value)| StreamSlotItem {
                    offset: vec![index as u8 + 1],
                    content: Some(stream_slot_item::Content::Value(
                        schema_value_to_proto_with_streams(
                            SchemaValue::String((*value).into()),
                            |stream| stream.take_host_endpoint::<u64>(),
                        )
                        .unwrap()
                        .encode_to_vec(),
                    )),
                })
                .collect(),
            ..Default::default()
        }
    }

    fn test_event_id(offset: &[u8], ended: bool) -> Result<String, RequestHandlerError> {
        Ok(format!("{offset:?}{}", if ended { "-end" } else { "" }))
    }

    /// The one event of a batch that ends the stream without items.
    fn last_event(batch: ReadStreamSlotSuccess) -> (Option<String>, serde_json::Value) {
        let batch = ReadStreamSlotSuccess {
            closed: true,
            up_to_date: true,
            next_offset: vec![7],
            ..batch
        };
        let (body, last) = sse_events(&batch, test_event_id).unwrap();
        assert!(last);
        let mut events = read_events(body);
        assert_eq!(events.len(), 1);
        let (name, id, data) = events.pop().unwrap();
        assert_eq!(id.as_deref(), Some("[7]-end"));
        (name, serde_json::from_str(&data.unwrap()).unwrap())
    }

    fn completed_outcome()
    -> Option<golem_api_grpc::proto::golem::workerexecutor::v1::StreamSlotInvocationOutcome> {
        use golem_api_grpc::proto::golem::workerexecutor::v1::{
            StreamSlotInvocationOutcome, stream_slot_invocation_outcome::Outcome,
        };
        Some(StreamSlotInvocationOutcome {
            outcome: Some(Outcome::Completed(Default::default())),
        })
    }

    #[test]
    fn sse_events_carry_one_item_each_with_the_id_of_the_position_after_it() {
        let values = ["árvíz\nline two", "quotes: \" and \\"];
        let (body, last) = sse_events(&string_items(&values), test_event_id).unwrap();
        assert!(!last);
        let events = read_events(body);
        assert_eq!(events.len(), values.len());
        for (index, (name, id, data)) in events.into_iter().enumerate() {
            assert_eq!(name, None);
            assert_eq!(id, Some(format!("[{}]", index + 1)));
            assert_eq!(
                serde_json::from_str::<String>(&data.unwrap()).unwrap(),
                values[index]
            );
        }
    }

    #[test]
    fn sse_event_data_with_newlines_becomes_several_data_lines() {
        let value = serde_json::json!({"text": "one\ntwo", "n": [1, 2]});
        for newline in ["\n", "\r\n", "\r"] {
            let data = serde_json::to_string_pretty(&value)
                .unwrap()
                .replace('\n', newline);
            let mut body = String::new();
            push_event(&mut body, None, "id", Some(&data));
            assert!(body.matches("data: ").count() > 1);
            assert!(!body.contains('\r'));
            let events = read_events(body.into_bytes());
            assert_eq!(events.len(), 1);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(events[0].2.as_ref().unwrap()).unwrap(),
                value
            );
        }
    }

    #[test]
    fn sse_start_event_has_an_id_and_no_data() {
        assert_eq!(sse_start_event("first"), b"id: first\n\n");
    }

    #[test]
    fn sse_end_event_carries_the_outcome_and_the_other_result_fields() {
        use golem_common::model::durable_stream::StreamTerminal;
        use golem_common::schema::TypedSchemaValue;
        let finished = ReadStreamSlotSuccess {
            terminal: Some(StreamTerminal::Finished.try_into().unwrap()),
            outcome: completed_outcome(),
            ..Default::default()
        };
        assert_eq!(
            last_event(finished.clone()),
            (
                Some("end".into()),
                serde_json::json!({"outcome": {"kind": "completed"}})
            )
        );
        let parts = TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::record(vec![NamedFieldType {
                name: "model".into(),
                body: SchemaType::string(),
                metadata: Default::default(),
            }])),
            SchemaValue::Record {
                fields: vec![SchemaValue::String("m-1".into())],
            },
        );
        assert_eq!(
            last_event(ReadStreamSlotSuccess {
                value_parts: Some(parts.try_into().unwrap()),
                ..finished
            }),
            (
                Some("end".into()),
                serde_json::json!({
                    "outcome": {"kind": "completed"},
                    "result": {"model": "m-1"}
                })
            )
        );
    }

    #[test]
    fn sse_failure_event_carries_each_stream_error() {
        use golem_common::model::durable_stream::{StreamError, StreamTerminal};
        use golem_common::schema::TypedSchemaValue;
        let declared = TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::string()),
            SchemaValue::String("quota".into()),
        );
        for (error, kind, message) in [
            (StreamError::Failed(Box::new(declared)), "failed", None),
            (StreamError::Trapped("boom".into()), "trapped", Some("boom")),
            (StreamError::Cancelled, "cancelled", None),
            (StreamError::Abandoned, "abandoned", None),
            (
                StreamError::Interrupted("lost".into()),
                "interrupted",
                Some("lost"),
            ),
            (
                StreamError::ResourceExhausted("full".into()),
                "resource-exhausted",
                Some("full"),
            ),
        ] {
            // A failed stream ends at once, also when its invocation still runs or completed.
            for outcome in [None, completed_outcome()] {
                let (name, data) = last_event(ReadStreamSlotSuccess {
                    terminal: Some(StreamTerminal::Failed(error.clone()).try_into().unwrap()),
                    outcome,
                    ..Default::default()
                });
                assert_eq!(name.as_deref(), Some("failure"));
                assert_eq!(data["kind"], kind);
                assert_eq!(data.get("message").and_then(|m| m.as_str()), message);
                if kind == "failed" {
                    assert_eq!(
                        data["value"]["value"],
                        serde_json::json!({"kind": "string", "value": "quota"})
                    );
                }
            }
        }
    }

    #[test]
    fn sse_stream_of_a_failed_invocation_ends_with_a_failure() {
        use golem_api_grpc::proto::golem::workerexecutor::v1::{
            StreamSlotInvocationOutcome, stream_slot_invocation_outcome::Outcome,
        };
        use golem_common::model::durable_stream::StreamTerminal;
        use golem_service_base::error::worker_executor::WorkerExecutorError;
        for (error, kind) in [
            (WorkerExecutorError::InvocationCancelled, "cancelled"),
            (WorkerExecutorError::runtime("boom"), "trapped"),
        ] {
            let (name, data) = last_event(ReadStreamSlotSuccess {
                terminal: Some(StreamTerminal::Finished.try_into().unwrap()),
                outcome: Some(StreamSlotInvocationOutcome {
                    outcome: Some(Outcome::Failed(error.into())),
                }),
                ..Default::default()
            });
            assert_eq!(name.as_deref(), Some("failure"));
            assert_eq!(data["kind"], kind);
        }
    }

    #[test]
    fn sse_events_end_only_after_the_last_item_and_the_invocation() {
        use golem_common::model::durable_stream::StreamTerminal;
        let terminal = Some(StreamTerminal::Finished.try_into().unwrap());
        let more = ReadStreamSlotSuccess {
            closed: true,
            up_to_date: false,
            terminal: terminal.clone(),
            outcome: completed_outcome(),
            ..string_items(&["a"])
        };
        let (body, last) = sse_events(&more, test_event_id).unwrap();
        assert_eq!((read_events(body).len(), last), (1, false));

        let (body, last) = sse_events(
            &ReadStreamSlotSuccess {
                up_to_date: true,
                ..more
            },
            test_event_id,
        )
        .unwrap();
        // The read after the last item returns the result, so this batch does not end the stream.
        assert_eq!((read_events(body).len(), last), (1, false));

        // The stream is closed and its invocation still runs.
        let (body, last) = sse_events(
            &ReadStreamSlotSuccess {
                closed: true,
                up_to_date: true,
                terminal,
                ..Default::default()
            },
            test_event_id,
        )
        .unwrap();
        assert_eq!((body.as_slice(), last), (b":\n\n".as_slice(), false));
    }

    #[test]
    fn sse_value_without_json_ends_the_stream_with_a_failure() {
        use golem_common::model::durable_stream::StreamTerminal;
        use golem_common::schema::TypedSchemaValue;
        let score = TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::record(vec![NamedFieldType {
                name: "score".into(),
                body: SchemaType::f64(),
                metadata: Default::default(),
            }])),
            SchemaValue::Record {
                fields: vec![SchemaValue::F64(f64::NAN)],
            },
        );
        let (name, data) = last_event(ReadStreamSlotSuccess {
            terminal: Some(StreamTerminal::Finished.try_into().unwrap()),
            outcome: completed_outcome(),
            value_parts: Some(score.try_into().unwrap()),
            ..Default::default()
        });
        assert_eq!(name.as_deref(), Some("failure"));
        assert_eq!(data["kind"], "interrupted");

        // The items before the one without JSON arrive, and none after it.
        let mut items = string_items(&["", "", ""]);
        items.element_schema = Some(SchemaGraph::anonymous(SchemaType::f64()).into());
        for (item, value) in items.items.iter_mut().zip([1.5, f64::NAN, 2.5]) {
            let value = schema_value_to_proto_with_streams(SchemaValue::F64(value), |stream| {
                stream.take_host_endpoint::<u64>()
            });
            item.content = Some(stream_slot_item::Content::Value(
                value.unwrap().encode_to_vec(),
            ));
        }
        let (body, last) = sse_events(&items, test_event_id).unwrap();
        assert!(last);
        let events = read_events(body);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], (None, Some("[1]".into()), Some("1.5".into())));
        assert_eq!(events[1].0.as_deref(), Some("failure"));
        assert_eq!(events[1].1.as_deref(), Some("[2]-end"));
    }

    #[test]
    fn json_stream_items_preserve_reserved_looking_application_fields() {
        let ty = SchemaType::record(vec![
            NamedFieldType {
                name: "kind".into(),
                body: SchemaType::string(),
                metadata: Default::default(),
            },
            NamedFieldType {
                name: "value".into(),
                body: SchemaType::option(SchemaType::result(ResultSpec {
                    ok: Some(Box::new(SchemaType::string())),
                    err: None,
                })),
                metadata: Default::default(),
            },
            NamedFieldType {
                name: "$option".into(),
                body: SchemaType::string(),
                metadata: Default::default(),
            },
            NamedFieldType {
                name: "$result".into(),
                body: SchemaType::string(),
                metadata: Default::default(),
            },
        ]);
        let value = SchemaValue::Record {
            fields: vec![
                SchemaValue::String("application-field".into()),
                SchemaValue::Option {
                    inner: Some(Box::new(SchemaValue::Result(ResultValuePayload::Ok {
                        value: Some(Box::new(SchemaValue::String("nested".into()))),
                    }))),
                },
                SchemaValue::String("ordinary-option-field".into()),
                SchemaValue::String("ordinary-result-field".into()),
            ],
        };
        let batch = ReadStreamSlotSuccess {
            content_type: "application/json".into(),
            element_schema: Some(SchemaGraph::anonymous(ty).into()),
            items: vec![StreamSlotItem {
                offset: Vec::new(),
                content: Some(stream_slot_item::Content::Value(
                    schema_value_to_proto_with_streams(value, |stream| {
                        stream.take_host_endpoint::<u64>()
                    })
                    .unwrap()
                    .encode_to_vec(),
                )),
            }],
            ..Default::default()
        };

        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(
                &render_items(&batch, DurableStreamRepresentation::Json).unwrap(),
            )
            .unwrap(),
            serde_json::json!([{
                "kind": "application-field",
                "value": { "ok": "nested" },
                "$option": "ordinary-option-field",
                "$result": "ordinary-result-field"
            }])
        );
    }

    #[test]
    fn closed_historic_page_is_cacheable_but_not_eof() {
        let mut batch = binary_batch();
        batch.closed = true;
        let slot = binary_slot();
        let page = data_response(&batch, false, &slot).unwrap();
        let closed = HeaderName::from_static("stream-closed");
        assert!(!page.headers.contains_key(&closed));
        assert_eq!(
            page.headers[&http::header::CACHE_CONTROL],
            HeaderValue::from_static("public, max-age=31536000, immutable")
        );
        assert_eq!(
            data_response(&batch, true, &slot).unwrap().headers[&http::header::CACHE_CONTROL],
            "no-store"
        );
        assert_eq!(
            metadata_response(&batch, true, &slot).unwrap().headers[&closed],
            HeaderValue::from_static("true")
        );
        batch.up_to_date = true;
        let final_page = data_response(&batch, false, &slot).unwrap();
        assert_eq!(final_page.headers[&closed], "true");
        assert_eq!(final_page.headers[&http::header::CACHE_CONTROL], "no-store");
    }

    #[test]
    fn closed_sse_only_signals_eof_after_final_batch() {
        let mut batch = binary_batch();
        batch.closed = true;
        assert!(control(&batch).get("streamClosed").is_none());
        batch.up_to_date = true;
        let final_control = control(&batch);
        assert_eq!(final_control["streamClosed"], true);
        assert!(final_control.get("streamCursor").is_none());
    }

    #[test]
    fn empty_stream_cursor_is_canonical_and_not_a_request_sentinel() {
        let empty = offset_text(&[]).unwrap();
        assert_eq!(empty.len(), 48);
        assert!(StreamOffset::from_str(&empty).is_ok());
        assert_ne!(empty, "-1");
        assert_ne!(empty, "now");
    }

    #[test]
    fn malformed_internal_offsets_fail_instead_of_resetting_the_cursor() {
        let mut reserved = vec![0; 24];
        reserved[0] = 1;
        reserved[20] = 1;
        for invalid in [vec![0; 23], vec![0; 25], vec![0; 24], reserved] {
            assert!(offset_text(&invalid).is_err());
            let mut batch = binary_batch();
            batch.next_offset = invalid.clone();
            let slot = binary_slot();
            assert!(data_response(&batch, false, &slot).is_err());
            assert!(sse_batch(&batch, &mut None, DurableStreamRepresentation::Bytes).is_err());
            assert!(metadata_response(&batch, true, &slot).is_err());
            batch.next_offset.clear();
            batch.head_offset = invalid;
            assert!(metadata_response(&batch, true, &slot).is_err());
        }
    }

    #[test]
    fn head_includes_content_type_and_tail_without_body() {
        let mut batch = binary_batch();
        batch.head_offset = StreamOffset::new(OplogIndex::from_u64(23), 7)
            .as_bytes()
            .to_vec();
        let result = metadata_response(&batch, true, &binary_slot()).unwrap();
        assert!(matches!(result.body, ResponseBody::NoBody));
        assert_eq!(
            result.headers[&http::header::CONTENT_TYPE],
            HeaderValue::from_static("application/octet-stream")
        );
        assert_eq!(
            result.headers[&HeaderName::from_static("stream-next-offset")],
            offset_text(&batch.head_offset)
                .unwrap()
                .parse::<HeaderValue>()
                .unwrap()
        );
        assert_eq!(
            result.headers[&http::header::CACHE_CONTROL],
            HeaderValue::from_static("no-store")
        );
    }

    #[test]
    fn tombstone_metadata_is_not_cacheable() {
        let mut batch = binary_batch();
        batch.tombstoned = true;
        let result = metadata_response(&batch, true, &binary_slot()).unwrap();
        assert_eq!(result.status, StatusCode::GONE);
        assert_eq!(result.headers[&http::header::CACHE_CONTROL], "no-store");
    }
}

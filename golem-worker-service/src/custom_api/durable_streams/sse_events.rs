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

//! The events of an `sse` route: one for each item, and one that ends the stream.

use super::super::error::RequestHandlerError;
use super::encoding::{invocation_failure_text, json_items};
use golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotSuccess;
use golem_api_grpc::proto::golem::workerexecutor::v1::stream_slot_invocation_outcome::Outcome;
use golem_common::model::durable_stream::{StreamError, StreamTerminal};
use golem_common::model::invocation_session_public::{PublicErrorCode, PublicStreamOutcome};
use golem_common::schema::TypedSchemaValue;
use golem_schema::schema::render::{RenderError, to_json_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;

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
    // The read after the last item returns how the stream ended.
    let end = if r.closed && r.up_to_date && r.items.is_empty() {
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
/// `None` while the invocation of a stream that did not fail still runs.
fn end_event(
    r: &ReadStreamSlotSuccess,
) -> Result<Option<(&'static str, serde_json::Value)>, RequestHandlerError> {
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

fn no_public_json(what: &str, error: RenderError) -> StreamError {
    StreamError::Interrupted(format!("{what} has no JSON representation: {error}"))
}

/// The public `stream-error` JSON of `error`. A declared failure that public JSON cannot carry, such
/// as one over its collection limit, becomes a failure without the value, because every later read
/// returns the same value.
fn failure_json(error: StreamError) -> Result<serde_json::Value, RequestHandlerError> {
    let public = |error| PublicStreamOutcome::try_from(StreamTerminal::Failed(error));
    let outcome = public(error)
        .or_else(|error| {
            public(match error.code {
                PublicErrorCode::ResourceExhausted => StreamError::ResourceExhausted(format!(
                    "the declared failure has no public JSON: {}",
                    error.message
                )),
                _ => StreamError::Interrupted("the declared failure has no public JSON".into()),
            })
        })
        .map_err(anyhow::Error::from)?;
    match outcome {
        PublicStreamOutcome::Failed { error } => {
            Ok(serde_json::to_value(error).map_err(anyhow::Error::from)?)
        }
        PublicStreamOutcome::Finished | PublicStreamOutcome::ConsumerCancelled { .. } => {
            unreachable!("a failed terminal has a failed public outcome")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        StreamSlotInvocationOutcome, StreamSlotItem, stream_slot_item,
    };
    use golem_common::schema::{
        NamedFieldType, SchemaGraph, SchemaType, SchemaValue, schema_value_to_proto_with_streams,
    };
    use prost::Message;
    use test_r::test;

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

    fn completed_outcome() -> Option<StreamSlotInvocationOutcome> {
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
        // The read after the last item returns the end, so this batch does not end the stream.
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
}

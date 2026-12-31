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

//! The bridge between an open WebSocket and the session of its invocation.
//!
//! One half reads messages into the input streams, and one half writes the output streams as
//! messages. The bridge holds one message in each direction. The next message is read only when
//! the session has room for the current one, so an executor that does not acknowledge stops the
//! client, and a client that does not read stops the producer.

use super::super::http_session::{
    HttpSession, HttpSessionError, HttpSessionEvent, HttpSessionEvents, HttpSessionInput,
};
use super::messages::ItemStreams;
use crate::config::InvocationSessionConfig;
use crate::service::worker::connect_proxy::is_websocket_capacity_error;
use crate::service::worker::connect_proxy::keep_alive::{KeepAliveError, WebSocketKeepAlive};
use futures::{Sink, SinkExt, Stream, StreamExt};
use golem_api_grpc::proto::golem::worker::{
    InvocationSessionCompletion, InvocationSessionResult, OutputStreamItem, StreamDirection,
    StreamEnd, invocation_session_completion, invocation_session_result,
};
use golem_common::model::durable_stream::{
    MAX_DURABLE_STREAM_ITEM_SIZE, StreamError, StreamTerminal,
};
use golem_schema::proto::golem::schema::{SchemaValue as ProtoValue, schema_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use poem::web::websocket::{CloseCode, Message};
use prost::Message as _;
use std::io;
use std::time::Duration;
use tracing::debug;

/// How long the client has for the close handshake.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// The `stream-error` kind of a failure that is not the producer's own.
const INTERRUPTED: &str = "interrupted";

/// A close by Golem. The reason is fixed text, so it fits in a close frame.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Close {
    code: CloseCode,
    reason: &'static str,
}

impl Close {
    const COMPLETED: Self = Self {
        code: CloseCode::Normal,
        reason: "",
    };

    const TOO_LARGE: Self = Self {
        code: CloseCode::Size,
        reason: "message exceeds the size limit",
    };

    /// The client reads the whole outcome by invocation ID, so the frame has only the kind.
    fn failed(kind: &'static str) -> Self {
        Self {
            code: CloseCode::Error,
            reason: kind,
        }
    }
}

/// Why the bridge stops.
enum End {
    ClientClosed,
    ClientLost,
    Close(Close),
}

pub async fn serve(
    session: HttpSession,
    socket: impl Stream<Item = io::Result<Message>> + Sink<Message, Error = io::Error>,
    inputs: ItemStreams,
    outputs: ItemStreams,
    config: &InvocationSessionConfig,
) {
    let (sink, stream) = socket.split();
    let mut socket = WebSocketKeepAlive::from_sink_and_stream(
        Box::pin(stream),
        Box::pin(sink),
        config.keep_alive_interval,
        config.max_pong_timeout,
    )
    .pause_pong_timeout_between_reads();
    let HttpSession {
        input, mut events, ..
    } = session;
    let end = {
        let (mut sink, mut stream) = (&mut socket).split();
        tokio::select! {
            end = write_messages(&mut sink, &mut events, &outputs) => end,
            end = read_messages(&mut stream, &input, &inputs) => end,
        }
    };
    // The loss of the session's owner ends the inputs that are still open as interrupted, and
    // cancels the open outputs.
    drop(events);
    let close = match end {
        End::ClientLost => {
            debug!("WebSocket route client was lost");
            return;
        }
        End::ClientClosed => {
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, socket.close()).await;
            for stream_id in 0..inputs.len() {
                if input.finish_stream(stream_id as u64).await.is_err() {
                    break;
                }
            }
            return;
        }
        End::Close(close) => close,
    };
    drop(input);
    debug!(
        code = u16::from(close.code),
        reason = close.reason,
        "Closing WebSocket route connection"
    );
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, async {
        socket
            .send(Message::close_with(close.code, close.reason))
            .await?;
        // A socket that closes with unread data resets, and the client can lose the close frame.
        while let Some(Ok(_)) = socket.next().await {}
        io::Result::Ok(())
    })
    .await;
}

async fn read_messages(
    stream: &mut (impl Stream<Item = Result<Message, KeepAliveError<io::Error, io::Error>>> + Unpin),
    input: &HttpSessionInput,
    inputs: &ItemStreams,
) -> End {
    loop {
        let message = match stream.next().await {
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            Some(Ok(Message::Close(_))) => return End::ClientClosed,
            Some(Ok(message)) => message,
            Some(Err(KeepAliveError::Stream(error))) => return read_failure(&error),
            Some(Err(_)) | None => return End::ClientLost,
        };
        let (index, item) = match inputs.decode(message) {
            Ok(item) => item,
            Err(invalid) => {
                return End::Close(Close {
                    code: CloseCode::Invalid,
                    reason: invalid.reason(),
                });
            }
        };
        let Ok(item) = ProtoValue::try_from(item) else {
            return End::Close(Close::failed(INTERRUPTED));
        };
        // The executor would refuse the item and with it the whole session.
        if item.encoded_len() > MAX_DURABLE_STREAM_ITEM_SIZE {
            return End::Close(Close::TOO_LARGE);
        }
        if input.send_item(index as u64, item).await.is_err() {
            // The session has ended. Its last event says how to close.
            return std::future::pending().await;
        }
    }
}

/// Poem gives a tungstenite error as an `io::Error` that holds its diagnostic.
fn read_failure(error: &io::Error) -> End {
    if is_websocket_capacity_error(error) {
        return End::Close(Close::TOO_LARGE);
    }
    let diagnostic = error.to_string();
    let (code, reason) = if diagnostic.starts_with("UTF-8 encoding error") {
        (CloseCode::Invalid, "the text is not UTF-8")
    } else if diagnostic.starts_with("WebSocket protocol error")
        && !diagnostic.contains("without closing handshake")
    {
        (CloseCode::Protocol, "")
    } else {
        return End::ClientLost;
    };
    End::Close(Close { code, reason })
}

/// Writes the output items until the invocation ends or a stream fails.
async fn write_messages(
    sink: &mut (impl Sink<Message, Error = io::Error> + Unpin),
    events: &mut HttpSessionEvents,
    outputs: &ItemStreams,
) -> End {
    let mut stream_ids = Vec::new();
    loop {
        let item = match events.recv().await {
            Some(HttpSessionEvent::QueuedAccepted(_) | HttpSessionEvent::Accepted(_)) => continue,
            Some(HttpSessionEvent::Result(result)) => {
                stream_ids = output_stream_ids(&result);
                if stream_ids.len() != outputs.len() {
                    tracing::warn!("A WebSocket route result does not have its declared streams");
                    return End::Close(Close::failed(INTERRUPTED));
                }
                continue;
            }
            Some(HttpSessionEvent::OutputItem(item)) => item,
            Some(HttpSessionEvent::StreamEnd(end)) => match stream_failure(*end) {
                Some(kind) => return End::Close(Close::failed(kind)),
                None => continue,
            },
            Some(HttpSessionEvent::Finished(completion)) => {
                return End::Close(completion_close(completion));
            }
            Some(HttpSessionEvent::Error(HttpSessionError::MessageTooLarge(_))) => {
                return End::Close(Close::TOO_LARGE);
            }
            Some(HttpSessionEvent::Error(error)) => {
                debug!(?error, "WebSocket route session failed");
                return End::Close(Close::failed(INTERRUPTED));
            }
            None => {
                return End::Close(Close::failed(INTERRUPTED));
            }
        };
        let message = match output_message(item, &stream_ids, outputs) {
            Ok(message) => message,
            Err(error) => {
                tracing::warn!(error, "A WebSocket route item could not be sent");
                return End::Close(Close::failed(INTERRUPTED));
            }
        };
        if sink.send(message).await.is_err() {
            // The client can have closed the connection before this write failed. The reader then
            // has the close frame, unless it waits for the session.
            tokio::time::sleep(CLOSE_TIMEOUT).await;
            return End::ClientLost;
        }
    }
}

/// The transport IDs of the result's streams, in the order of [`ItemStreams::outputs`].
fn output_stream_ids(result: &InvocationSessionResult) -> Vec<u64> {
    let id = |value: &ProtoValue| match &value.value {
        Some(schema_value::Value::StreamReference(stream)) => Some(stream.stream_id),
        _ => None,
    };
    match &result.result {
        Some(invocation_session_result::Result::MethodResult(value)) => match &value.value {
            Some(schema_value::Value::RecordValue(record)) => {
                record.fields.iter().filter_map(id).collect()
            }
            _ => id(value).into_iter().collect(),
        },
        _ => Vec::new(),
    }
}

fn output_message(
    item: OutputStreamItem,
    stream_ids: &[u64],
    outputs: &ItemStreams,
) -> Result<Message, String> {
    let index = stream_ids
        .iter()
        .position(|id| *id == item.transport_stream_id)
        .ok_or("the item belongs to no stream of the result")?;
    let value = item
        .value
        .ok_or("the item has no value")?
        .try_into()
        .map_err(|error| format!("the item is malformed: {error}"))?;
    outputs.encode(index, value)
}

/// The kind of the failure that `end` reports for an output stream.
fn stream_failure(end: StreamEnd) -> Option<&'static str> {
    if end.direction() != StreamDirection::Output {
        // The guest has stopped reading an input. The session discards its further items.
        return None;
    }
    match end.outcome.map(StreamTerminal::try_from) {
        Some(Ok(StreamTerminal::Finished)) => None,
        Some(Ok(StreamTerminal::Failed(error))) => Some(match error {
            StreamError::Failed(_) => "failed",
            StreamError::Trapped(_) => "trapped",
            StreamError::Cancelled => "cancelled",
            StreamError::Abandoned => "abandoned",
            StreamError::Interrupted(_) => INTERRUPTED,
            StreamError::ResourceExhausted(_) => "resource-exhausted",
        }),
        Some(Ok(StreamTerminal::ConsumerCancelled { .. })) => Some("cancelled"),
        Some(Err(_)) | None => Some(INTERRUPTED),
    }
}

fn completion_close(completion: InvocationSessionCompletion) -> Close {
    match completion.outcome {
        Some(invocation_session_completion::Outcome::Success(_)) => Close::COMPLETED,
        Some(invocation_session_completion::Outcome::Failure(failure)) => {
            let error = failure
                .worker_error
                .and_then(|error| WorkerExecutorError::try_from(error).ok());
            Close::failed(match error {
                Some(WorkerExecutorError::InvocationCancelled) => "cancelled",
                _ => "trapped",
            })
        }
        None => Close::failed(INTERRUPTED),
    }
}

#[cfg(test)]
mod tests;

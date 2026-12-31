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

//! A real WebSocket client on one side of the bridge, and a scripted executor on the other.

use super::*;
use crate::config::WebSocketTransportLimits;
use crate::custom_api::http_session::HttpSessionLimits;
use crate::custom_api::http_session::tests::connection::{
    connect_with, edit_accepted, sent_end, sent_item,
};
use crate::custom_api::http_session::tests::{
    Call, Harness, accepted, call, failed, finished, harness, limits, mapping, offset, output_end,
    output_item, output_mapping, response, resumed_accepted, send, start, stream_value, uuid,
};
use crate::service::worker::InvocationRequestStream;
use crate::transport_test_support::server;
use golem_api_grpc::proto::golem::worker::{
    InputStreamAck, InvocationAccepted, InvocationResponse, invocation_response,
};
use golem_common::schema::{
    InputSchema, NamedField, NamedFieldType, OutputSchema, SchemaGraph, SchemaType,
};
use golem_schema::proto::golem::schema::{ListValue, RecordValue};
use golem_service_base::custom_api::{CompiledInputSchema, CompiledOutputSchema};
use poem::{EndpointExt, FromRequest, IntoResponse};
use std::sync::Mutex;
use test_r::{test, timeout as test_timeout};
use tokio_tungstenite::tungstenite::Message as ClientMessage;
use tokio_util::task::AbortOnDropHandle;

type Client =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

fn numbers() -> SchemaType {
    SchemaType::stream(Some(SchemaType::u8()))
}

fn inputs(names: &[&str], stream: SchemaType) -> ItemStreams {
    ItemStreams::inputs(&CompiledInputSchema {
        graph: SchemaGraph::empty(),
        input_schema: InputSchema::parameters(
            names
                .iter()
                .map(|name| NamedField::user_supplied(*name, stream.clone()))
                .collect::<Vec<_>>(),
        ),
    })
    .unwrap()
}

fn outputs(names: &[&str]) -> ItemStreams {
    let ty = match names {
        [] => numbers(),
        names => SchemaType::record(
            names
                .iter()
                .map(|name| NamedFieldType {
                    name: (*name).into(),
                    body: numbers(),
                    metadata: Default::default(),
                })
                .collect(),
        ),
    };
    ItemStreams::outputs(&CompiledOutputSchema {
        graph: SchemaGraph::anonymous(ty.clone()),
        output_schema: OutputSchema::Single(Box::new(ty)),
    })
    .unwrap()
}

/// The bridge numbers its input streams from 0.
fn input_mappings(count: u64) -> impl Fn(&mut InvocationAccepted) {
    move |accepted| {
        accepted.stream_mappings = (0..count)
            .map(|id| {
                let mut mapping = mapping(None);
                mapping.transport_stream_id = id;
                mapping.handle.as_mut().unwrap().stream_id = Some(uuid(101 + id));
                mapping
            })
            .collect();
    }
}

fn ack(stream_id: u64, sequence: u64) -> InvocationResponse {
    response(invocation_response::Response::InputAck(InputStreamAck {
        transport_stream_id: stream_id,
        highest_contiguous_sequence: sequence,
        logical_item_count: 1,
        durable_stream_id: Some(uuid(101 + stream_id)),
        resulting_offset: offset(sequence),
        epoch: 1,
        new_stream_mappings: vec![],
    }))
}

/// The guest has ended without reading the rest of its input, which ends the input at `sequence`.
fn input_unread(sequence: u64) -> InvocationResponse {
    let mut end = output_end(sequence, 1);
    let Some(invocation_response::Response::StreamEnd(stream_end)) = &mut end.response else {
        unreachable!()
    };
    stream_end.transport_stream_id = 0;
    stream_end.durable_stream_id = Some(uuid(101));
    stream_end.set_direction(StreamDirection::Input);
    stream_end.outcome = Some(
        StreamTerminal::ConsumerCancelled { details: None }
            .try_into()
            .unwrap(),
    );
    end
}

fn message_limit(max_message_size: usize) -> InvocationSessionConfig {
    InvocationSessionConfig {
        websocket: WebSocketTransportLimits {
            max_message_size,
            max_frame_size: max_message_size,
            ..Default::default()
        },
        ..Default::default()
    }
}

struct Connection {
    executor: Harness,
    requests: InvocationRequestStream,
    client: Client,
    _server: AbortOnDropHandle<io::Result<()>>,
}

impl Connection {
    async fn open(attempts: usize) -> Self {
        Self::open_with(attempts, limits(), &["in"], outputs(&[])).await
    }

    async fn open_with(
        attempts: usize,
        limits: HttpSessionLimits,
        input_names: &[&str],
        outputs: ItemStreams,
    ) -> Self {
        Self::open_streams(
            attempts,
            limits,
            inputs(input_names, numbers()),
            outputs,
            message_limit(1024),
        )
        .await
    }

    /// Connects a client to an accepted invocation with the given streams.
    async fn open_streams(
        attempts: usize,
        limits: HttpSessionLimits,
        inputs: ItemStreams,
        outputs: ItemStreams,
        config: InvocationSessionConfig,
    ) -> Self {
        let input_count = inputs.len() as u64;
        let mut start = start();
        start.input = Some(ProtoValue {
            value: Some(schema_value::Value::ListValue(ListValue {
                elements: (0..input_count).map(stream_value).collect(),
            })),
        });
        let mut executor = harness(attempts);
        let session = connect_with(&executor, start, limits);
        let bridge = Mutex::new(Some((session, inputs, outputs, config)));
        let endpoint = poem::endpoint::make(move |request: poem::Request| {
            let (session, inputs, outputs, config) = bridge.lock().unwrap().take().unwrap();
            async move {
                poem::web::websocket::WebSocket::from_request(&request, &mut Default::default())
                    .await
                    .unwrap()
                    .config(config.websocket.websocket_config())
                    .on_upgrade(move |socket| async move {
                        serve(session, socket, inputs, outputs, &config).await
                    })
                    .into_response()
            }
        });
        let (address, server) = server(endpoint.map_to_response()).await;
        let (client, _) = tokio_tungstenite::connect_async(format!("ws://{address}/"))
            .await
            .unwrap();
        let Call::Start(_, requests) = call(&mut executor.calls).await else {
            panic!("the session starts once")
        };
        let connection = Self {
            executor,
            requests,
            client,
            _server: server,
        };
        connection
            .respond(edit_accepted(
                accepted(1, None),
                input_mappings(input_count),
            ))
            .await;
        connection
    }

    async fn respond(&self, response: InvocationResponse) {
        send(&self.executor.response_txs[0], response).await;
    }

    async fn say(&mut self, text: &str) {
        self.client.send(ClientMessage::text(text)).await.unwrap();
    }

    async fn heard(&mut self) -> ClientMessage {
        tokio::time::timeout(Duration::from_secs(5), self.client.next())
            .await
            .expect("the client gets a message")
            .expect("the connection is open")
            .expect("the connection is not reset")
    }

    async fn closed(&mut self) -> (u16, String) {
        match self.heard().await {
            ClientMessage::Close(Some(frame)) => (frame.code.into(), frame.reason.to_string()),
            message => panic!("expected a close frame, got {message:?}"),
        }
    }

    /// The input ends after `sequence` items, and the invocation is not cancelled.
    async fn assert_input_ends(&mut self, sequence: u64, clean: bool) {
        let (stream, end_sequence, terminal) = sent_end(&mut self.requests).await;
        assert_eq!((stream, end_sequence), (0, sequence));
        match terminal {
            StreamTerminal::Finished => assert!(clean),
            StreamTerminal::Failed(StreamError::Interrupted(_)) => assert!(!clean),
            terminal => panic!("unexpected terminal {terminal:?}"),
        }
        self.respond(ack(0, sequence)).await;
        assert!(
            tokio::time::timeout(Duration::from_secs(5), self.requests.next())
                .await
                .unwrap()
                .is_none()
        );
        assert!(self.executor.cleanups.try_recv().is_err());
    }
}

fn item(value: u32) -> ProtoValue {
    ProtoValue {
        value: Some(schema_value::Value::U8Value(value)),
    }
}

fn single_result() -> InvocationResponse {
    crate::custom_api::http_session::tests::stream_result()
}

fn output_failure(error: StreamTerminal) -> InvocationResponse {
    let mut end = output_end(0, 1);
    let Some(invocation_response::Response::StreamEnd(stream_end)) = &mut end.response else {
        unreachable!()
    };
    stream_end.outcome = Some(error.try_into().unwrap());
    end
}

#[test]
#[test_timeout("20s")]
async fn messages_are_items_both_ways_and_completion_closes_with_1000() {
    let mut connection = Connection::open(1).await;
    connection.say("1").await;
    connection.say("2").await;
    assert_eq!(sent_item(&mut connection.requests).await, (0, 0, item(1)));
    assert_eq!(sent_item(&mut connection.requests).await, (0, 1, item(2)));

    connection.respond(single_result()).await;
    connection.respond(output_item(0)).await;
    connection.respond(output_item(1)).await;
    assert_eq!(connection.heard().await, ClientMessage::text("7"));
    assert_eq!(connection.heard().await, ClientMessage::text("7"));

    // The end of the output is not the end of the invocation.
    connection.respond(output_end(2, 1)).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), connection.client.next())
            .await
            .is_err()
    );
    connection.respond(ack(0, 0)).await;
    connection.respond(ack(0, 1)).await;
    connection.respond(input_unread(2)).await;
    connection.respond(finished()).await;
    assert_eq!(connection.closed().await, (1000, String::new()));
}

#[test]
#[test_timeout("60s")]
async fn every_failure_closes_with_1011_and_only_its_kind() {
    let secret = || "secret".to_string();
    let cancelled = {
        let mut cancelled = failed();
        let Some(invocation_response::Response::Finished(InvocationSessionCompletion {
            outcome: Some(invocation_session_completion::Outcome::Failure(failure)),
        })) = &mut cancelled.response
        else {
            unreachable!()
        };
        failure.worker_error = Some(WorkerExecutorError::InvocationCancelled.into());
        cancelled
    };
    for (end, kind) in [
        (
            output_failure(StreamTerminal::Failed(StreamError::Trapped(secret()))),
            "trapped",
        ),
        (
            output_failure(StreamTerminal::Failed(StreamError::Cancelled)),
            "cancelled",
        ),
        (
            output_failure(StreamTerminal::Failed(StreamError::Abandoned)),
            "abandoned",
        ),
        (
            output_failure(StreamTerminal::Failed(StreamError::Interrupted(secret()))),
            "interrupted",
        ),
        (
            output_failure(StreamTerminal::Failed(StreamError::ResourceExhausted(
                secret(),
            ))),
            "resource-exhausted",
        ),
        (failed(), "trapped"),
        (cancelled, "cancelled"),
    ] {
        let mut connection = Connection::open(1).await;
        connection.respond(input_unread(0)).await;
        // An invocation that fails before it returns has no output stream to fail.
        if !matches!(
            end.response,
            Some(invocation_response::Response::Finished(_))
        ) {
            connection.respond(single_result()).await;
        }
        connection.respond(end).await;
        assert_eq!(connection.closed().await, (1011, kind.to_string()));
    }
}

#[test]
#[test_timeout("20s")]
async fn an_invalid_message_closes_with_1007_and_interrupts_the_input_without_an_item() {
    for invalid in [
        ClientMessage::text("256"),
        ClientMessage::text("\"1\""),
        ClientMessage::binary(vec![1]),
    ] {
        let mut connection = Connection::open(1).await;
        connection.say("1").await;
        connection.client.send(invalid).await.unwrap();
        assert_eq!(sent_item(&mut connection.requests).await, (0, 0, item(1)));
        connection.respond(ack(0, 0)).await;
        assert_eq!(connection.closed().await.0, 1007);
        connection.assert_input_ends(1, false).await;
    }
}

#[test]
#[test_timeout("20s")]
async fn a_message_above_the_limit_closes_with_1009_and_interrupts_the_input() {
    let mut connection = Connection::open(1).await;
    connection.say(&" ".repeat(1025)).await;
    assert_eq!(connection.closed().await.0, 1009);
    connection.assert_input_ends(0, false).await;
}

#[test]
#[test_timeout("60s")]
async fn an_item_above_the_durable_stream_limit_closes_with_1009_and_is_not_sent() {
    const LIMIT: usize = 16 * 1024 * 1024;
    let mut connection = Connection::open_streams(
        1,
        limits(),
        inputs(&["in"], SchemaType::stream(Some(SchemaType::string()))),
        outputs(&[]),
        message_limit(2 * LIMIT),
    )
    .await;
    // The limit is on the encoded item, which is a few bytes longer than its text.
    let fits = "x".repeat(LIMIT - 64);
    connection.say(&format!("\"{fits}\"")).await;
    let (_, _, sent) = sent_item(&mut connection.requests).await;
    assert!(sent.value == Some(schema_value::Value::StringValue(fits)));
    connection.respond(ack(0, 0)).await;
    connection.say(&format!("\"{}\"", "x".repeat(LIMIT))).await;
    assert_eq!(connection.closed().await.0, 1009);
    connection.assert_input_ends(1, false).await;
}

#[test]
#[test_timeout("20s")]
async fn a_client_close_finishes_the_input_and_a_lost_client_interrupts_it() {
    let mut connection = Connection::open(1).await;
    connection
        .client
        .close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
            code: 1000.into(),
            reason: "".into(),
        }))
        .await
        .unwrap();
    assert_eq!(connection.closed().await.0, 1000);
    connection.assert_input_ends(0, true).await;

    let mut connection = Connection::open(1).await;
    let tokio_tungstenite::MaybeTlsStream::Plain(stream) = connection.client.get_mut() else {
        unreachable!()
    };
    tokio::io::AsyncWriteExt::shutdown(stream).await.unwrap();
    connection.assert_input_ends(0, false).await;
}

#[test]
#[test_timeout("20s")]
async fn an_executor_that_does_not_acknowledge_stops_the_client() {
    const WINDOW: usize = 3;
    let limits = HttpSessionLimits {
        retained_input_frames: WINDOW,
        ..limits()
    };
    let mut connection = Connection::open_with(1, limits, &["in"], outputs(&[])).await;
    for value in 0..10 {
        connection.say(&value.to_string()).await;
    }
    for value in 0..WINDOW as u32 {
        assert_eq!(sent_item(&mut connection.requests).await.2, item(value));
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(200), connection.requests.next())
            .await
            .is_err(),
        "no item passes the window"
    );
    for value in WINDOW as u32..10 {
        connection
            .respond(ack(0, u64::from(value) - WINDOW as u64))
            .await;
        assert_eq!(sent_item(&mut connection.requests).await.2, item(value));
    }
}

#[test]
#[test_timeout("20s")]
async fn a_pong_that_waits_behind_an_unacknowledged_item_is_not_late() {
    const PONG_TIMEOUT: Duration = Duration::from_millis(500);
    let limits = HttpSessionLimits {
        retained_input_frames: 1,
        ..limits()
    };
    let config = InvocationSessionConfig {
        keep_alive_interval: Duration::from_millis(50),
        max_pong_timeout: PONG_TIMEOUT,
        ..message_limit(1024)
    };
    let mut connection =
        Connection::open_streams(1, limits, inputs(&["in"], numbers()), outputs(&[]), config).await;
    // The first item takes the only room, because the executor does not acknowledge it yet.
    connection.say("0").await;
    assert_eq!(sent_item(&mut connection.requests).await.2, item(0));
    assert!(matches!(connection.heard().await, ClientMessage::Ping(_)));
    // The client library writes its Pong after this item, and the bridge waits for room before it
    // reads that far.
    connection.say("1").await;
    tokio::time::sleep(PONG_TIMEOUT * 2).await;

    connection.respond(ack(0, 0)).await;
    assert_eq!(sent_item(&mut connection.requests).await.2, item(1));
    connection.say("2").await;
    connection.respond(ack(0, 1)).await;
    assert_eq!(sent_item(&mut connection.requests).await.2, item(2));
}

#[test]
#[test_timeout("20s")]
async fn envelopes_reach_the_stream_that_they_name() {
    let mut connection = Connection::open_with(
        1,
        limits(),
        &["left", "right"],
        outputs(&["first", "second"]),
    )
    .await;
    connection.say(r#"{"stream":"right","item":5}"#).await;
    connection.say(r#"{"stream":"left","item":6}"#).await;
    assert_eq!(sent_item(&mut connection.requests).await, (1, 0, item(5)));
    assert_eq!(sent_item(&mut connection.requests).await, (0, 0, item(6)));

    // The executor numbers the result's streams in its own way.
    let mut result = single_result();
    let Some(invocation_response::Response::Result(session_result)) = &mut result.response else {
        unreachable!()
    };
    let mut other = output_mapping();
    other.transport_stream_id = 4;
    other.handle.as_mut().unwrap().stream_id = Some(uuid(104));
    session_result.new_stream_mappings.push(other);
    session_result.result = Some(invocation_session_result::Result::MethodResult(
        ProtoValue {
            value: Some(schema_value::Value::RecordValue(RecordValue {
                fields: vec![stream_value(9), stream_value(4)],
            })),
        },
    ));
    connection.respond(result).await;
    connection.respond(output_item(0)).await;
    let mut second = output_item(0);
    let Some(invocation_response::Response::OutputItem(output)) = &mut second.response else {
        unreachable!()
    };
    output.transport_stream_id = 4;
    output.durable_stream_id = Some(uuid(104));
    connection.respond(second).await;
    for name in ["first", "second"] {
        let ClientMessage::Text(text) = connection.heard().await else {
            panic!("an envelope is a text message")
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
            serde_json::json!({"stream": name, "item": 7})
        );
    }

    connection.say(r#"{"stream":"middle","item":5}"#).await;
    assert_eq!(connection.closed().await.0, 1007);
}

#[test]
#[test_timeout("20s")]
async fn the_client_does_not_see_the_loss_of_the_executor() {
    let mut connection = Connection::open(2).await;
    connection.respond(single_result()).await;
    connection.respond(output_item(0)).await;
    assert_eq!(connection.heard().await, ClientMessage::text("7"));

    drop(connection.executor.response_txs.remove(0));
    let Call::Resume(resume, requests) = call(&mut connection.executor.calls).await else {
        panic!("the session resumes")
    };
    connection.requests = requests;
    connection
        .respond(edit_accepted(resumed_accepted(&resume, None), |accepted| {
            input_mappings(1)(accepted);
            accepted.stream_mappings.push(output_mapping());
        }))
        .await;
    connection.say("3").await;
    assert_eq!(sent_item(&mut connection.requests).await, (0, 0, item(3)));
    let mut next = output_item(1);
    let Some(invocation_response::Response::OutputItem(output)) = &mut next.response else {
        unreachable!()
    };
    output.epoch = 2;
    connection.respond(next).await;
    assert_eq!(connection.heard().await, ClientMessage::text("7"));
}

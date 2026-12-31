// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::bindings::golem::websocket::client::{
    Error, Message, WebsocketConnection as RawWebsocketConnection,
};

pub use crate::bindings::golem::websocket::client::{
    CloseInfo as WebSocketCloseInfo, Error as WebSocketError, Message as WebSocketMessage,
    ReconstructionPolicy as WebSocketReconstructionPolicy,
};

use crate::schema::conversion::default_type_id_from;
use crate::schema::websocket_message::{
    BINARY_CASE, BINARY_CASE_NAME, TEXT_CASE, TEXT_CASE_NAME, WEBSOCKET_MESSAGE_ROLE,
    binary_message_value, text_message_value, websocket_message_schema_type,
};
use crate::schema::wit::{direct, wire};
use crate::schema::{
    FromSchema, FromSchemaError, IntoSchema, SchemaBuilder, SchemaType, SchemaValue, TypeId,
    VariantValuePayload,
};

/// A WebSocket connection with both blocking and async receive methods.
pub struct WebsocketConnection {
    inner: RawWebsocketConnection,
}

impl WebsocketConnection {
    /// Connect to a WebSocket server at the given URL (ws:// or wss://).
    /// Optional headers for auth, subprotocols, etc.
    ///
    /// `None` as `reconstruction_policy` sends no policy, so the host default
    /// [`WebSocketReconstructionPolicy::ReportConnectionLoss`] applies: after runtime
    /// reconstruction the next operation returns [`WebSocketError::SessionLost`] and no
    /// replacement connection is opened. Choose
    /// [`WebSocketReconstructionPolicy::ReconnectAutomatically`] only when the peer accepts a
    /// new session in place of the lost one.
    pub async fn connect(
        url: &str,
        headers: Option<Vec<(String, String)>>,
        reconstruction_policy: Option<WebSocketReconstructionPolicy>,
    ) -> Result<Self, Error> {
        RawWebsocketConnection::connect(url.to_owned(), headers, reconstruction_policy)
            .await
            .map(|inner| Self { inner })
    }

    /// Send a message (text or binary).
    pub async fn send(&self, message: &Message) -> Result<(), Error> {
        self.inner.send(message.clone()).await
    }

    /// Receive the next message, blocking until one is available.
    pub fn blocking_receive(&self) -> Result<Message, Error> {
        wit_bindgen::block_on(async move { self.inner.receive().await })
    }

    /// Receive the next message, blocking with a timeout in milliseconds.
    /// Returns `None` if the timeout expires before a message arrives.
    pub fn blocking_receive_with_timeout(&self, timeout_ms: u64) -> Result<Option<Message>, Error> {
        wit_bindgen::block_on(async move { self.inner.receive_with_timeout(timeout_ms).await })
    }

    /// Receive the next message asynchronously.
    /// Yields the current task until a message is available.
    pub async fn receive(&self) -> Result<Message, Error> {
        self.inner.receive().await
    }

    /// Receive the next message asynchronously with a timeout in milliseconds.
    /// Yields the current task; returns `None` if the timeout expires before a message arrives.
    pub async fn receive_with_timeout(&self, timeout_ms: u64) -> Result<Option<Message>, Error> {
        self.inner.receive_with_timeout(timeout_ms).await
    }

    /// Send a close frame with optional code and reason.
    pub async fn close(&self, code: Option<u16>, reason: Option<String>) -> Result<(), Error> {
        self.inner.close(code, reason).await
    }
}

// `WebSocketMessage` is a schema type, so it can be the item type of a stream. On a `webSocket`
// route, each item is one text or binary message of the connection when this is the only item
// stream in its direction. With several, each message is the JSON envelope
// `{"stream": name, "item": value}`.

impl direct::WireSchema for WebSocketMessage {
    fn append_schema(builder: &mut direct::WireSchemaBuilder) -> wire::TypeNodeIndex {
        let text = builder.push(wire::SchemaTypeBody::StringType);
        let binary = builder.push(wire::SchemaTypeBody::BinaryType(wire::BinaryRestrictions {
            mime_types: None,
            min_bytes: None,
            max_bytes: None,
        }));
        let case = |name: &str, payload| wire::VariantCaseType {
            name: name.to_string(),
            payload: Some(payload),
            metadata: direct::empty_metadata(),
        };
        let mut metadata = direct::empty_metadata();
        metadata.role = Some(wire::Role::Other(WEBSOCKET_MESSAGE_ROLE.to_string()));
        builder.push_with_metadata(
            wire::SchemaTypeBody::VariantType(vec![
                case(TEXT_CASE_NAME, text),
                case(BINARY_CASE_NAME, binary),
            ]),
            metadata,
        )
    }
}

impl direct::IntoWire for WebSocketMessage {
    const NEEDS_PREPARATION: bool = false;

    fn write_wire(
        &self,
        writer: &mut direct::WireWriter,
    ) -> Result<wire::ValueNodeIndex, direct::WireError> {
        let (case, node) = match self {
            Message::Text(text) => (TEXT_CASE, wire::SchemaValueNode::StringValue(text.clone())),
            Message::Binary(bytes) => (
                BINARY_CASE,
                wire::SchemaValueNode::BinaryValue(wire::BinaryValuePayload {
                    bytes: bytes.clone(),
                    mime_type: None,
                }),
            ),
        };
        let payload = writer.push(node);
        Ok(writer.push(wire::SchemaValueNode::VariantValue(
            wire::VariantValuePayload {
                case,
                payload: Some(payload),
            },
        )))
    }
}

impl direct::FromWire for WebSocketMessage {
    fn read_wire(
        reader: &mut direct::WireReader,
        index: wire::ValueNodeIndex,
    ) -> Result<Self, direct::WireError> {
        let wire::SchemaValueNode::VariantValue(message) = reader.take(index)? else {
            return Err(direct::WireError::Shape("WebSocket message"));
        };
        let payload = message
            .payload
            .ok_or(direct::WireError::Shape("WebSocket message payload"))?;
        match (message.case, reader.take(payload)?) {
            (TEXT_CASE, wire::SchemaValueNode::StringValue(text)) => Ok(Message::Text(text)),
            (BINARY_CASE, wire::SchemaValueNode::BinaryValue(binary)) => {
                Ok(Message::Binary(binary.bytes))
            }
            _ => Err(direct::WireError::Shape("WebSocket message case")),
        }
    }
}

impl IntoSchema for WebSocketMessage {
    fn type_id() -> TypeId {
        default_type_id_from(std::any::type_name::<Self>())
    }

    fn register_in(_: &mut SchemaBuilder) -> SchemaType {
        websocket_message_schema_type()
    }

    fn to_value(&self) -> SchemaValue {
        match self {
            Message::Text(text) => text_message_value(text.clone()),
            Message::Binary(bytes) => binary_message_value(bytes.clone()),
        }
    }
}

impl FromSchema for WebSocketMessage {
    fn from_value(value: &SchemaValue) -> Result<Self, FromSchemaError> {
        if let SchemaValue::Variant(VariantValuePayload {
            case,
            payload: Some(payload),
        }) = value
        {
            match (*case, payload.as_ref()) {
                (TEXT_CASE, SchemaValue::String(text)) => return Ok(Message::Text(text.clone())),
                (BINARY_CASE, SchemaValue::Binary(binary)) => {
                    return Ok(Message::Binary(binary.bytes.clone()));
                }
                _ => {}
            }
        }
        Err(FromSchemaError::custom(format!(
            "Expected a WebSocket message, got {value:?}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::websocket_message::is_websocket_message_schema_type;
    use crate::schema::wit::{decode_graph, decode_value};
    use test_r::test;

    #[test]
    fn messages_round_trip_through_the_wire_with_their_kind() {
        let graph = decode_graph(&direct::schema::<WebSocketMessage>()).unwrap();
        assert!(is_websocket_message_schema_type(&graph, &graph.root).unwrap());

        for (message, value) in [
            (
                Message::Text("hello".into()),
                text_message_value("hello".into()),
            ),
            (Message::Text(String::new()), text_message_value("".into())),
            (
                Message::Binary(vec![0, 159, 255]),
                binary_message_value(vec![0, 159, 255]),
            ),
            (Message::Binary(vec![]), binary_message_value(vec![])),
            (
                Message::Binary(b"valid utf-8".to_vec()),
                binary_message_value(b"valid utf-8".to_vec()),
            ),
        ] {
            assert_eq!(message.to_value(), value);
            assert_eq!(
                decode_value(direct::encode(&message).unwrap()).unwrap(),
                value
            );
            let decoded: WebSocketMessage =
                direct::decode(direct::encode(&message).unwrap()).unwrap();
            assert_eq!(decoded.to_value(), value);
            assert_eq!(
                WebSocketMessage::from_value(&value).unwrap().to_value(),
                value
            );
        }
    }
}

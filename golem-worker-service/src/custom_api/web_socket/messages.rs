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

//! The mapping between WebSocket messages and stream items, for the item streams of one direction.
//!
//! With at most one stream in the direction, a message is one bare item: an item of the WebSocket
//! message type travels as a message of its kind, and any other item as a text message that holds
//! its JSON form. With several streams, every message is a text message that holds the envelope
//! `{"stream": <name>, "item": <JSON form>}`.

use golem_common::schema::validation::validate_value;
use golem_common::schema::{FieldSource, OutputSchema, SchemaGraph, SchemaType, SchemaValue};
use golem_schema::schema::render::{from_untrusted_json_value, to_json_value};
use golem_schema::schema::websocket_message::{
    BINARY_CASE, TEXT_CASE, binary_message_value, is_websocket_message_schema_type,
    text_message_value,
};
use golem_service_base::custom_api::{CompiledInputSchema, CompiledOutputSchema};
use poem::web::websocket::Message;
use serde::{Deserialize, Serialize};

/// The name of the stream that a method returns directly.
const RESULT_STREAM: &str = "$result";

/// Why a client message is not an item of the route. It becomes the reason of the close frame, so
/// it is short and holds nothing that the client sent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidMessage(&'static str);

impl InvalidMessage {
    pub fn reason(self) -> &'static str {
        self.0
    }
}

pub struct ItemStreams {
    graph: SchemaGraph,
    streams: Vec<ItemStream>,
}

struct ItemStream {
    name: String,
    item: SchemaType,
    is_web_socket_message: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    stream: String,
    item: serde_json::Value,
}

impl ItemStreams {
    /// The top-level stream inputs in declaration order.
    pub fn inputs(input: &CompiledInputSchema) -> Result<Self, String> {
        Self::of_fields(
            &input.graph,
            input
                .input_schema
                .fields()
                .iter()
                .filter(|field| matches!(field.source, FieldSource::UserSupplied))
                .map(|field| (field.name.as_str(), &field.schema)),
        )
    }

    /// The returned stream, or the stream fields of the returned record in declaration order.
    pub fn outputs(output: &CompiledOutputSchema) -> Result<Self, String> {
        let graph = &output.graph;
        match &output.output_schema {
            OutputSchema::Unit => Self::of_fields(graph, []),
            OutputSchema::Single(ty) => match resolve(graph, ty)? {
                SchemaType::Record { fields, .. } => Self::of_fields(
                    graph,
                    fields
                        .iter()
                        .map(|field| (field.name.as_str(), &field.body)),
                ),
                _ => Self::of_fields(graph, [(RESULT_STREAM, &**ty)]),
            },
        }
    }

    fn of_fields<'a>(
        graph: &SchemaGraph,
        fields: impl IntoIterator<Item = (&'a str, &'a SchemaType)>,
    ) -> Result<Self, String> {
        let mut streams = Vec::new();
        for (name, ty) in fields {
            if let SchemaType::Stream { inner, .. } = resolve(graph, ty)? {
                let item = inner
                    .as_deref()
                    .ok_or_else(|| format!("stream '{name}' has no item type"))?;
                streams.push(ItemStream {
                    name: name.to_owned(),
                    item: item.clone(),
                    is_web_socket_message: is_websocket_message_schema_type(graph, item)
                        .map_err(|error| error.to_string())?,
                });
            }
        }
        Ok(Self {
            graph: graph.clone(),
            streams,
        })
    }

    pub fn len(&self) -> usize {
        self.streams.len()
    }

    /// The stream that a data message belongs to, by position, and its item.
    pub fn decode(&self, message: Message) -> Result<(usize, SchemaValue), InvalidMessage> {
        match self.streams.as_slice() {
            [] => Err(InvalidMessage("the route takes no messages")),
            [stream] => {
                let item = match message {
                    Message::Text(text) if stream.is_web_socket_message => text_message_value(text),
                    Message::Binary(bytes) if stream.is_web_socket_message => {
                        binary_message_value(bytes)
                    }
                    Message::Text(text) => self.item_from_json(stream, &parse_json(&text)?)?,
                    _ => return Err(InvalidMessage("the route takes JSON text messages")),
                };
                Ok((0, item))
            }
            streams => {
                let Message::Text(text) = message else {
                    return Err(InvalidMessage("the route takes stream envelopes"));
                };
                let envelope: Envelope = serde_json::from_str(&text)
                    .map_err(|_| InvalidMessage("the route takes stream envelopes"))?;
                let index = streams
                    .iter()
                    .position(|stream| stream.name == envelope.stream)
                    .ok_or(InvalidMessage("unknown stream"))?;
                Ok((index, self.item_from_json(&streams[index], &envelope.item)?))
            }
        }
    }

    /// The message that carries an item of the stream at `index`.
    pub fn encode(&self, index: usize, item: SchemaValue) -> Result<Message, String> {
        let stream = self
            .streams
            .get(index)
            .ok_or_else(|| format!("the route has no stream {index}"))?;
        if self.streams.len() == 1 && stream.is_web_socket_message {
            return web_socket_message(item);
        }
        let item =
            to_json_value(&self.graph, &stream.item, &item).map_err(|error| error.to_string())?;
        let text = if self.streams.len() == 1 {
            serde_json::to_string(&item)
        } else {
            serde_json::to_string(&Envelope {
                stream: stream.name.clone(),
                item,
            })
        };
        text.map(Message::Text).map_err(|error| error.to_string())
    }

    fn item_from_json(
        &self,
        stream: &ItemStream,
        json: &serde_json::Value,
    ) -> Result<SchemaValue, InvalidMessage> {
        const MISMATCH: InvalidMessage = InvalidMessage("the item does not match its type");
        let item =
            from_untrusted_json_value(&self.graph, &stream.item, json).map_err(|_| MISMATCH)?;
        validate_value(&self.graph, &stream.item, &item).map_err(|_| MISMATCH)?;
        Ok(item)
    }
}

fn resolve<'a>(graph: &'a SchemaGraph, ty: &'a SchemaType) -> Result<&'a SchemaType, String> {
    graph.resolve_ref(ty).map_err(|error| error.to_string())
}

fn parse_json(text: &str) -> Result<serde_json::Value, InvalidMessage> {
    serde_json::from_str(text).map_err(|_| InvalidMessage("the message is not JSON"))
}

fn web_socket_message(item: SchemaValue) -> Result<Message, String> {
    if let SchemaValue::Variant(variant) = item {
        match (variant.case, variant.payload.map(|payload| *payload)) {
            (TEXT_CASE, Some(SchemaValue::String(text))) => return Ok(Message::Text(text)),
            (BINARY_CASE, Some(SchemaValue::Binary(binary))) => {
                return Ok(Message::Binary(binary.bytes));
            }
            _ => {}
        }
    }
    Err("the item is not a WebSocket message".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::schema::{InputSchema, NamedField, NamedFieldType};
    use golem_schema::schema::websocket_message::websocket_message_schema_type;
    use test_r::test;

    fn stream(item: SchemaType) -> SchemaType {
        SchemaType::stream(Some(item))
    }

    fn inputs(fields: Vec<(&str, SchemaType)>) -> ItemStreams {
        let input_schema = InputSchema::parameters(
            fields
                .into_iter()
                .map(|(name, ty)| NamedField::user_supplied(name, ty))
                .collect::<Vec<_>>(),
        );
        ItemStreams::inputs(&CompiledInputSchema {
            graph: SchemaGraph::empty(),
            input_schema,
        })
        .unwrap()
    }

    fn outputs(ty: SchemaType) -> ItemStreams {
        ItemStreams::outputs(&CompiledOutputSchema {
            graph: SchemaGraph::anonymous(ty.clone()),
            output_schema: OutputSchema::Single(Box::new(ty)),
        })
        .unwrap()
    }

    fn text(value: &str) -> Message {
        Message::Text(value.into())
    }

    #[test]
    fn a_web_socket_message_item_keeps_its_kind_and_its_content() {
        let input = inputs(vec![
            ("room", SchemaType::string()),
            ("messages", stream(websocket_message_schema_type())),
        ]);
        // JSON-looking text stays text.
        assert_eq!(
            input.decode(text("{\"a\":1}")).unwrap(),
            (0, text_message_value("{\"a\":1}".into()))
        );
        assert_eq!(
            input.decode(Message::Binary(vec![0, 255])).unwrap(),
            (0, binary_message_value(vec![0, 255]))
        );

        let output = outputs(stream(websocket_message_schema_type()));
        assert_eq!(
            output.encode(0, text_message_value("hi".into())).unwrap(),
            text("hi")
        );
        assert_eq!(
            output.encode(0, binary_message_value(vec![7])).unwrap(),
            Message::Binary(vec![7])
        );
    }

    #[test]
    fn a_bare_item_of_another_type_is_one_json_text_message() {
        let input = inputs(vec![("numbers", stream(SchemaType::u8()))]);
        assert_eq!(input.decode(text("7")).unwrap(), (0, SchemaValue::U8(7)));
        for message in [text("256"), text("\"7\""), text("7 8"), text("")] {
            assert!(input.decode(message.clone()).is_err(), "{message:?}");
        }
        assert!(input.decode(Message::Binary(b"7".to_vec())).is_err());

        let output = outputs(stream(SchemaType::string()));
        assert_eq!(
            output
                .encode(0, SchemaValue::String("a\"b".into()))
                .unwrap(),
            text("\"a\\\"b\"")
        );
    }

    #[test]
    fn several_streams_in_a_direction_travel_in_envelopes() {
        let input = inputs(vec![
            ("names", stream(SchemaType::string())),
            ("limit", SchemaType::u32()),
            ("counts", stream(SchemaType::u32())),
        ]);
        assert_eq!(input.len(), 2);
        assert_eq!(
            input
                .decode(text("{\"stream\":\"counts\",\"item\":3}"))
                .unwrap(),
            (1, SchemaValue::U32(3))
        );
        assert_eq!(
            input.decode(text("{\"stream\":\"limit\",\"item\":3}")),
            Err(InvalidMessage("unknown stream"))
        );
        for bare in ["3", "{\"stream\":\"counts\"}", "{\"item\":3}"] {
            assert_eq!(
                input.decode(text(bare)),
                Err(InvalidMessage("the route takes stream envelopes")),
                "{bare}"
            );
        }
        // An item goes to the type of the stream that its envelope names.
        assert_eq!(
            input.decode(text("{\"stream\":\"names\",\"item\":3}")),
            Err(InvalidMessage("the item does not match its type"))
        );

        let output = outputs(SchemaType::record(
            [
                ("events", stream(SchemaType::string())),
                ("messages", stream(websocket_message_schema_type())),
            ]
            .into_iter()
            .map(|(name, body)| NamedFieldType {
                name: name.into(),
                body,
                metadata: Default::default(),
            })
            .collect(),
        ));
        let Message::Text(message) = output.encode(1, text_message_value("hi".into())).unwrap()
        else {
            panic!("an envelope is a text message");
        };
        let message: serde_json::Value = serde_json::from_str(&message).unwrap();
        assert_eq!(message["stream"], "messages");
        assert_eq!(message["item"]["text"], "hi");
    }

    #[test]
    fn a_route_without_input_streams_takes_no_messages() {
        let input = inputs(vec![("room", SchemaType::string())]);
        assert!(input.decode(text("\"hi\"")).is_err());
    }

    #[test]
    fn close_reasons_fit_in_a_close_frame() {
        let one = inputs(vec![("a", stream(SchemaType::u8()))]);
        let two = inputs(vec![
            ("a", stream(SchemaType::u8())),
            ("b", stream(SchemaType::u8())),
        ]);
        let long = "x".repeat(1000);
        for error in [
            one.decode(text(&long)),
            one.decode(text(&format!("\"{long}\""))),
            two.decode(text(&long)),
            two.decode(text(&format!("{{\"stream\":\"{long}\",\"item\":1}}"))),
        ] {
            assert!(error.unwrap_err().0.len() <= 123);
        }
    }
}

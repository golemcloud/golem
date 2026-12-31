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

//! The WebSocket message: a text or a binary message, as an item of a stream on
//! a `webSocket` route.
//!
//! When the stream is the only item stream in its direction, an item of this
//! type is one WebSocket message of the same kind, and an item of any other type
//! is one text message that holds the item's JSON form. With several item
//! streams in a direction, every item is a text message with the envelope
//! `{"stream": <name>, "item": <JSON form>}`.

use crate::schema::graph::{RefResolutionError, SchemaGraph};
use crate::schema::metadata::Role;
use crate::schema::multimodal::{case, compare_shape, has_role};
use crate::schema::schema_type::{BinaryRestrictions, SchemaType};
use crate::schema::schema_value::{BinaryValuePayload, SchemaValue, VariantValuePayload};

/// The name of the [`Role::Other`] role that marks a WebSocket message type.
pub const WEBSOCKET_MESSAGE_ROLE: &str = "web-socket-message";

pub const TEXT_CASE_NAME: &str = "text";
pub const BINARY_CASE_NAME: &str = "binary";

pub const TEXT_CASE: u32 = 0;
pub const BINARY_CASE: u32 = 1;

/// The WebSocket message, marked with [`WEBSOCKET_MESSAGE_ROLE`]:
///
/// ```text
/// variant { text(string), binary(binary) }
/// ```
pub fn websocket_message_schema_type() -> SchemaType {
    let mut ty = SchemaType::variant(vec![
        case(TEXT_CASE_NAME, SchemaType::string()),
        case(BINARY_CASE_NAME, SchemaType::binary(Default::default())),
    ]);
    ty.metadata_mut().role = Some(websocket_message_role());
    ty
}

fn websocket_message_role() -> Role {
    Role::Other(WEBSOCKET_MESSAGE_ROLE.to_string())
}

/// Whether `ty` (resolved against `graph`) is the WebSocket message: it carries
/// the role, has the shape of [`websocket_message_schema_type`], and does not
/// restrict its binary payload.
pub fn is_websocket_message_schema_type(
    graph: &SchemaGraph,
    ty: &SchemaType,
) -> Result<bool, RefResolutionError> {
    if !has_role(graph, ty, &websocket_message_role())?
        || compare_shape(graph, &websocket_message_schema_type(), ty, &mut Vec::new()).is_err()
    {
        return Ok(false);
    }
    let SchemaType::Variant { cases, .. } = graph.resolve_ref(ty)? else {
        return Ok(false);
    };
    let Some(payload) = &cases[BINARY_CASE as usize].payload else {
        return Ok(false);
    };
    Ok(matches!(
        graph.resolve_ref(payload)?,
        SchemaType::Binary { restrictions, .. } if *restrictions == BinaryRestrictions::default()
    ))
}

pub fn text_message_value(text: String) -> SchemaValue {
    message_value(TEXT_CASE, SchemaValue::String(text))
}

pub fn binary_message_value(bytes: Vec<u8>) -> SchemaValue {
    message_value(
        BINARY_CASE,
        SchemaValue::Binary(BinaryValuePayload {
            bytes,
            mime_type: None,
        }),
    )
}

fn message_value(case: u32, payload: SchemaValue) -> SchemaValue {
    SchemaValue::Variant(VariantValuePayload {
        case,
        payload: Some(Box::new(payload)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    fn a_type_without_the_role_or_with_another_shape_is_not_a_websocket_message() {
        let graph = SchemaGraph::empty();
        let message = websocket_message_schema_type();
        assert!(is_websocket_message_schema_type(&graph, &message).unwrap());

        let mut without_role = message.clone();
        without_role.metadata_mut().role = None;
        assert!(!is_websocket_message_schema_type(&graph, &without_role).unwrap());

        let mut byte_list = SchemaType::variant(vec![
            case(TEXT_CASE_NAME, SchemaType::string()),
            case(BINARY_CASE_NAME, SchemaType::list(SchemaType::u8())),
        ]);
        byte_list.metadata_mut().role = message.metadata().role.clone();
        assert!(!is_websocket_message_schema_type(&graph, &byte_list).unwrap());

        let mut restricted = SchemaType::variant(vec![
            case(TEXT_CASE_NAME, SchemaType::string()),
            case(
                BINARY_CASE_NAME,
                SchemaType::binary(BinaryRestrictions {
                    max_bytes: Some(4),
                    ..Default::default()
                }),
            ),
        ]);
        restricted.metadata_mut().role = message.metadata().role.clone();
        assert!(!is_websocket_message_schema_type(&graph, &restricted).unwrap());
    }
}

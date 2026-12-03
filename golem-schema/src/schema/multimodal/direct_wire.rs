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

//! Direct wire codec of the standard multimodal value and the task update for
//! guest SDKs. The schemas that these impls append are the same as
//! [`super::standard_part_schema_type`] and [`super::task_update_schema_type`].

use super::{
    ARTIFACT_CASE, BINARY_INLINE_CASE, BINARY_PART_CASE, BINARY_URL_CASE, BinaryPartContent,
    DATA_PART_CASE, PROGRESS_CASE, PartAnnotations, StandardPart, TEXT_PART_CASE, TaskUpdate,
    names,
};
use crate::schema::wit::direct::{
    FromWire, IntoWire, WireError, WireReader, WireSchema, WireSchemaBuilder, WireWriter,
    empty_metadata,
};
use crate::schema::wit::wire;

fn field(name: &str, body: wire::TypeNodeIndex) -> wire::NamedFieldType {
    wire::NamedFieldType {
        name: name.to_string(),
        body,
        metadata: empty_metadata(),
    }
}

fn case(name: &str, payload: wire::TypeNodeIndex) -> wire::VariantCaseType {
    wire::VariantCaseType {
        name: name.to_string(),
        payload: Some(payload),
        metadata: empty_metadata(),
    }
}

fn optional_string(builder: &mut WireSchemaBuilder) -> wire::TypeNodeIndex {
    let string = builder.push(wire::SchemaTypeBody::StringType);
    builder.push(wire::SchemaTypeBody::OptionType(string))
}

fn part_record(
    builder: &mut WireSchemaBuilder,
    first: wire::NamedFieldType,
) -> wire::TypeNodeIndex {
    let media_type = optional_string(builder);
    let filename = optional_string(builder);
    let key = builder.push(wire::SchemaTypeBody::StringType);
    let value = builder.push(wire::SchemaTypeBody::JsonType);
    let map = builder.push(wire::SchemaTypeBody::MapType(wire::MapSpec { key, value }));
    let metadata = builder.push(wire::SchemaTypeBody::OptionType(map));
    builder.push(wire::SchemaTypeBody::RecordType(vec![
        first,
        field(names::MEDIA_TYPE_FIELD, media_type),
        field(names::FILENAME_FIELD, filename),
        field(names::METADATA_FIELD, metadata),
    ]))
}

/// Append the standard multimodal value: a list of [`StandardPart`] marked
/// with the `standard-multimodal` role.
pub fn append_standard_multimodal_schema(builder: &mut WireSchemaBuilder) -> wire::TypeNodeIndex {
    let part = StandardPart::append_schema(builder);
    let mut metadata = empty_metadata();
    metadata.role = Some(wire::Role::StandardMultimodal);
    builder.push_with_metadata(wire::SchemaTypeBody::ListType(part), metadata)
}

impl WireSchema for StandardPart {
    fn append_schema(builder: &mut WireSchemaBuilder) -> wire::TypeNodeIndex {
        let text = builder.push(wire::SchemaTypeBody::StringType);
        let text = part_record(builder, field(names::TEXT_FIELD, text));

        let inline = builder.push(wire::SchemaTypeBody::BinaryType(wire::BinaryRestrictions {
            mime_types: None,
            min_bytes: None,
            max_bytes: None,
        }));
        let url = builder.push(wire::SchemaTypeBody::UrlType(wire::UrlRestrictions {
            allowed_schemes: None,
            allowed_hosts: None,
        }));
        let content = builder.push(wire::SchemaTypeBody::VariantType(vec![
            case(names::INLINE_CASE, inline),
            case(names::URL_CASE, url),
        ]));
        let binary = part_record(builder, field(names::CONTENT_FIELD, content));

        let data = builder.push(wire::SchemaTypeBody::JsonType);
        let data = part_record(builder, field(names::DATA_FIELD, data));

        builder.push(wire::SchemaTypeBody::VariantType(vec![
            case(names::TEXT_CASE, text),
            case(names::BINARY_CASE, binary),
            case(names::DATA_CASE, data),
        ]))
    }
}

fn variant(
    writer: &mut WireWriter,
    case: u32,
    payload: wire::ValueNodeIndex,
) -> wire::ValueNodeIndex {
    writer.push(wire::SchemaValueNode::VariantValue(
        wire::VariantValuePayload {
            case,
            payload: Some(payload),
        },
    ))
}

fn json(writer: &mut WireWriter, text: &str) -> Result<wire::ValueNodeIndex, WireError> {
    crate::schema::json::parse(text).map_err(|e| WireError::InvalidJson(e.to_string()))?;
    Ok(writer.push(wire::SchemaValueNode::JsonValue(text.to_string())))
}

fn write_metadata(
    writer: &mut WireWriter,
    metadata: &Option<Vec<(String, String)>>,
) -> Result<wire::ValueNodeIndex, WireError> {
    let map = match metadata {
        None => None,
        Some(entries) => {
            let mut encoded = Vec::with_capacity(entries.len());
            for (key, value) in entries {
                encoded.push(wire::MapEntry {
                    key: writer.push(wire::SchemaValueNode::StringValue(key.clone())),
                    value: json(writer, value)?,
                });
            }
            Some(writer.push(wire::SchemaValueNode::MapValue(encoded)))
        }
    };
    Ok(writer.push(wire::SchemaValueNode::OptionValue(map)))
}

fn read_metadata(
    reader: &mut WireReader,
    index: wire::ValueNodeIndex,
) -> Result<Option<Vec<(String, String)>>, WireError> {
    let wire::SchemaValueNode::OptionValue(map) = reader.take(index)? else {
        return Err(WireError::Shape("part metadata option"));
    };
    let Some(map) = map else {
        return Ok(None);
    };
    let wire::SchemaValueNode::MapValue(entries) = reader.take(map)? else {
        return Err(WireError::Shape("part metadata map"));
    };
    entries
        .into_iter()
        .map(|entry| {
            let key = String::read_wire(reader, entry.key)?;
            let wire::SchemaValueNode::JsonValue(value) = reader.take(entry.value)? else {
                return Err(WireError::Shape("part metadata json"));
            };
            Ok((key, value))
        })
        .collect::<Result<_, _>>()
        .map(Some)
}

impl IntoWire for StandardPart {
    const NEEDS_PREPARATION: bool = false;

    fn write_wire(&self, writer: &mut WireWriter) -> Result<wire::ValueNodeIndex, WireError> {
        let (case, first) = match self {
            StandardPart::Text { text, .. } => (
                TEXT_PART_CASE,
                writer.push(wire::SchemaValueNode::StringValue(text.clone())),
            ),
            StandardPart::Binary { content, .. } => {
                let (content_case, node) = match content {
                    BinaryPartContent::Inline(bytes) => (
                        BINARY_INLINE_CASE,
                        wire::SchemaValueNode::BinaryValue(wire::BinaryValuePayload {
                            bytes: bytes.clone(),
                            mime_type: None,
                        }),
                    ),
                    BinaryPartContent::Url(url) => (
                        BINARY_URL_CASE,
                        wire::SchemaValueNode::UrlValue(url.clone()),
                    ),
                };
                let payload = writer.push(node);
                (BINARY_PART_CASE, variant(writer, content_case, payload))
            }
            StandardPart::Data { data, .. } => (DATA_PART_CASE, json(writer, data)?),
        };
        let annotations = self.annotations();
        let media_type = annotations.media_type.write_wire(writer)?;
        let filename = annotations.filename.write_wire(writer)?;
        let metadata = write_metadata(writer, &annotations.metadata)?;
        let record = writer.push(wire::SchemaValueNode::RecordValue(vec![
            first, media_type, filename, metadata,
        ]));
        Ok(variant(writer, case, record))
    }
}

impl FromWire for StandardPart {
    fn read_wire(reader: &mut WireReader, index: wire::ValueNodeIndex) -> Result<Self, WireError> {
        let wire::SchemaValueNode::VariantValue(part) = reader.take(index)? else {
            return Err(WireError::Shape("standard part"));
        };
        let record = part
            .payload
            .ok_or(WireError::Shape("standard part payload"))?;
        let wire::SchemaValueNode::RecordValue(fields) = reader.take(record)? else {
            return Err(WireError::Shape("standard part record"));
        };
        let [first, media_type, filename, metadata]: [wire::ValueNodeIndex; 4] = fields
            .try_into()
            .map_err(|_| WireError::Shape("standard part record of four fields"))?;
        let annotations = PartAnnotations {
            media_type: Option::<String>::read_wire(reader, media_type)?,
            filename: Option::<String>::read_wire(reader, filename)?,
            metadata: read_metadata(reader, metadata)?,
        };
        match part.case {
            TEXT_PART_CASE => Ok(StandardPart::Text {
                text: String::read_wire(reader, first)?,
                annotations,
            }),
            BINARY_PART_CASE => {
                let wire::SchemaValueNode::VariantValue(content) = reader.take(first)? else {
                    return Err(WireError::Shape("binary part content"));
                };
                let payload = content
                    .payload
                    .ok_or(WireError::Shape("binary part content payload"))?;
                let content = match (content.case, reader.take(payload)?) {
                    (BINARY_INLINE_CASE, wire::SchemaValueNode::BinaryValue(binary)) => {
                        BinaryPartContent::Inline(binary.bytes)
                    }
                    (BINARY_URL_CASE, wire::SchemaValueNode::UrlValue(url)) => {
                        BinaryPartContent::Url(url)
                    }
                    _ => return Err(WireError::Shape("binary part content")),
                };
                Ok(StandardPart::Binary {
                    content,
                    annotations,
                })
            }
            DATA_PART_CASE => {
                let wire::SchemaValueNode::JsonValue(data) = reader.take(first)? else {
                    return Err(WireError::Shape("data part json"));
                };
                Ok(StandardPart::Data { data, annotations })
            }
            _ => Err(WireError::Shape("standard part case")),
        }
    }
}

impl WireSchema for TaskUpdate {
    fn append_schema(builder: &mut WireSchemaBuilder) -> wire::TypeNodeIndex {
        let progress = append_standard_multimodal_schema(builder);
        let id = builder.push(wire::SchemaTypeBody::StringType);
        let parts = append_standard_multimodal_schema(builder);
        let append = builder.push(wire::SchemaTypeBody::BoolType);
        let last = builder.push(wire::SchemaTypeBody::BoolType);
        let artifact = builder.push(wire::SchemaTypeBody::RecordType(vec![
            field(names::ID_FIELD, id),
            field(names::PARTS_FIELD, parts),
            field(names::APPEND_FIELD, append),
            field(names::LAST_FIELD, last),
        ]));
        let mut metadata = empty_metadata();
        metadata.role = Some(wire::Role::TaskUpdate);
        builder.push_with_metadata(
            wire::SchemaTypeBody::VariantType(vec![
                case(names::PROGRESS_CASE, progress),
                case(names::ARTIFACT_CASE, artifact),
            ]),
            metadata,
        )
    }
}

impl IntoWire for TaskUpdate {
    const NEEDS_PREPARATION: bool = false;

    fn write_wire(&self, writer: &mut WireWriter) -> Result<wire::ValueNodeIndex, WireError> {
        match self {
            TaskUpdate::Progress(parts) => {
                let parts = parts.write_wire(writer)?;
                Ok(variant(writer, PROGRESS_CASE, parts))
            }
            TaskUpdate::Artifact {
                id,
                parts,
                append,
                last,
            } => {
                let id = writer.push(wire::SchemaValueNode::StringValue(id.clone()));
                let parts = parts.write_wire(writer)?;
                let append = writer.push(wire::SchemaValueNode::BoolValue(*append));
                let last = writer.push(wire::SchemaValueNode::BoolValue(*last));
                let record = writer.push(wire::SchemaValueNode::RecordValue(vec![
                    id, parts, append, last,
                ]));
                Ok(variant(writer, ARTIFACT_CASE, record))
            }
        }
    }
}

impl FromWire for TaskUpdate {
    fn read_wire(reader: &mut WireReader, index: wire::ValueNodeIndex) -> Result<Self, WireError> {
        let wire::SchemaValueNode::VariantValue(update) = reader.take(index)? else {
            return Err(WireError::Shape("task update"));
        };
        let payload = update
            .payload
            .ok_or(WireError::Shape("task update payload"))?;
        match update.case {
            PROGRESS_CASE => Ok(TaskUpdate::Progress(Vec::read_wire(reader, payload)?)),
            ARTIFACT_CASE => {
                let wire::SchemaValueNode::RecordValue(fields) = reader.take(payload)? else {
                    return Err(WireError::Shape("task artifact record"));
                };
                let [id, parts, append, last]: [wire::ValueNodeIndex; 4] = fields
                    .try_into()
                    .map_err(|_| WireError::Shape("task artifact record of four fields"))?;
                Ok(TaskUpdate::Artifact {
                    id: String::read_wire(reader, id)?,
                    parts: Vec::read_wire(reader, parts)?,
                    append: bool::read_wire(reader, append)?,
                    last: bool::read_wire(reader, last)?,
                })
            }
            _ => Err(WireError::Shape("task update case")),
        }
    }
}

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

//! The A2A parts of a handler's values (4.3 Rule 11).
//!
//! A standard multimodal value maps part by part. A custom multimodal value maps one part per
//! element, in order: unstructured text becomes a text part when inline and a file part with a
//! `text/*` media type when it is a URL, unstructured binary becomes a file part, and any other
//! case becomes a `data` part `{ "<case-name>": <canonical JSON> }`. Part URLs are passed on as
//! they are; nothing here fetches them.

use golem_common::schema::graph::SchemaGraph;
use golem_common::schema::multimodal::{
    BinaryPartContent, PartAnnotations, StandardPart, is_standard_multimodal_schema_type,
    multimodal_variant_cases, standard_multimodal_from_value,
};
use golem_common::schema::schema_type::{BinaryRestrictions, SchemaType};
use golem_common::schema::schema_value::{BinaryValuePayload, SchemaValue, VariantValuePayload};
use golem_common::schema::unstructured::{
    UnstructuredKind, UnstructuredOutput, binary_body_restrictions, decode_unstructured_output,
    unstructured_kind,
};
use golem_schema::schema::render::json_value::to_json_value_redacted;
use serde_json::{Value, json};

/// The media type of a `data` part.
const JSON_MEDIA_TYPE: &str = "application/json";

/// The media type of a text part given by URL, whose content type is unknown.
const TEXT_MEDIA_TYPE: &str = "text/plain";

/// The parts of `value`, a multimodal value of type `ty` in `graph`, or `None` when `ty` is not
/// a multimodal type.
pub fn multimodal_parts(
    graph: &SchemaGraph,
    ty: &SchemaType,
    value: &SchemaValue,
) -> Result<Option<Vec<StandardPart>>, String> {
    if is_standard_multimodal_schema_type(graph, ty).map_err(|error| error.to_string())? {
        return standard_multimodal_from_value(value).map(Some);
    }
    let Some(cases) = multimodal_variant_cases(graph, ty).map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    let SchemaValue::List { elements } = value else {
        return Err("a multimodal value is not a list".to_string());
    };
    elements
        .iter()
        .map(|element| {
            let SchemaValue::Variant(VariantValuePayload { case, payload }) = element else {
                return Err("a multimodal element is not a variant".to_string());
            };
            let case = cases
                .get(*case as usize)
                .ok_or_else(|| format!("multimodal case {case} is out of range"))?;
            match (&case.payload, payload) {
                (Some(case_type), Some(payload)) => {
                    case_part(graph, &case.name, case_type, payload)
                }
                (None, None) => Ok(case_only_part(&case.name)),
                _ => Err(format!(
                    "multimodal case {} does not match its type",
                    case.name
                )),
            }
        })
        .collect::<Result<_, _>>()
        .map(Some)
}

/// The parts of `value` of type `ty` as a status message: its parts when it is multimodal,
/// otherwise one `data` part with its canonical JSON under `case`, or bare when it has no case.
pub fn message_parts(
    graph: &SchemaGraph,
    case: Option<&str>,
    ty: &SchemaType,
    value: &SchemaValue,
) -> Result<Vec<StandardPart>, String> {
    if let Some(parts) = multimodal_parts(graph, ty, value)? {
        return Ok(parts);
    }
    let json = canonical_json(graph, ty, value)?;
    Ok(vec![data_part(match case {
        Some(case) => json!({ case: json }),
        None => json,
    })])
}

/// A `data` part of `{ "<case>": null }`, for a case without a payload.
pub fn case_only_part(case: &str) -> StandardPart {
    data_part(json!({ case: Value::Null }))
}

fn case_part(
    graph: &SchemaGraph,
    case_name: &str,
    ty: &SchemaType,
    value: &SchemaValue,
) -> Result<StandardPart, String> {
    let Some(output) =
        decode_unstructured_output(graph, ty, value).map_err(|error| error.to_string())?
    else {
        let json = canonical_json(graph, ty, value)?;
        return Ok(data_part(json!({ case_name: json })));
    };
    Ok(match output {
        // Only the canonical wrapper has a `url` case, so its kind is known.
        UnstructuredOutput::Url(url) => StandardPart::Binary {
            content: BinaryPartContent::Url(url.to_string()),
            annotations: PartAnnotations {
                media_type: match unstructured_kind(graph, ty).map_err(|error| error.to_string())? {
                    Some(UnstructuredKind::Text(_)) => Some(TEXT_MEDIA_TYPE.to_string()),
                    Some(UnstructuredKind::Binary(restrictions)) => only_media_type(restrictions),
                    None => None,
                },
                ..Default::default()
            },
        },
        // A2A text parts have no language, so the text's language code is dropped.
        UnstructuredOutput::Inline(SchemaValue::Text(text)) => StandardPart::Text {
            text: text.text.clone(),
            annotations: PartAnnotations::default(),
        },
        UnstructuredOutput::Inline(SchemaValue::Binary(BinaryValuePayload {
            bytes,
            mime_type,
        })) => StandardPart::Binary {
            content: BinaryPartContent::Inline(bytes.clone()),
            annotations: PartAnnotations {
                media_type: match mime_type {
                    Some(mime_type) => Some(mime_type.clone()),
                    None => only_media_type(
                        binary_body_restrictions(graph, ty).map_err(|error| error.to_string())?,
                    ),
                },
                ..Default::default()
            },
        },
        UnstructuredOutput::Inline(_) => {
            return Err("an unstructured value is neither text nor binary".to_string());
        }
    })
}

/// The media type of a binary value when its restrictions allow exactly one.
fn only_media_type(restrictions: &BinaryRestrictions) -> Option<String> {
    match restrictions.mime_types.as_deref() {
        Some([only]) => Some(only.clone()),
        _ => None,
    }
}

fn canonical_json(
    graph: &SchemaGraph,
    ty: &SchemaType,
    value: &SchemaValue,
) -> Result<Value, String> {
    to_json_value_redacted(graph, ty, value).map_err(|error| error.to_string())
}

fn data_part(data: Value) -> StandardPart {
    StandardPart::Data {
        data: data.to_string(),
        annotations: PartAnnotations {
            media_type: Some(JSON_MEDIA_TYPE.to_string()),
            ..Default::default()
        },
    }
}

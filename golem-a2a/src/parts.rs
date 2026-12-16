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

//! Mapping between A2A message parts and the parts of Golem's standard
//! multimodal value. Every A2A part kind and field maps to exactly one standard
//! part, so a part round-trips without loss. URLs are carried, never fetched.

use a2a::{Part, PartContent};
use golem_schema::schema::multimodal::{BinaryPartContent, PartAnnotations, StandardPart};
use serde_json::Value;

/// A standard part that holds JSON text that does not parse.
#[derive(Debug, thiserror::Error)]
#[error("invalid JSON in the {field} of a standard part: {source}")]
pub struct InvalidPartJson {
    pub field: &'static str,
    #[source]
    pub source: serde_json::Error,
}

/// The standard part of an A2A part. Metadata entries are ordered by key.
pub fn standard_part_from_a2a(part: &Part) -> StandardPart {
    let annotations = PartAnnotations {
        media_type: part.media_type.clone(),
        filename: part.filename.clone(),
        metadata: part.metadata.as_ref().map(|metadata| {
            let mut entries: Vec<(String, String)> = metadata
                .iter()
                .map(|(key, value)| (key.clone(), value.to_string()))
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            entries
        }),
    };
    match &part.content {
        PartContent::Text(text) => StandardPart::Text {
            text: text.clone(),
            annotations,
        },
        PartContent::Raw(bytes) => StandardPart::Binary {
            content: BinaryPartContent::Inline(bytes.clone()),
            annotations,
        },
        PartContent::Url(url) => StandardPart::Binary {
            content: BinaryPartContent::Url(url.clone()),
            annotations,
        },
        PartContent::Data(data) => StandardPart::Data {
            data: data.to_string(),
            annotations,
        },
    }
}

/// The A2A part of a standard part.
pub fn a2a_part_from_standard(part: &StandardPart) -> Result<Part, InvalidPartJson> {
    let parse = |field, text: &str| {
        serde_json::from_str::<Value>(text).map_err(|source| InvalidPartJson { field, source })
    };
    let content = match part {
        StandardPart::Text { text, .. } => PartContent::Text(text.clone()),
        StandardPart::Binary {
            content: BinaryPartContent::Inline(bytes),
            ..
        } => PartContent::Raw(bytes.clone()),
        StandardPart::Binary {
            content: BinaryPartContent::Url(url),
            ..
        } => PartContent::Url(url.clone()),
        StandardPart::Data { data, .. } => PartContent::Data(parse("data", data)?),
    };
    let annotations = part.annotations();
    Ok(Part {
        content,
        filename: annotations.filename.clone(),
        media_type: annotations.media_type.clone(),
        metadata: annotations
            .metadata
            .as_ref()
            .map(|entries| {
                entries
                    .iter()
                    .map(|(key, value)| Ok((key.clone(), parse("metadata", value)?)))
                    .collect::<Result<_, _>>()
            })
            .transpose()?,
    })
}

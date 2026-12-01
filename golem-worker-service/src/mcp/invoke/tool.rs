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

use crate::mcp::agent_mcp_tool::AgentMcpTool;
use crate::mcp::invoke::agent_method_input::get_agent_method_input;
use crate::mcp::invoke::build_constructor_parameters;
use crate::mcp::invoke::constructor_param_extraction::extract_constructor_input_values;
use crate::mcp::schema::field_name_mapping;
use crate::service::worker::{AgentBinding, WorkerService};
use base64::Engine;
use golem_common::model::IdempotencyKey;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::caller::Caller;
use golem_common::schema::FALLBACK_OUTPUT_FIELD_NAME;
use golem_common::schema::agent::OutputSchema;
use golem_common::schema::graph::SchemaGraph;
use golem_common::schema::multimodal::{
    BinaryPartContent, StandardPart, is_standard_multimodal_schema_type, multimodal_variant_cases,
    standard_multimodal_from_value,
};
use golem_common::schema::schema_type::SchemaType;
use golem_common::schema::schema_value::{
    BinaryValuePayload, SchemaValue, TextValuePayload, VariantValuePayload,
};
use golem_common::schema::unstructured::{UnstructuredOutput, decode_unstructured_output};
use golem_schema::schema::render::json_value::to_json_value_redacted;
use golem_service_base::model::auth::surface::Surface;
use rmcp::ErrorData;
use rmcp::model::{
    CallToolResult, ContentBlock, EmbeddedResource, JsonObject, Resource, ResourceContents,
};
use serde_json::json;
use std::sync::Arc;

/// Invokes the tool's agent method. Without an idempotency key the invocation gets a fresh one.
pub async fn invoke_tool(
    args_map: JsonObject,
    mcp_tool: &AgentMcpTool,
    worker_service: &Arc<WorkerService>,
    idempotency_key: Option<IdempotencyKey>,
) -> Result<CallToolResult, ErrorData> {
    // The advertised tool schema disambiguates constructor/method parameter
    // names that collide (see `combined_input_schema`). Recompute the same
    // mapping here and translate the advertised argument names back to the
    // original constructor/method field names each extractor expects.
    let field_names = field_name_mapping(&mcp_tool.constructor, &mcp_tool.method);
    let constructor_args = field_names.rewrite_constructor_args(&args_map);
    let method_args = field_names.rewrite_method_args(&args_map);

    let constructor_values = extract_constructor_input_values(
        &constructor_args,
        &mcp_tool.schema_graph,
        &mcp_tool.constructor.input_schema,
    )
    .map_err(|e| {
        tracing::error!("Failed to extract constructor parameters: {}", e);
        ErrorData::invalid_params(
            format!("Failed to extract constructor parameters: {}", e),
            None,
        )
    })?;

    let parameters = build_constructor_parameters(
        &mcp_tool.schema_graph,
        &mcp_tool.constructor.input_schema,
        constructor_values,
    );

    let constructor = ParsedAgentKey::try_new(mcp_tool.agent_type_name.clone(), parameters)
        .map_err(|e| {
            tracing::error!("Failed to parse agent id: {}", e);
            ErrorData::invalid_params(format!("Failed to parse agent id: {}", e), None)
        })?;

    let method_parameters = get_agent_method_input(
        &method_args,
        &mcp_tool.schema_graph,
        &mcp_tool.method.input_schema,
    )
    .map_err(|e| {
        tracing::error!("Failed to extract method parameters: {}", e);
        ErrorData::invalid_params(format!("Failed to extract method parameters: {}", e), None)
    })?;

    let proto_method_parameters: golem_schema::proto::golem::schema::SchemaValue =
        method_parameters.try_into().map_err(|error| {
            ErrorData::internal_error(format!("Failed to encode method parameters: {error}"), None)
        })?;

    let caller = Caller::anonymous();
    let proto_caller: golem_api_grpc::proto::golem::component::Caller = caller.into();

    let auth_ctx = golem_service_base::model::auth::AuthCtx::System;
    let request_key =
        golem_common::model::InvocationRequestKey::external(None, idempotency_key.as_ref());

    let agent_output = async {
        let (target, component, freshness_disposition) = worker_service
            .bound_invocation_target(
                mcp_tool.component_id,
                &mcp_tool.agent_type_name,
                Some(&constructor),
                AgentBinding::Constructor,
                &request_key,
                &mcp_tool.method.name,
                &auth_ctx,
                Surface::Mcp,
            )
            .await?;
        worker_service
            .dispatch_agent_invocation(
                &component,
                &target,
                Some(mcp_tool.method.name.clone()),
                Some(golem_common::model::agent::AgentMethodInput::Native(
                    golem_common::model::agent::NativeMethodInput::capture(
                        proto_method_parameters,
                        Vec::new(),
                    )
                    .map_err(crate::service::worker::WorkerServiceError::TypeChecker)?
                    .0,
                )),
                golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
                None,
                request_key,
                None,
                None,
                freshness_disposition,
                Vec::new(),
                component.environment_id,
                component.account_id,
                auth_ctx,
                proto_caller,
                None,
                None,
                None,
                false,
            )
            .await
    }
    .await
    .map_err(|e| {
        tracing::error!("Failed to invoke worker: {:?}", e);
        ErrorData::internal_error(format!("Failed to invoke worker: {:?}", e), None)
    })?;

    let agent_result = match agent_output.result {
        golem_common::model::AgentInvocationResult::AgentMethod { output } => Some(output),
        _ => None,
    };

    match agent_result {
        Some(schema_value) => map_agent_response_to_tool_result(
            &mcp_tool.schema_graph,
            &mcp_tool.method.output_schema,
            schema_value,
        ),
        None => Ok(CallToolResult::success(vec![])),
    }
}

/// Map an agent method's [`SchemaValue`] response into an MCP tool result,
/// typed by the method's [`OutputSchema`] (resolved against `graph`).
///
/// According to the MCP specification, a tool's advertised output schema must be
/// a JSON object, so structured (component-model) single outputs are wrapped
/// under the synthetic [`FALLBACK_OUTPUT_FIELD_NAME`] key (kept in sync with the
/// schema exporter) and returned as `structured_content`. Unstructured
/// (text/binary) and multimodal outputs have no advertised output schema (see
/// `mcp_tool_schema`); they are returned as the MCP `content` array with
/// `structured_content: None`.
pub fn map_agent_response_to_tool_result(
    graph: &SchemaGraph,
    output: &OutputSchema,
    agent_response: SchemaValue,
) -> Result<CallToolResult, ErrorData> {
    let Some(ty) = output.schema() else {
        // Unit output carries no value.
        return Ok(CallToolResult::success(vec![]));
    };

    if is_standard_multimodal_schema_type(graph, ty).map_err(internal_error)? {
        let parts = standard_multimodal_from_value(&agent_response).map_err(internal_error)?;
        return Ok(CallToolResult::success(
            parts
                .into_iter()
                .map(standard_part_to_tool_content)
                .collect(),
        ));
    }

    // Multimodal output: `list<variant<… Role::Multimodal>>`.
    if let Some(cases) = multimodal_variant_cases(graph, ty).map_err(internal_error)? {
        let elements = match agent_response {
            SchemaValue::List { elements } => elements,
            _ => {
                return Err(ErrorData::internal_error(
                    "Expected a multimodal list response".to_string(),
                    None,
                ));
            }
        };

        let mut contents: Vec<ContentBlock> = vec![];
        for element in elements {
            let SchemaValue::Variant(VariantValuePayload { case, payload }) = element else {
                return Err(ErrorData::internal_error(
                    "Expected a multimodal variant element".to_string(),
                    None,
                ));
            };
            let case_schema = cases
                .get(case as usize)
                .and_then(|c| c.payload.as_ref())
                .ok_or_else(|| {
                    ErrorData::internal_error(
                        format!("Multimodal case index {case} out of range"),
                        None,
                    )
                })?;
            let payload = payload.ok_or_else(|| {
                ErrorData::internal_error("Multimodal variant has no payload".to_string(), None)
            })?;

            match schema_value_to_tool_result(graph, case_schema, &payload)? {
                ToolResult::Default(json_value) => {
                    contents.push(ContentBlock::text(json_value.to_string()));
                }
                ToolResult::Content(content) => contents.push(content),
            }
        }

        return Ok(CallToolResult::success(contents));
    }

    match schema_value_to_tool_result(graph, ty, &agent_response)? {
        ToolResult::Default(json_value) => {
            // Wrap in an object keyed by the synthetic output name to match the
            // advertised outputSchema (which must be type: object per MCP spec).
            Ok(CallToolResult::structured(
                json!({ FALLBACK_OUTPUT_FIELD_NAME: json_value }),
            ))
        }
        ToolResult::Content(content) => Ok(CallToolResult::success(vec![content])),
    }
}

// https://modelcontextprotocol.io/specification/2025-11-25/server/tools#tool-result
// Unstructured types are part of content-array, but note that it's better of sending `none` outputSchema
// when the types are unstructured.

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum ToolResult {
    Default(serde_json::Value),
    Content(ContentBlock),
}

fn internal_error(error: impl std::fmt::Display) -> ErrorData {
    ErrorData::internal_error(error.to_string(), None)
}

/// Convert a single agent response value, typed by `ty` (resolved against
/// `graph`), into the JSON format expected by MCP clients.
///
/// Raw `Text` / `Binary` values map onto MCP content blocks — a text / image /
/// audio / embedded-resource block — whether they arrive bare or as the
/// `inline` case of a canonical unstructured `variant { inline, url }` wrapper.
/// The wrapper's `url` case becomes a `resource_link` referencing the external
/// content. Every other (component-model) value renders through the shared
/// schema-layer JSON codec. Any changes here must be carefully tested against
/// real MCP clients.
fn schema_value_to_tool_result(
    graph: &SchemaGraph,
    ty: &SchemaType,
    value: &SchemaValue,
) -> Result<ToolResult, ErrorData> {
    // An unstructured text/binary output — either the canonical
    // `variant { inline, url }` wrapper or a bare `Text` / `Binary` rich scalar.
    // `inline` / raw values map onto content blocks; the wrapper's `url` case
    // becomes a `resource_link`. The classifier also validates the value matches
    // the output kind; every other value renders through the JSON codec.
    if let Some(output) = decode_unstructured_output(graph, ty, value).map_err(internal_error)? {
        return match output {
            UnstructuredOutput::Url(url) => Ok(ToolResult::Content(ContentBlock::resource_link(
                Resource::new(url, url),
            ))),
            UnstructuredOutput::Inline(inline) => value_to_tool_content(inline).ok_or_else(|| {
                internal_error("unstructured `inline` value must be a text or binary value")
            }),
        };
    }

    // Bare rich `Url` / `Path` scalars map onto MCP resource references: a URL
    // becomes a `resource_link` to the external resource, an absolute
    // filesystem path becomes a `resource_link` to its `file://` URI. The arms
    // are gated on the resolved schema type as well as the value so a value
    // that does not match its declared type still surfaces the normal
    // JSON renderer mismatch error. (The unstructured `variant { inline, url }`
    // wrapper is handled above; this covers values typed directly as
    // `Url` / `Path`.)
    match (graph.resolve_ref(ty).map_err(internal_error)?, value) {
        (SchemaType::Url { .. }, SchemaValue::Url { url }) => {
            return Ok(ToolResult::Content(ContentBlock::resource_link(
                Resource::new(url.clone(), url.clone()),
            )));
        }
        (SchemaType::Path { .. }, SchemaValue::Path { path }) => {
            // `from_file_path` percent-encodes the path and rejects non-absolute
            // paths; a relative path has no well-defined `file://` URI, so it
            // falls through to the structured JSON string rendering below.
            if let Ok(file_url) = url::Url::from_file_path(path) {
                return Ok(ToolResult::Content(ContentBlock::resource_link(
                    Resource::new(file_url.to_string(), path.clone()),
                )));
            }
        }
        _ => {}
    }

    to_json_value_redacted(graph, ty, value)
        .map_err(|e| internal_error(format!("Failed to serialize component model response: {e}")))
        .map(ToolResult::Default)
}

/// Render a raw `Text` / `Binary` value into an MCP content block (text, image,
/// audio, or embedded resource). Returns `None` for any other value.
fn value_to_tool_content(value: &SchemaValue) -> Option<ToolResult> {
    match value {
        SchemaValue::Text(TextValuePayload { text, .. }) => {
            Some(ToolResult::Content(ContentBlock::text(text.clone())))
        }
        SchemaValue::Binary(BinaryValuePayload { bytes, mime_type }) => Some(ToolResult::Content(
            binary_to_tool_content(bytes, mime_type.as_deref().unwrap_or("")),
        )),
        _ => None,
    }
}

/// Render a standard part into an MCP content block: text as text, inline
/// image and audio bytes as image and audio content, other inline bytes as a
/// blob, a URL as a resource link, and data as its JSON text.
fn standard_part_to_tool_content(part: StandardPart) -> ContentBlock {
    match part {
        StandardPart::Text { text, .. } => ContentBlock::text(text),
        StandardPart::Binary {
            content: BinaryPartContent::Inline(bytes),
            annotations,
        } => {
            let blob = base64::engine::general_purpose::STANDARD.encode(&bytes);
            match annotations.media_type {
                Some(media_type) if media_type.starts_with("image/") => {
                    ContentBlock::image(blob, media_type)
                }
                Some(media_type) if media_type.starts_with("audio/") => {
                    ContentBlock::audio(blob, media_type)
                }
                media_type => ContentBlock::Resource(EmbeddedResource::new(
                    ResourceContents::BlobResourceContents {
                        uri: "data:".to_string(),
                        mime_type: media_type,
                        blob,
                        meta: None,
                    },
                )),
            }
        }
        StandardPart::Binary {
            content: BinaryPartContent::Url(url),
            annotations,
        } => {
            let mut resource = Resource::new(url.clone(), annotations.filename.unwrap_or(url));
            resource.mime_type = annotations.media_type;
            ContentBlock::resource_link(resource)
        }
        StandardPart::Data { data, .. } => ContentBlock::text(data),
    }
}

fn binary_to_tool_content(data: &[u8], mime_type: &str) -> ContentBlock {
    match mime_type {
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" => {
            let b64 = base64::engine::general_purpose::STANDARD.encode(data);
            ContentBlock::image(b64, mime_type.to_string())
        }

        "audio/mpeg" | "audio/wav" | "audio/ogg" => {
            let b64 = base64::engine::general_purpose::STANDARD.encode(data);
            ContentBlock::audio(b64, mime_type.to_string())
        }

        "text/plain" | "text/csv" | "application/pdf" => {
            let data_str = String::from_utf8_lossy(data).to_string();
            ContentBlock::Resource(EmbeddedResource::new(
                ResourceContents::TextResourceContents {
                    uri: "data:".to_string(),
                    mime_type: Some(mime_type.to_string()),
                    text: data_str,
                    meta: None,
                },
            ))
        }

        _ => ContentBlock::Resource(EmbeddedResource::new(
            ResourceContents::BlobResourceContents {
                uri: "data:".to_string(),
                mime_type: Some(mime_type.to_string()),
                blob: base64::engine::general_purpose::STANDARD.encode(data),
                meta: None,
            },
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::agent_mcp_tool::AgentMcpTool;
    use crate::mcp::invoke::test_support::InvocationHarness;
    use golem_common::base_model::agent::{AgentMode, AgentTypeName};
    use golem_common::model::AgentInvocationOutput;
    use golem_common::schema::agent::{
        AgentConstructorSchema, AgentMethodSchema, NamedField, OutputSchema,
    };
    use golem_common::schema::graph::SchemaGraph;
    use golem_common::schema::metadata::Role;
    use golem_common::schema::schema_type::{
        BinaryRestrictions, SchemaType, TextRestrictions, VariantCaseType,
    };
    use golem_common::schema::unstructured::{
        unstructured_binary_schema_type, unstructured_inline_value, unstructured_text_schema_type,
        unstructured_url_value,
    };
    use golem_common::schema::{BinaryValuePayload, InputSchema, TextValuePayload};
    use rmcp::model::Tool;
    use serde_json::json;
    use std::sync::Arc;
    use test_r::test;

    fn graph() -> SchemaGraph {
        SchemaGraph::empty()
    }

    fn str_output() -> OutputSchema {
        OutputSchema::Single(Box::new(SchemaType::string()))
    }

    fn multimodal_output(cases: Vec<(&str, SchemaType)>) -> OutputSchema {
        let variant_cases = cases
            .into_iter()
            .map(|(name, ty)| VariantCaseType {
                name: name.to_string(),
                payload: Some(ty),
                metadata: Default::default(),
            })
            .collect();
        let mut list = SchemaType::list(SchemaType::variant(variant_cases));
        list.metadata_mut().role = Some(Role::Multimodal);
        OutputSchema::Single(Box::new(list))
    }

    #[test]
    fn tuple_single_component_model_to_structured_json() {
        let response = SchemaValue::String("hello".to_string());
        let result = map_agent_response_to_tool_result(&graph(), &str_output(), response).unwrap();
        assert_eq!(result.structured_content, Some(json!({"value": "hello"})));
        assert_eq!(result.is_error, Some(false));
    }

    #[test]
    fn tuple_empty_returns_success() {
        let response = SchemaValue::Tuple { elements: vec![] };
        let result =
            map_agent_response_to_tool_result(&graph(), &OutputSchema::Unit, response).unwrap();
        assert!(result.content.is_empty());
        assert_eq!(result.is_error, Some(false));
    }

    #[test]
    fn unstructured_text_output_to_text_content() {
        let output = OutputSchema::Single(Box::new(unstructured_text_schema_type(
            TextRestrictions::default(),
        )));
        let response = unstructured_inline_value(SchemaValue::Text(TextValuePayload {
            text: "weather is sunny".to_string(),
            language: Some("en".to_string()),
        }));
        let result = map_agent_response_to_tool_result(&graph(), &output, response).unwrap();

        let content = &result.content[0];
        assert_eq!(content, &ContentBlock::text("weather is sunny"));
    }

    #[test]
    fn unstructured_binary_output_to_base64_content() {
        let output = OutputSchema::Single(Box::new(unstructured_binary_schema_type(
            BinaryRestrictions::default(),
        )));
        let response = unstructured_inline_value(SchemaValue::Binary(BinaryValuePayload {
            bytes: vec![1, 2, 3],
            mime_type: Some("image/png".to_string()),
        }));
        let result = map_agent_response_to_tool_result(&graph(), &output, response).unwrap();

        let content = &result.content[0];
        assert_eq!(
            content,
            &ContentBlock::image("AQID", "image/png".to_string())
        );
    }

    #[test]
    fn text_output_with_binary_value_is_rejected() {
        // Schema-driven output mapping: a text output paired with a binary value
        // is a type mismatch and must error rather than render an image block.
        let output = OutputSchema::Single(Box::new(SchemaType::text(TextRestrictions::default())));
        let response = SchemaValue::Binary(BinaryValuePayload {
            bytes: vec![1, 2, 3],
            mime_type: Some("image/png".to_string()),
        });
        let result = map_agent_response_to_tool_result(&graph(), &output, response);
        assert!(result.is_err());
    }

    #[test]
    fn text_wrapper_schema_accepts_raw_text_value() {
        // DE: a wrapper-typed output schema must also accept a raw `Text` value.
        let output = OutputSchema::Single(Box::new(unstructured_text_schema_type(
            TextRestrictions::default(),
        )));
        let response = SchemaValue::Text(TextValuePayload {
            text: "weather is sunny".to_string(),
            language: Some("en".to_string()),
        });
        let result = map_agent_response_to_tool_result(&graph(), &output, response).unwrap();

        let content = &result.content[0];
        assert_eq!(content, &ContentBlock::text("weather is sunny"));
    }

    #[test]
    fn text_wrapper_schema_with_raw_binary_value_is_rejected() {
        let output = OutputSchema::Single(Box::new(unstructured_text_schema_type(
            TextRestrictions::default(),
        )));
        let response = SchemaValue::Binary(BinaryValuePayload {
            bytes: vec![1, 2, 3],
            mime_type: Some("image/png".to_string()),
        });
        let result = map_agent_response_to_tool_result(&graph(), &output, response);
        assert!(result.is_err());
    }

    #[test]
    fn unstructured_text_url_output_to_resource_link() {
        let output = OutputSchema::Single(Box::new(unstructured_text_schema_type(
            TextRestrictions::default(),
        )));
        let response = unstructured_url_value("https://example.com/doc.txt".to_string());
        let result = map_agent_response_to_tool_result(&graph(), &output, response).unwrap();

        let content = &result.content[0];
        let resource = content
            .as_resource_link()
            .expect("expected a resource_link content block");
        assert_eq!(resource.uri, "https://example.com/doc.txt");
    }

    #[test]
    fn unstructured_binary_url_output_to_resource_link() {
        let output = OutputSchema::Single(Box::new(unstructured_binary_schema_type(
            BinaryRestrictions::default(),
        )));
        let response = unstructured_url_value("https://example.com/blob.bin".to_string());
        let result = map_agent_response_to_tool_result(&graph(), &output, response).unwrap();

        let content = &result.content[0];
        let resource = content
            .as_resource_link()
            .expect("expected a resource_link content block");
        assert_eq!(resource.uri, "https://example.com/blob.bin");
    }

    #[test]
    fn bare_url_output_to_resource_link() {
        use golem_common::schema::schema_type::UrlRestrictions;
        let output = OutputSchema::Single(Box::new(SchemaType::url(UrlRestrictions::default())));
        let response = SchemaValue::Url {
            url: "https://example.com/page".to_string(),
        };
        let result = map_agent_response_to_tool_result(&graph(), &output, response).unwrap();

        let content = &result.content[0];
        let resource = content
            .as_resource_link()
            .expect("expected a resource_link content block");
        assert_eq!(resource.uri, "https://example.com/page");
    }

    #[test]
    fn bare_path_output_to_file_resource_link() {
        use golem_common::schema::schema_type::{PathDirection, PathKind, PathSpec};
        let output = OutputSchema::Single(Box::new(SchemaType::path(PathSpec {
            direction: PathDirection::Output,
            kind: PathKind::File,
            allowed_mime_types: None,
            allowed_extensions: None,
        })));
        let response = SchemaValue::Path {
            path: "/tmp/report.txt".to_string(),
        };
        let result = map_agent_response_to_tool_result(&graph(), &output, response).unwrap();

        let content = &result.content[0];
        let resource = content
            .as_resource_link()
            .expect("expected a resource_link content block");
        assert_eq!(resource.uri, "file:///tmp/report.txt");
    }

    #[test]
    fn bare_path_with_spaces_is_percent_encoded() {
        use golem_common::schema::schema_type::{PathDirection, PathKind, PathSpec};
        let output = OutputSchema::Single(Box::new(SchemaType::path(PathSpec {
            direction: PathDirection::Output,
            kind: PathKind::File,
            allowed_mime_types: None,
            allowed_extensions: None,
        })));
        let response = SchemaValue::Path {
            path: "/tmp/a b.txt".to_string(),
        };
        let result = map_agent_response_to_tool_result(&graph(), &output, response).unwrap();

        let resource = result.content[0]
            .as_resource_link()
            .expect("expected a resource_link content block");
        assert_eq!(resource.uri, "file:///tmp/a%20b.txt");
    }

    #[test]
    fn bare_relative_path_falls_back_to_structured_string() {
        use golem_common::schema::schema_type::{PathDirection, PathKind, PathSpec};
        let output = OutputSchema::Single(Box::new(SchemaType::path(PathSpec {
            direction: PathDirection::Output,
            kind: PathKind::File,
            allowed_mime_types: None,
            allowed_extensions: None,
        })));
        let response = SchemaValue::Path {
            path: "relative.txt".to_string(),
        };
        let result = map_agent_response_to_tool_result(&graph(), &output, response).unwrap();

        // A relative path has no `file://` URI, so it renders as structured JSON.
        assert!(result.content.is_empty() || result.content[0].as_resource_link().is_none());
        assert_eq!(
            result.structured_content,
            Some(json!({"value": "relative.txt"}))
        );
    }

    #[test]
    fn raw_text_value_to_text_content() {
        let output = OutputSchema::Single(Box::new(SchemaType::text(TextRestrictions::default())));
        let response = SchemaValue::Text(TextValuePayload {
            text: "weather is sunny".to_string(),
            language: Some("en".to_string()),
        });
        let result = map_agent_response_to_tool_result(&graph(), &output, response).unwrap();

        let content = &result.content[0];
        assert_eq!(content, &ContentBlock::text("weather is sunny"));
    }

    #[test]
    fn raw_binary_value_to_base64_content() {
        let output =
            OutputSchema::Single(Box::new(SchemaType::binary(BinaryRestrictions::default())));
        let response = SchemaValue::Binary(BinaryValuePayload {
            bytes: vec![1, 2, 3],
            mime_type: Some("image/png".to_string()),
        });
        let result = map_agent_response_to_tool_result(&graph(), &output, response).unwrap();

        let content = &result.content[0];
        assert_eq!(
            content,
            &ContentBlock::image("AQID", "image/png".to_string())
        );
    }

    #[test]
    fn multimodal_response_to_parts_array() {
        let output = multimodal_output(vec![
            (
                "desc",
                unstructured_text_schema_type(TextRestrictions::default()),
            ),
            (
                "photo",
                unstructured_binary_schema_type(BinaryRestrictions::default()),
            ),
        ]);
        let response = SchemaValue::List {
            elements: vec![
                SchemaValue::Variant(VariantValuePayload {
                    case: 0,
                    payload: Some(Box::new(unstructured_inline_value(SchemaValue::Text(
                        TextValuePayload {
                            text: "a photo".to_string(),
                            language: None,
                        },
                    )))),
                }),
                SchemaValue::Variant(VariantValuePayload {
                    case: 1,
                    payload: Some(Box::new(unstructured_inline_value(SchemaValue::Binary(
                        BinaryValuePayload {
                            bytes: vec![1, 2, 3],
                            mime_type: Some("image/png".to_string()),
                        },
                    )))),
                }),
            ],
        };
        let result = map_agent_response_to_tool_result(&graph(), &output, response).unwrap();
        let contents = &result.content;

        assert_eq!(contents.len(), 2);
        assert_eq!(&contents[0], &ContentBlock::text("a photo"));
        assert_eq!(
            &contents[1],
            &ContentBlock::image("AQID", "image/png".to_string())
        );
    }

    #[test]
    fn standard_multimodal_response_maps_each_part_kind_to_content() {
        use golem_common::schema::multimodal::{
            PartAnnotations, standard_multimodal_schema_type, standard_multimodal_value,
        };
        let media = |media_type: &str| PartAnnotations {
            media_type: Some(media_type.to_string()),
            ..Default::default()
        };
        let output = OutputSchema::Single(Box::new(standard_multimodal_schema_type()));
        let response = standard_multimodal_value(&[
            StandardPart::Text {
                text: "a photo".to_string(),
                annotations: Default::default(),
            },
            StandardPart::Binary {
                content: BinaryPartContent::Inline(vec![1, 2, 3]),
                annotations: media("image/png"),
            },
            StandardPart::Binary {
                content: BinaryPartContent::Inline(vec![4, 5]),
                annotations: Default::default(),
            },
            StandardPart::Binary {
                content: BinaryPartContent::Inline(vec![0x25, 0xff]),
                annotations: media("application/pdf"),
            },
            StandardPart::Binary {
                content: BinaryPartContent::Url("https://example.com/r.pdf".to_string()),
                annotations: PartAnnotations {
                    media_type: Some("application/pdf".to_string()),
                    filename: Some("r.pdf".to_string()),
                    metadata: None,
                },
            },
            StandardPart::Data {
                data: r#"{"a":1}"#.to_string(),
                annotations: media("application/json"),
            },
        ]);
        let result = map_agent_response_to_tool_result(&graph(), &output, response).unwrap();

        let mut link = Resource::new("https://example.com/r.pdf", "r.pdf");
        link.mime_type = Some("application/pdf".to_string());
        assert_eq!(
            result.content,
            vec![
                ContentBlock::text("a photo"),
                ContentBlock::image("AQID", "image/png".to_string()),
                ContentBlock::Resource(EmbeddedResource::new(
                    ResourceContents::BlobResourceContents {
                        uri: "data:".to_string(),
                        mime_type: None,
                        blob: "BAU=".to_string(),
                        meta: None,
                    }
                )),
                ContentBlock::Resource(EmbeddedResource::new(
                    ResourceContents::BlobResourceContents {
                        uri: "data:".to_string(),
                        mime_type: Some("application/pdf".to_string()),
                        blob: "Jf8=".to_string(),
                        meta: None,
                    }
                )),
                ContentBlock::resource_link(link),
                ContentBlock::text(r#"{"a":1}"#),
            ]
        );
        assert_eq!(result.structured_content, None);
    }

    #[test]
    async fn invoke_tool_runs_each_ephemeral_invocation_on_an_instance_of_its_own() {
        let constructor = AgentConstructorSchema {
            name: None,
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::Parameters(vec![]),
        };
        let method = AgentMethodSchema {
            name: "run".to_string(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::Parameters(vec![]),
            output_schema: OutputSchema::Unit,
            http_endpoint: vec![],
            read_only: None,
        };
        let harness = InvocationHarness::new_with_agent_mode(
            AgentInvocationOutput {
                result: golem_common::model::AgentInvocationResult::AgentInitialization,
                consumed_fuel: None,
                invocation_status: None,
                component_revision: None,
                agent_id: None,
                idempotency_key: None,
                oplog_index: None,
                agent_fingerprint: None,
                background_failure: None,
            },
            AgentMode::Ephemeral,
            constructor.clone(),
            vec![method.clone()],
        );
        let tool = AgentMcpTool {
            tool: Tool::new("mcp-agent-run", "", JsonObject::default()),
            environment_id: harness.environment_id,
            account_id: harness.account_id,
            schema_graph: Arc::new(SchemaGraph::empty()),
            account_email: golem_common::model::account::AccountEmail::new("mcp@golem"),
            constructor,
            method,
            component_id: harness.component_id,
            agent_type_name: AgentTypeName("mcp-agent".to_string()),
            agent_mode: AgentMode::Ephemeral,
        };

        for _ in 0..2 {
            invoke_tool(JsonObject::default(), &tool, &harness.worker_service, None)
                .await
                .unwrap();
        }

        let targets = harness.targets.lock().unwrap().clone();
        let contexts = harness.contexts.lock().unwrap();
        assert_eq!(targets.len(), 2);
        assert_ne!(targets[0].agent_id, targets[1].agent_id);
        for (target, context) in targets.iter().zip(contexts.iter()) {
            assert_eq!(
                target.agent_id,
                golem_common::model::AgentId::ephemeral_invocation(
                    harness.environment_id,
                    harness.type_id,
                    &context.idempotency_key,
                )
            );
            assert!(target.creates());
            assert_eq!(
                context.freshness,
                golem_common::model::agent::InvocationFreshnessDisposition::KnownFresh
            );
        }
        let (constructor, keyed) = harness.recorded_constructor();
        assert!(!keyed, "an ephemeral instance has no key");
        assert_eq!(
            constructor.agent_type(),
            &AgentTypeName("mcp-agent".to_string())
        );
    }

    #[test]
    async fn invoke_tool_routes_disambiguated_args_to_each_side() {
        // Constructor and method both declare a user-supplied `id`, so the
        // advertised tool schema disambiguates them to `constructor_id` /
        // `method_id`. The invoke path must translate those advertised names
        // back and route each value to the correct side (different types make
        // a swap observable: constructor = string, method = u32).
        let constructor = AgentConstructorSchema {
            name: None,
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::Parameters(vec![NamedField::user_supplied(
                "id",
                SchemaType::string(),
            )]),
        };
        let method = AgentMethodSchema {
            name: "run".to_string(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::Parameters(vec![NamedField::user_supplied(
                "id",
                SchemaType::u32(),
            )]),
            output_schema: OutputSchema::Unit,
            http_endpoint: vec![],
            read_only: None,
        };
        let harness = InvocationHarness::new(
            AgentInvocationOutput {
                result: golem_common::model::AgentInvocationResult::AgentMethod {
                    output: SchemaValue::Tuple { elements: vec![] },
                },
                consumed_fuel: None,
                invocation_status: None,
                component_revision: None,
                agent_id: None,
                idempotency_key: None,
                oplog_index: None,
                agent_fingerprint: None,
                background_failure: None,
            },
            constructor.clone(),
            vec![method.clone()],
        );
        let tool = AgentMcpTool {
            tool: Tool::new("mcp-agent-run", "", JsonObject::default()),
            environment_id: harness.environment_id,
            account_id: harness.account_id,
            account_email: harness.account_email.clone(),
            schema_graph: Arc::new(SchemaGraph::empty()),
            constructor,
            method,
            component_id: harness.component_id,
            agent_type_name: AgentTypeName("mcp-agent".to_string()),
            agent_mode: AgentMode::Ephemeral,
        };

        let args = json!({ "constructor_id": "abc", "method_id": 7 })
            .as_object()
            .unwrap()
            .clone();

        let result = invoke_tool(args, &tool, &harness.worker_service, None).await;
        assert!(result.is_ok(), "invoke failed: {result:?}");

        // The method received the u32 value, not the constructor's string.
        let method_params = harness.recorded_method_params();
        assert_eq!(
            method_params,
            SchemaValue::Record {
                fields: vec![SchemaValue::U32(7)]
            }
        );

        // The constructor received the string value, and the durable agent is the keyed agent
        // of that constructor.
        let (key, keyed) = harness.recorded_constructor();
        assert!(keyed);
        assert_eq!(
            key.parameters().value(),
            &SchemaValue::Record {
                fields: vec![SchemaValue::String("abc".to_string())]
            }
        );
        assert_eq!(
            harness.recorded_agent_id(),
            golem_common::model::AgentId::keyed(harness.environment_id, harness.type_id, &key)
        );
    }

    /// A harness with one method `run`, and that method as an MCP tool.
    fn run_harness(mode: AgentMode) -> (InvocationHarness, AgentMcpTool) {
        let harness = InvocationHarness::with_run_method(mode);
        let tool = AgentMcpTool {
            tool: Tool::new("mcp-agent-run", "", JsonObject::default()),
            environment_id: harness.environment_id,
            account_id: harness.account_id,
            schema_graph: Arc::new(SchemaGraph::empty()),
            account_email: harness.account_email.clone(),
            constructor: harness.agent_type.constructor.clone(),
            method: harness.agent_type.methods[0].clone(),
            component_id: harness.component_id,
            agent_type_name: AgentTypeName("mcp-agent".to_string()),
            agent_mode: mode,
        };
        (harness, tool)
    }

    #[test]
    async fn invoke_tool_uses_a_supplied_idempotency_key() {
        let key = IdempotencyKey::new("supplied-key".to_string());

        let (durable, tool) = run_harness(AgentMode::Durable);
        invoke_tool(
            JsonObject::default(),
            &tool,
            &durable.worker_service,
            Some(key.clone()),
        )
        .await
        .unwrap();
        {
            let recorded = &durable.contexts.lock().unwrap()[0];
            assert!(matches!(
                recorded.request_key,
                golem_common::model::InvocationRequestKey::Unkeyed(_)
            ));
            assert_ne!(recorded.idempotency_key, key);
            assert_eq!(
                recorded.freshness,
                golem_common::model::agent::InvocationFreshnessDisposition::MayExist
            );
        }
        invoke_tool(
            JsonObject::default(),
            &tool,
            &durable.worker_service,
            Some(key.clone()),
        )
        .await
        .unwrap();
        {
            let contexts = durable.contexts.lock().unwrap();
            assert_ne!(contexts[0].request_key, contexts[1].request_key);
        }

        let (ephemeral, tool) = run_harness(AgentMode::Ephemeral);
        invoke_tool(
            JsonObject::default(),
            &tool,
            &ephemeral.worker_service,
            Some(key.clone()),
        )
        .await
        .unwrap();
        assert_eq!(
            ephemeral.recorded_agent_id(),
            golem_common::model::AgentId::ephemeral_invocation(
                ephemeral.environment_id,
                ephemeral.type_id,
                &ephemeral.contexts.lock().unwrap()[0].idempotency_key
            ),
            "the ephemeral owner uses the prepared unkeyed seed"
        );
        assert!(matches!(
            ephemeral.contexts.lock().unwrap()[0].request_key,
            golem_common::model::InvocationRequestKey::Unkeyed(_)
        ));
    }
}

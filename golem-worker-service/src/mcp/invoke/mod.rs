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

mod agent_method_input;
pub(crate) mod constructor_param_extraction;
mod multimodal_params_extraction;
pub mod native_tool;
pub mod resource;
#[cfg(test)]
pub(crate) mod test_support;
pub mod tool;

use crate::service::worker::{AgentBinding, WorkerResult, WorkerService, WorkerServiceError};
use golem_api_grpc::proto::golem::worker::AgentInvocationMode;
use golem_common::model::agent::{AgentMethodInput, NativeMethodInput, ParsedAgentKey};
use golem_common::model::caller::Caller;
use golem_common::model::component::ComponentId;
use golem_common::model::{AgentInvocationOutput, IdempotencyKey, InvocationRequestKey};
use golem_common::schema::agent::{FieldSource, InputSchema};
use golem_common::schema::canonical;
use golem_common::schema::graph::{SchemaGraph, TypedSchemaValue};
use golem_common::schema::schema_type::{
    BinaryRestrictions, NamedFieldType, SchemaType, TextRestrictions,
};
use golem_common::schema::schema_value::SchemaValue;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::auth::surface::Surface;
use rmcp::model::{ErrorCode, ErrorData};

/// The JSON-RPC server error code of a request that the target agent's pending bound refused.
/// Streamable HTTP answers every JSON-RPC message with one HTTP status, so the delay is in the
/// error's `data` instead of a `Retry-After` header.
const TOO_MANY_PENDING_INVOCATIONS: ErrorCode = ErrorCode(-32029);

/// The MCP error for a failed agent invocation. A refusal by the target's pending bound is a
/// typed error that names when to retry; any other failure is an internal error.
fn invocation_error(context: &str, error: WorkerServiceError) -> ErrorData {
    let mut cause = &error;
    while let WorkerServiceError::AcceptedInvocation { source, .. } = cause {
        cause = source;
    }
    if let WorkerServiceError::GolemError(
        pending @ WorkerExecutorError::PendingBoundFull {
            retry_after_seconds,
            ..
        },
    ) = cause
    {
        return ErrorData::new(
            TOO_MANY_PENDING_INVOCATIONS,
            pending.to_string(),
            Some(serde_json::json!({
                "code": golem_common::base_model::api::error_code::TOO_MANY_PENDING_INVOCATIONS,
                "retryAfterSeconds": retry_after_seconds,
            })),
        );
    }
    tracing::error!("{context}: {error:?}");
    ErrorData::internal_error(format!("{context}: {error:?}"), None)
}

async fn invoke_agent_method(
    worker_service: &WorkerService,
    component_id: ComponentId,
    constructor: &ParsedAgentKey,
    method: &str,
    parameters: golem_schema::proto::golem::schema::SchemaValue,
    idempotency_key: Option<&IdempotencyKey>,
) -> WorkerResult<AgentInvocationOutput> {
    let auth_ctx = AuthCtx::System;
    let request_key = InvocationRequestKey::external(None, idempotency_key);
    let (target, component, freshness_disposition) = worker_service
        .bound_invocation_target(
            component_id,
            &constructor.agent_type,
            Some(constructor),
            AgentBinding::Constructor,
            &request_key,
            method,
            &auth_ctx,
            Surface::Mcp,
        )
        .await?;
    let (input, _) = NativeMethodInput::capture(parameters, Vec::new())
        .map_err(WorkerServiceError::TypeChecker)?;
    worker_service
        .dispatch_agent_invocation(
            &component,
            &target,
            Some(method.to_owned()),
            Some(AgentMethodInput::Native(input)),
            AgentInvocationMode::Await as i32,
            None,
            request_key,
            None,
            None,
            freshness_disposition,
            Vec::new(),
            component.environment_id,
            component.account_id,
            auth_ctx,
            Caller::anonymous().into(),
            None,
            None,
            None,
            None,
            false,
        )
        .await
}

/// Build the agent-id constructor parameters as a self-contained
/// [`TypedSchemaValue`] from the user-supplied constructor fields and their
/// already-extracted positional values.
///
/// The record root is built over the **user-supplied** constructor fields only
/// (auto-injected fields are filled in by the host and are not part of the MCP
/// agent-id encoding), carrying the agent's `graph.defs` so any
/// [`SchemaType::Ref`] in a field schema still resolves. `values` must be in the
/// same user-supplied field order as
/// [`extract_constructor_input_values`](constructor_param_extraction::extract_constructor_input_values).
pub(crate) fn build_constructor_parameters(
    graph: &SchemaGraph,
    input: &InputSchema,
    values: Vec<SchemaValue>,
) -> TypedSchemaValue {
    let fields = input
        .fields()
        .iter()
        .filter(|f| matches!(f.source, FieldSource::UserSupplied))
        .map(|f| NamedFieldType {
            name: f.name.clone(),
            body: f.schema.clone(),
            metadata: f.metadata.clone(),
        })
        .collect();
    let mut graph = graph.clone();
    graph.root = SchemaType::record(fields);
    TypedSchemaValue::new(graph, SchemaValue::Record { fields: values })
}

/// Parse an unstructured-text element from its canonical JSON envelope
/// `{ "text": "...", "language"?: "..." }` directly into a [`SchemaValue::Text`]
/// and apply the schema's language restrictions.
///
/// The envelope shape is parsed by the shared `golem-common` canonical Text
/// codec — the same shape advertised by the MCP tool/resource schema renderer —
/// so the advertised schema and the accepted JSON stay in agreement.
pub(crate) fn schema_text_value_from_json(
    value_json: &serde_json::Value,
    restrictions: &TextRestrictions,
) -> Result<SchemaValue, String> {
    let payload = canonical::text::from_json(value_json).map_err(|e| e.to_string())?;

    if let Some(code) = &payload.language
        && let Some(allowed) = &restrictions.languages
        && !allowed.is_empty()
        && !allowed.iter().any(|l| l == code)
    {
        return Err(format!(
            "language code '{}' is not allowed. Expected one of: {}",
            code,
            allowed.join(", ")
        ));
    }

    Ok(SchemaValue::Text(payload))
}

/// Parse an unstructured-binary element from its canonical JSON envelope
/// `{ "bytes": "<base64url-no-pad>", "mimeType"?: "..." }` directly into a
/// [`SchemaValue::Binary`] and apply the schema's MIME restrictions.
///
/// The envelope shape is parsed by the shared `golem-common` canonical Binary
/// codec — the same shape advertised by the MCP tool/resource schema renderer —
/// so the advertised schema and the accepted JSON stay in agreement. The
/// canonical encoding is URL-safe base64 without padding.
pub(crate) fn schema_binary_value_from_json(
    value_json: &serde_json::Value,
    restrictions: &BinaryRestrictions,
) -> Result<SchemaValue, String> {
    let payload = canonical::binary::from_json(value_json).map_err(|e| e.to_string())?;

    // Lenient MIME handling, mirroring `schema_text_value_from_json` and the
    // guest-SDK / Rust schema semantics: an absent MIME type is always allowed;
    // only a *present* MIME type outside a non-empty allow-list is rejected.
    if let Some(mime) = &payload.mime_type
        && let Some(allowed) = &restrictions.mime_types
        && !allowed.is_empty()
        && !allowed.iter().any(|m| m == mime)
    {
        return Err(format!(
            "MIME type '{}' is not allowed. Expected one of: {}",
            mime,
            allowed.join(", ")
        ));
    }

    Ok(SchemaValue::Binary(payload))
}

#[cfg(test)]
mod codec_tests {
    //! Regression tests for the MCP value codec: parsing and rendering of
    //! component-model values must agree with the schema-layer JSON Schema the
    //! MCP tools advertise. These cover the three shapes where the old
    //! legacy typed-value JSON codec disagreed with the advertised schema:
    //! `char`, payload-less variants, and `option<T>` record fields. They now
    //! drive the shared schema-layer JSON codec (`from_json_value` /
    //! `to_json_value`) directly.

    use golem_common::schema::graph::SchemaGraph;
    use golem_common::schema::metadata::MetadataEnvelope;
    use golem_common::schema::schema_type::{NamedFieldType, SchemaType, VariantCaseType};
    use golem_schema::schema::render::json_value::{from_json_value, to_json_value};
    use serde_json::json;
    use test_r::test;

    fn field(name: &str, body: SchemaType) -> NamedFieldType {
        NamedFieldType {
            name: name.to_string(),
            body,
            metadata: MetadataEnvelope::default(),
        }
    }

    fn variant_case(name: &str, payload: Option<SchemaType>) -> VariantCaseType {
        VariantCaseType {
            name: name.to_string(),
            payload,
            metadata: MetadataEnvelope::default(),
        }
    }

    fn round_trip(ty: SchemaType, json: serde_json::Value) {
        let graph = SchemaGraph::anonymous(ty);
        let value = from_json_value(&graph, &graph.root, &json)
            .unwrap_or_else(|e| panic!("parse failed for {json}: {e}"));
        let back = to_json_value(&graph, &graph.root, &value)
            .unwrap_or_else(|e| panic!("render failed: {e}"));
        assert_eq!(back, json, "round-trip changed the JSON shape");
    }

    fn parse_fails(ty: SchemaType, json: serde_json::Value) -> bool {
        let graph = SchemaGraph::anonymous(ty);
        from_json_value(&graph, &graph.root, &json).is_err()
    }

    #[test]
    fn char_is_a_one_character_string() {
        // Advertised as a one-character JSON string; accepted and round-trips.
        round_trip(SchemaType::char(), json!("A"));
        // The legacy code-point number form is now rejected.
        assert!(
            parse_fails(SchemaType::char(), json!(65)),
            "numeric char code point must be rejected"
        );
    }

    #[test]
    fn payloadless_variant_is_a_bare_case_name() {
        let ty = SchemaType::variant(vec![
            variant_case("none", None),
            variant_case("some", Some(SchemaType::string())),
        ]);
        // Payload-less case is a bare string constant; payload case is tagged.
        round_trip(ty.clone(), json!("none"));
        round_trip(ty.clone(), json!({"some": "x"}));
        // The legacy `{ "none": null }` form is now rejected.
        assert!(
            parse_fails(ty, json!({"none": null})),
            "tagged-null form for a payload-less case must be rejected"
        );
    }

    #[test]
    fn option_record_field_may_be_omitted() {
        let ty = SchemaType::record(vec![field(
            "inner",
            SchemaType::option(SchemaType::string()),
        )]);
        // The advertised schema omits the field from `required`; omission and
        // explicit null both decode as `None`.
        round_trip(ty.clone(), json!({"inner": null}));
        round_trip(ty.clone(), json!({"inner": "x"}));
        let graph = SchemaGraph::anonymous(ty);
        let value = from_json_value(&graph, &graph.root, &json!({})).expect("omitted option field");
        assert_eq!(
            value,
            golem_common::schema::schema_value::SchemaValue::Record {
                fields: vec![golem_common::schema::schema_value::SchemaValue::Option {
                    inner: None,
                }],
            }
        );
    }
}

#[cfg(test)]
mod invocation_error_tests {
    use super::*;
    use golem_common::model::AgentId;
    use test_r::test;

    /// A refusal by the target's pending bound, also when the worker service wraps it with the
    /// accepted invocation, is the typed MCP error with the delay in its data; any other failure
    /// stays an internal error.
    #[test]
    fn a_pending_bound_refusal_is_a_typed_error_with_its_delay() {
        let full = WorkerServiceError::GolemError(WorkerExecutorError::PendingBoundFull {
            agent_id: AgentId::from_parts(7, 3),
            retry_after_seconds: 6,
        });

        let error = invocation_error("Failed to invoke worker", full);

        assert_eq!(error.code, TOO_MANY_PENDING_INVOCATIONS);
        assert_eq!(
            error.data,
            Some(serde_json::json!({
                "code": "TOO_MANY_PENDING_INVOCATIONS",
                "retryAfterSeconds": 6,
            }))
        );

        let other = invocation_error(
            "Failed to invoke worker",
            WorkerServiceError::Internal("boom".to_string()),
        );
        assert_eq!(other.code, ErrorCode::INTERNAL_ERROR);
    }
}

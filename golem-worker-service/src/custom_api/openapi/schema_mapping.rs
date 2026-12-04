// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// You may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.

//! Thin JSON bridge between the schema model and the OpenAPI 3.1 document.
//!
//! All `SchemaType` rendering goes through the Wave-1 renderer. This module
//! selects the external input/output capability policy, splits the renderer's
//! bundle into the inline root schema and document-wide `components/schemas`
//! entries, and provides the handful of fixed JSON schemas the emitter needs.

use golem_common::model::error::ErrorsBody;
use golem_common::schema::graph::SchemaGraph;
use golem_common::schema::schema_type::SchemaType;
use golem_schema::schema::render::{
    to_external_input_openapi_components, to_external_output_openapi_components,
};
use poem_openapi::registry::Registry;
use poem_openapi::types::Type;
use serde_json::{Map, Value, json};

/// Render a schema for an untrusted external request. Host-managed capability
/// leaves are unsatisfiable because callers cannot construct them.
pub fn render_input_schema(
    graph: &SchemaGraph,
    ty: &SchemaType,
    components: &mut Map<String, Value>,
) -> Result<Value, String> {
    merge_bundle(
        to_external_input_openapi_components(graph, ty).map_err(|error| error.to_string())?,
        components,
    )
}

/// Query options denote absence, and deepObject maps use property names rather
/// than the key/value pair arrays used by JSON request bodies.
pub fn render_query_schema(
    graph: &SchemaGraph,
    ty: &SchemaType,
    components: &mut Map<String, Value>,
) -> Result<Value, String> {
    let mut schema = match ty {
        SchemaType::Ref { id, .. } => {
            let definition = graph
                .lookup(id)
                .ok_or_else(|| format!("Missing query type {id}"))?;
            render_query_schema(graph, &definition.body, components)?
        }
        SchemaType::Option { inner, .. } => render_query_schema(graph, inner, components)?,
        SchemaType::Map { key, value, .. } => {
            let key_schema = render_query_schema(graph, key, components)?;
            let mut schema = json!({
                "type": "object",
                "minProperties": 1,
                "additionalProperties": render_input_schema(graph, value, components)?,
                // Property names are strings; this records the schema applied
                // after the HTTP parser converts a name into a typed map key.
                "x-golem-key-schema": key_schema,
            });
            if matches!(
                graph.resolve_ref(key).map_err(|e| e.to_string())?,
                SchemaType::String { .. }
                    | SchemaType::Char { .. }
                    | SchemaType::Enum { .. }
                    | SchemaType::Uuid { .. }
                    | SchemaType::Datetime { .. }
            ) {
                schema["propertyNames"] = key_schema;
            }
            if schema.get("propertyNames").is_none() {
                schema["propertyNames"] = json!({"type": "string"});
            }
            schema["propertyNames"]["minLength"] = json!(1);
            schema["propertyNames"]["pattern"] = json!(r"^[^\[\]]+$");
            schema
        }
        _ => {
            let mut schema = render_input_schema(graph, ty, components)?;
            if matches!(ty, SchemaType::List { .. }) {
                schema["minItems"] = json!(1);
            }
            schema
        }
    };
    // Reuse the common renderer for annotations, including annotations on refs
    // and outer options, without exposing their JSON-specific container shape.
    if !ty.metadata().is_empty() {
        let mut annotations = render_input_schema(
            graph,
            &SchemaType::String {
                metadata: ty.metadata().clone(),
            },
            components,
        )?;
        let annotations = annotations.as_object_mut().unwrap();
        annotations.remove("type");
        schema
            .as_object_mut()
            .unwrap()
            .extend(std::mem::take(annotations));
    }
    Ok(schema)
}

/// Render a schema for an externally visible response. Host-managed
/// capability leaves expose only their redacted placeholder.
pub fn render_output_schema(
    graph: &SchemaGraph,
    ty: &SchemaType,
    components: &mut Map<String, Value>,
) -> Result<Value, String> {
    merge_bundle(
        to_external_output_openapi_components(graph, ty).map_err(|error| error.to_string())?,
        components,
    )
}

pub fn request_validation_error_schema(
    components: &mut Map<String, Value>,
) -> Result<Value, String> {
    api_type_schema::<ErrorsBody>(components)
}

pub fn api_type_schema<T: Type>(components: &mut Map<String, Value>) -> Result<Value, String> {
    let mut registry = Registry::new();
    T::register(&mut registry);
    let root = serde_json::to_value(T::schema_ref()).map_err(|err| err.to_string())?;
    let schemas = serde_json::to_value(registry.schemas).map_err(|err| err.to_string())?;
    merge_bundle(
        json!({ "root": root, "components": { "schemas": schemas } }),
        components,
    )
}

fn merge_bundle(bundle: Value, components: &mut Map<String, Value>) -> Result<Value, String> {
    let Value::Object(mut bundle) = bundle else {
        return Err("OpenAPI renderer returned a non-object bundle".to_string());
    };

    if let Some(Value::Object(wrapper)) = bundle.get_mut("components")
        && let Some(Value::Object(schemas)) = wrapper.get_mut("schemas")
    {
        for (key, value) in std::mem::take(schemas) {
            match components.get(&key) {
                Some(existing) if existing == &value => {}
                Some(_) => {
                    return Err(format!(
                        "conflicting component schema for `{key}` while building OpenAPI document"
                    ));
                }
                None => {
                    components.insert(key, value);
                }
            }
        }
    }

    Ok(bundle
        .remove("root")
        .unwrap_or_else(|| Value::Object(Map::new())))
}

/// Plain `string` schema with no additional constraints.
pub fn string_schema() -> Value {
    json!({ "type": "string" })
}

/// `string` schema whose `enum` lists the given values. An empty list yields a
/// plain `string` schema (no `enum`).
pub fn string_enum_schema(values: &[String]) -> Value {
    if values.is_empty() {
        string_schema()
    } else {
        json!({ "type": "string", "enum": values })
    }
}

/// Arbitrary-binary body schema (`string` with `format: binary`), matching the
/// legacy emitter's opaque-binary placement.
pub fn arbitrary_binary_schema() -> Value {
    json!({ "type": "string", "format": "binary" })
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::schema::graph::{SchemaGraph, SchemaTypeDef};
    use golem_common::schema::metadata::TypeId;
    use golem_common::schema::schema_type::{NamedFieldType, SchemaType};
    use test_r::test;

    fn user_graph() -> (SchemaGraph, TypeId) {
        let id = TypeId::new("app.User");
        let def = SchemaTypeDef {
            id: id.clone(),
            name: Some("User".to_string()),
            body: SchemaType::record(vec![NamedFieldType {
                name: "id".to_string(),
                body: SchemaType::u32(),
                metadata: Default::default(),
            }]),
        };
        (
            SchemaGraph {
                defs: vec![def],
                root: SchemaType::bool(),
            },
            id,
        )
    }

    #[test]
    fn malformed_examples_fail_openapi_export() {
        let ty = SchemaType::string().with_metadata(golem_common::schema::MetadataEnvelope {
            examples: vec!["Ada".into()],
            ..Default::default()
        });
        let graph = SchemaGraph::anonymous(ty.clone());
        for render in [
            render_input_schema,
            render_query_schema,
            render_output_schema,
        ] {
            let error = render(&graph, &ty, &mut Map::new()).unwrap_err();
            assert!(error.contains("invalid schema example"), "{error}");
        }
    }

    #[test]
    fn scalar_produces_no_components() {
        let graph = SchemaGraph::anonymous(SchemaType::bool());
        let mut components = Map::new();
        let root = render_input_schema(&graph, &SchemaType::string(), &mut components).unwrap();
        assert_eq!(root, json!({ "type": "string" }));
        assert!(components.is_empty());
    }

    #[test]
    fn external_input_and_output_components_are_directionally_namespaced() {
        let capability_id = TypeId::new("app.Capability");
        let graph = SchemaGraph {
            defs: vec![SchemaTypeDef {
                id: capability_id.clone(),
                name: Some("Capability".to_string()),
                body: SchemaType::record(vec![NamedFieldType {
                    name: "credential".to_string(),
                    body: SchemaType::secret(Default::default()),
                    metadata: Default::default(),
                }]),
            }],
            root: SchemaType::bool(),
        };
        let root = SchemaType::ref_to(capability_id);
        let mut components = Map::new();

        let input = render_input_schema(&graph, &root, &mut components).unwrap();
        let output = render_output_schema(&graph, &root, &mut components).unwrap();

        assert_eq!(
            input["$ref"],
            json!("#/components/schemas/Input_app.Capability")
        );
        assert_eq!(
            output["$ref"],
            json!("#/components/schemas/Output_app.Capability")
        );
        assert_eq!(
            components["Input_app.Capability"]["properties"]["credential"]["not"],
            json!({})
        );
        assert_eq!(
            components["Output_app.Capability"]["properties"]["credential"]["const"],
            json!("<redacted: secret>")
        );
    }

    #[test]
    fn ref_emits_component_and_ref_root() {
        let (graph, id) = user_graph();
        let mut components = Map::new();
        let root = render_input_schema(&graph, &SchemaType::ref_to(id), &mut components).unwrap();
        assert_eq!(root["$ref"], json!("#/components/schemas/Input_app.User"));
        assert!(components.contains_key("Input_app.User"));
    }

    #[test]
    fn identical_component_is_deduplicated() {
        let (graph, id) = user_graph();
        let mut components = Map::new();
        render_input_schema(&graph, &SchemaType::ref_to(id.clone()), &mut components).unwrap();
        render_input_schema(&graph, &SchemaType::ref_to(id), &mut components).unwrap();
        assert_eq!(components.len(), 1);
    }

    #[test]
    fn conflicting_component_errors() {
        let (graph, id) = user_graph();
        let mut components = Map::new();
        components.insert("Input_app.User".to_string(), json!({ "type": "string" }));
        let err =
            render_input_schema(&graph, &SchemaType::ref_to(id), &mut components).unwrap_err();
        assert!(
            err.contains("conflicting component schema"),
            "unexpected error: {err}"
        );
    }
}

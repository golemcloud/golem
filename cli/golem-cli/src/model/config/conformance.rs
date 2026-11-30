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

use super::resolver::{ConfigLayer, ConfigSchemaResolution, ConfigSourcePlan};
use crate::model::app_raw::Application;
use anyhow::Context;
use golem_common::model::agent::extraction::extract_agent_type_schemas;
use golem_common::schema::agent::AgentConfigDeclarationSchema;
use golem_common::schema::config::{
    ConfigCatalogSources, ConfigFieldKind, ConfigFieldSchema, ConfigOrigin, ConfigSchema,
};
use golem_common::schema::external::ExternalSchemaValue;
use golem_common::schema::render::to_json_value;
use golem_common::schema::validation::{is_equivalent_cross_graph, validate_graph, validate_value};
use golem_common::schema::{SchemaGraph, SchemaType, SchemaTypeDef};
use golem_schema::schema::render::{from_untrusted_json_value, to_json_schema};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use test_r::test;

const CORPUS: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../test-data/config-conformance/v1.json"
));

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Corpus {
    version: u32,
    schemas: BTreeMap<String, MetadataFixture>,
    static_cases: Vec<StaticCase>,
    source_cases: Vec<SourceCase>,
    reference: Reference,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Reference {
    schema: String,
    agent_type: String,
}

#[derive(Deserialize)]
struct MetadataFixture {
    graph: SchemaGraph,
    declarations: Vec<DeclarationFixture>,
}

// The independent corpus authors defaults as canonical JSON input, not serialized metadata.
#[derive(Deserialize)]
struct DeclarationFixture {
    source: golem_common::model::agent::AgentConfigSource,
    path: Vec<String>,
    value_type: SchemaType,
    default_value: Option<String>,
}

impl MetadataFixture {
    fn declarations(&self) -> Result<Vec<AgentConfigDeclarationSchema>, String> {
        self.declarations
            .iter()
            .map(|declaration| {
                let default_value = declaration
                    .default_value
                    .as_ref()
                    .map(|json| {
                        let json = serde_json::from_str(json)
                            .map_err(|error| format!("invalid code default: {error}"))?;
                        golem_schema::schema::render::from_untrusted_json_value(
                            &self.graph,
                            &declaration.value_type,
                            &json,
                        )
                        .map_err(|error| format!("invalid code default: {error}"))
                    })
                    .transpose()?;
                Ok(AgentConfigDeclarationSchema {
                    source: declaration.source,
                    path: declaration.path.clone(),
                    value_type: declaration.value_type.clone(),
                    default_value,
                })
            })
            .collect()
    }
}

#[derive(Deserialize)]
struct StaticCase {
    id: String,
    schema: String,
    #[serde(flatten)]
    inputs: Inputs,
}

#[derive(Deserialize)]
struct SourceCase {
    id: String,
    kind: BindingKind,
    #[serde(rename = "type")]
    value_type: SchemaType,
    #[serde(flatten)]
    inputs: Inputs,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum BindingKind {
    Shared,
    Secret,
}

#[derive(Deserialize)]
struct Inputs {
    catalog: Value,
    layers: Vec<Value>,
    expected: Option<Value>,
    error: Option<String>,
}

fn origin(layer: &str) -> ConfigOrigin {
    ConfigOrigin {
        file: format!("{layer}.yaml").into(),
        path: vec!["config".into(), "local".into()],
        layer: layer.into(),
        package: None,
    }
}

fn resolve(schema: &ConfigSchema, inputs: &Inputs) -> Result<Value, String> {
    let mut catalog = ConfigCatalogSources::default();
    catalog
        .add(
            &serde_json::from_value(inputs.catalog.clone()).map_err(|e| e.to_string())?,
            &origin("catalog"),
        )
        .map_err(|e| e.to_string())?;
    let layers = inputs
        .layers
        .iter()
        .enumerate()
        .map(|(index, value)| ConfigLayer {
            origin: origin(&format!("layer{index}")),
            value: value.clone(),
            project_to_owner: false,
        })
        .collect::<Vec<_>>();
    let plan = schema
        .resolve(&catalog, &layers, &origin("code"))
        .map_err(|e| e.to_string())?;
    assert_eq!(plan.len(), schema.fields.len());
    let mut values = serde_json::Map::new();
    for (field, plan) in schema.fields.iter().zip(plan) {
        assert_eq!(field.path, plan.path);
        let value = match plan.source {
            ConfigSourcePlan::Static(value) => {
                to_json_value(&schema.graph, &field.value_type, &value)
                    .map_err(|e| e.to_string())?
            }
            ConfigSourcePlan::Shared { catalog_path } => {
                json!({"kind":"shared", "catalogPath":catalog_path})
            }
            ConfigSourcePlan::Secret { catalog_path } => {
                json!({"kind":"secret", "catalogPath":catalog_path})
            }
            ConfigSourcePlan::SharedAbsence => json!({"kind":"shared-absence"}),
            ConfigSourcePlan::Descriptor(_) => panic!("this corpus has no runtime descriptors"),
        };
        values.insert(field.path.join("."), value);
    }
    Ok(Value::Object(values))
}

fn check(id: &str, inputs: &Inputs, result: Result<Value, String>) {
    match (&inputs.expected, &inputs.error, result) {
        (Some(expected), None, Ok(actual)) => assert_eq!(&actual, expected, "{id}"),
        (None, Some(expected), Err(actual)) => {
            assert!(
                actual.contains(expected),
                "{id}: expected {expected:?}, got {actual:?}"
            )
        }
        (_, _, result) => panic!("{id}: invalid expectation or unexpected result: {result:?}"),
    }
}

#[test]
fn config_corpus() {
    let corpus: Corpus = serde_json::from_str(CORPUS).unwrap();
    assert_eq!(corpus.version, 1);
    let mut ids = HashSet::new();
    for case in &corpus.static_cases {
        assert!(ids.insert(&case.id), "duplicate case {}", case.id);
        let fixture = &corpus.schemas[&case.schema];
        let result = fixture.declarations().and_then(|declarations| {
            ConfigSchema::from_declarations(&fixture.graph, &declarations, &origin("code"))
                .map_err(|e| e.to_string())
                .and_then(|schema| resolve(&schema, &case.inputs))
        });
        check(&case.id, &case.inputs, result);
    }
    for case in &corpus.source_cases {
        assert!(ids.insert(&case.id), "duplicate case {}", case.id);
        let schema = ConfigSchema {
            graph: SchemaGraph::empty(),
            descriptors: BTreeMap::new(),
            fields: vec![ConfigFieldSchema {
                path: vec!["setting".into()],
                kind: match case.kind {
                    BindingKind::Shared => ConfigFieldKind::Shared,
                    BindingKind::Secret => ConfigFieldKind::Secret,
                },
                value_type: case.value_type.clone(),
                default: None,
            }],
        };
        let result = resolve(&schema, &case.inputs).map(|value| value["setting"].clone());
        check(&case.id, &case.inputs, result);
    }
}

#[derive(Deserialize)]
struct TypeCorpus {
    version: u32,
    defs: Vec<SchemaTypeDef>,
    types: BTreeMap<String, SchemaType>,
    values: Vec<TypeValueCase>,
    errors: Vec<TypeErrorCase>,
}

#[derive(Deserialize)]
struct TypeValueCase {
    id: String,
    #[serde(rename = "type")]
    type_name: String,
    json: Value,
    yaml: String,
    wire: ExternalSchemaValue,
}

#[derive(Deserialize)]
struct TypeErrorCase {
    id: String,
    #[serde(rename = "type")]
    type_name: String,
    json: Value,
    yaml: String,
}

fn manifest_type_value(yaml: &str) -> anyhow::Result<Value> {
    let yaml = yaml
        .lines()
        .map(|line| format!("        {line}\n"))
        .collect::<String>();
    let app = Application::from_yaml_str(&format!(
        "agents:\n  MatrixAgent:\n    config:\n      setting:\n{yaml}"
    ))?;
    let agent = golem_common::model::agent::AgentTypeName("MatrixAgent".into());
    Ok(app.agents[&agent].config.as_ref().unwrap()["setting"].clone())
}

#[test]
fn type_corpus_preserves_json_yaml_and_structural_values() -> anyhow::Result<()> {
    let corpus: TypeCorpus = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../test-data/config-conformance/types.json"
    )))?;
    assert_eq!(corpus.version, 1);
    let mut ids = HashSet::new();
    let mut exercised_types = HashSet::new();
    for case in &corpus.values {
        assert!(ids.insert(&case.id), "duplicate case {}", case.id);
        exercised_types.insert(case.type_name.as_str());
        let graph = SchemaGraph {
            defs: corpus.defs.clone(),
            root: corpus.types[&case.type_name].clone(),
        };
        validate_graph(&graph).unwrap_or_else(|error| panic!("{}: {error:?}", case.id));
        validate_value(&graph, &graph.root, case.wire.as_inner())
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.id));
        let json_schema = to_json_schema(&graph, &graph.root);
        let validator = jsonschema::validator_for(&json_schema)
            .with_context(|| format!("{}: JSON Schema", case.id))?;
        assert!(validator.is_valid(&case.json), "{}: JSON Schema", case.id);
        let yaml = manifest_type_value(&case.yaml)?;
        assert_eq!(yaml, case.json, "{}: manifest YAML", case.id);
        for input in [&case.json, &yaml] {
            let value = from_untrusted_json_value(&graph, &graph.root, input)
                .with_context(|| format!("{}: canonical input", case.id))?;
            assert_eq!(&value, case.wire.as_inner(), "{}: decoded value", case.id);
            assert_eq!(
                to_json_value(&graph, &graph.root, &value)?,
                case.json,
                "{}: canonical JSON",
                case.id
            );
            let schema = ConfigSchema {
                graph: graph.clone(),
                descriptors: BTreeMap::new(),
                fields: vec![ConfigFieldSchema {
                    path: vec!["setting".into()],
                    kind: ConfigFieldKind::Static,
                    value_type: graph.root.clone(),
                    default: None,
                }],
            };
            let inputs = Inputs {
                catalog: json!({}),
                layers: vec![json!({ "setting": input })],
                expected: None,
                error: None,
            };
            assert_eq!(
                resolve(&schema, &inputs).unwrap()["setting"],
                case.json,
                "{}: config resolution",
                case.id
            );
        }
    }
    assert_eq!(
        exercised_types,
        corpus.types.keys().map(String::as_str).collect(),
        "every declared type needs a value case"
    );
    for case in &corpus.errors {
        assert!(ids.insert(&case.id), "duplicate case {}", case.id);
        let graph = SchemaGraph {
            defs: corpus.defs.clone(),
            root: corpus.types[&case.type_name].clone(),
        };
        validate_graph(&graph).unwrap_or_else(|error| panic!("{}: {error:?}", case.id));
        let json_schema = to_json_schema(&graph, &graph.root);
        let validator = jsonschema::validator_for(&json_schema)
            .with_context(|| format!("{}: JSON Schema", case.id))?;
        assert!(!validator.is_valid(&case.json), "{}: JSON Schema", case.id);
        let yaml = manifest_type_value(&case.yaml)?;
        assert_eq!(yaml, case.json, "{}: rejected manifest YAML", case.id);
        for input in [&case.json, &yaml] {
            if let Ok(value) = from_untrusted_json_value(&graph, &graph.root, input) {
                assert!(
                    validate_value(&graph, &graph.root, &value).is_err(),
                    "{}: accepted invalid value {input}",
                    case.id
                );
            }
        }
    }
    Ok(())
}

#[test]
fn provisioning_binding_preserves_nested_origins_and_portable_locations() {
    use super::{StaticConfigFieldView, StaticConfigSource};
    use golem_common::model::component::ComponentName;
    use golem_common::model::component_metadata::{
        ConfigBindingOrigin, ConfigOriginLocation, ConfigPackageOrigin,
    };

    let root = std::env::temp_dir().join("binding-origin-test");
    let app = root.join("app");
    let wasm = app.join("main.wasm");
    let field = StaticConfigFieldView {
        component: ComponentName("app:main".into()),
        agent_type: golem_common::model::agent::AgentTypeName("Main".into()),
        path: vec!["settings".into()],
        schema: SchemaGraph::empty(),
        fill: json!({"timeout": 3000, "maxRetries": 5, "batchSize": 20}).into(),
        sources: vec![
            StaticConfigSource {
                path: vec!["settings".into(), "timeout".into()],
                origin: ConfigOrigin {
                    file: app.join("golem.yaml"),
                    path: vec!["config".into(), "local".into(), "timeout".into()],
                    layer: "application".into(),
                    package: Some(ConfigPackageOrigin {
                        source: "https://packages.example.com/settings.golem".into(),
                        package_digest: "sha256:package-content".into(),
                    }),
                },
            },
            StaticConfigSource {
                path: vec!["settings".into(), "maxRetries".into()],
                origin: ConfigOrigin {
                    file: root.join("shared/golem.yaml"),
                    path: vec!["config".into(), "local".into(), "retryCount".into()],
                    layer: "code".into(),
                    package: None,
                },
            },
            StaticConfigSource {
                path: vec!["settings".into(), "batchSize".into()],
                origin: ConfigOrigin {
                    file: wasm.clone(),
                    path: vec!["config".into(), "settings".into(), "batchSize".into()],
                    layer: "display label".into(),
                    package: None,
                },
            },
        ],
        catalog_origin: None,
    };
    let binding = field.config_binding(&app, &wasm).unwrap();
    assert_eq!(binding.path, ["settings"]);
    assert_eq!(
        binding.value.0,
        json!({"timeout": 3000, "maxRetries": 5, "batchSize": 20})
    );
    assert_eq!(
        binding.origins.unwrap(),
        vec![
            ConfigBindingOrigin {
                value_path: vec!["timeout".into()],
                location: ConfigOriginLocation::Package(ConfigPackageOrigin {
                    source: "https://packages.example.com/settings.golem".into(),
                    package_digest: "sha256:package-content".into(),
                }),
                source_path: vec!["config".into(), "local".into(), "timeout".into()],
                layer: "application".into()
            },
            ConfigBindingOrigin {
                value_path: vec!["maxRetries".into()],
                location: ConfigOriginLocation::Manifest {
                    file: "../shared/golem.yaml".into()
                },
                source_path: vec!["config".into(), "local".into(), "retryCount".into()],
                layer: "code".into()
            },
            ConfigBindingOrigin {
                value_path: vec!["batchSize".into()],
                location: ConfigOriginLocation::ComponentMetadata,
                source_path: vec!["config".into(), "settings".into(), "batchSize".into()],
                layer: "display label".into()
            },
        ]
    );
}

#[test]
async fn static_config_reference_exports_corpus_metadata() -> anyhow::Result<()> {
    let corpus: Corpus = serde_json::from_str(CORPUS)?;
    check_reference_metadata(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test-components/golem_it_agent_sdk_rust_release.wasm"
        ),
        &corpus.reference.agent_type,
    )
    .await
}

#[test]
async fn effect_static_config_exports_corpus_metadata() -> anyhow::Result<()> {
    check_reference_metadata(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test-components/golem_it_permissions_effect.wasm"
        ),
        "EffectStaticDefaultsAgent",
    )
    .await
}

async fn check_reference_metadata(component: &str, agent_type: &str) -> anyhow::Result<()> {
    let corpus: Corpus = serde_json::from_str(CORPUS)?;
    let agents = extract_agent_type_schemas(Path::new(component), true, false).await?;
    let agent = agents
        .iter()
        .find(|agent| agent.type_name.0 == agent_type)
        .expect("the actual guest must export the reference agent");
    let expected = &corpus.schemas[&corpus.reference.schema];
    assert_eq!(agent.config.len(), expected.declarations.len());
    for field in &expected.declarations {
        let actual = agent
            .config
            .iter()
            .find(|actual| actual.path == field.path)
            .expect("the actual guest must retain exact declaration paths");
        assert_eq!(actual.source, field.source, "{:?}", field.path);
        let actual_default = actual
            .default_value
            .as_ref()
            .map(|value| to_json_value(&agent.schema, &actual.value_type, value))
            .transpose()?;
        let expected_default = field
            .default_value
            .as_deref()
            .map(serde_json::from_str::<Value>)
            .transpose()?;
        assert_eq!(actual_default, expected_default, "{:?}", field.path);
        assert!(
            is_equivalent_cross_graph(
                &agent.schema,
                &actual.value_type,
                &expected.graph,
                &field.value_type,
            ),
            "the actual guest schema differs at {:?}",
            field.path
        );
    }
    Ok(())
}

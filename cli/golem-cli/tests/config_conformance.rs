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

use golem_common::model::agent::AgentConfigSource;
use golem_common::model::agent::extraction::extract_agent_type_schemas;
use golem_common::schema::render::to_json_value;
use golem_common::schema::validation::is_equivalent_cross_graph;
use golem_common::schema::{SchemaGraph, SchemaType};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use test_r::test;

const CORPUS: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../test-data/config-conformance/v1.json"
));

#[derive(Deserialize)]
struct Corpus {
    schemas: BTreeMap<String, MetadataFixture>,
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

#[derive(Deserialize)]
struct DeclarationFixture {
    source: AgentConfigSource,
    path: Vec<String>,
    value_type: SchemaType,
    default_value: Option<String>,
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

#[test]
async fn moonbit_static_config_exports_corpus_metadata() -> anyhow::Result<()> {
    check_reference_metadata(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test-components/golem_it_agent_config_moonbit.wasm"
        ),
        "StaticDefaultsAgent",
    )
    .await
}

#[test]
async fn go_static_config_exports_corpus_metadata() -> anyhow::Result<()> {
    check_reference_metadata(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test-components/golem_it_agent_sdk_go.wasm"
        ),
        "StaticDefaultsAgent",
    )
    .await
}

#[test]
async fn ts_static_config_exports_corpus_metadata() -> anyhow::Result<()> {
    let corpus: Corpus = serde_json::from_str(CORPUS)?;
    check_reference_metadata(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test-components/golem_it_agent_sdk_ts.wasm"
        ),
        &corpus.reference.agent_type,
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

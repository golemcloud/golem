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

use assert2::assert;
use golem_common::model::agent::extraction::{
    extract_agent_type_schemas, extract_component_metadata_from_bytes,
};
use golem_common::schema::agent::{AgentTypeKind, AgentTypeSchema};
use golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache;
use golem_schema::http::FileMapping;
use std::path::PathBuf;
use std::str::FromStr;
use test_r::test;

test_r::enable!();

fn assert_valid_regular_agent_types(agent_types: &[AgentTypeSchema]) {
    assert!(!agent_types.is_empty());
    for agent_type in agent_types {
        assert!(agent_type.kind == AgentTypeKind::Regular);
        agent_type.validate().unwrap();
        if let Some(mount) = &agent_type.http_mount {
            assert!(mount.static_bindings.is_empty());
            let expected_filesystem_bindings = if agent_type.type_name.0 == "HttpAgent" {
                vec![FileMapping::compile("/query-file", "/query.txt").unwrap()]
            } else {
                vec![]
            };
            assert!(mount.filesystem_bindings == expected_filesystem_bindings);
            assert!(mount.openapi_provider_method.is_none());
        }
    }
}

#[test]
async fn can_extract_agent_type_schemas_from_component_with_dynamic_rpc() -> anyhow::Result<()> {
    let agent_types = extract_agent_type_schemas(
        &PathBuf::from_str("../test-components/golem_it_agent_rpc_rust_release.wasm")?,
        false,
        false,
    )
    .await?;
    let (routers, regular): (Vec<_>, Vec<_>) = agent_types
        .into_iter()
        .partition(|agent| agent.kind == AgentTypeKind::HttpRouter);
    let mut router_names: Vec<_> = routers
        .iter()
        .map(|agent| agent.type_name.0.as_str())
        .collect();
    router_names.sort_unstable();
    assert!(
        router_names
            == vec![
                "AuthenticatedHttpRouter",
                "RawHttpRouter",
                "StaticHttpRouter"
            ]
    );
    for router in &routers {
        router.validate().unwrap();
    }
    assert_valid_regular_agent_types(&regular);
    Ok(())
}

#[test]
async fn can_extract_agent_type_schemas_2() -> anyhow::Result<()> {
    let agent_types = extract_agent_type_schemas(
        &PathBuf::from_str("../test-components/golem_it_agent_rpc.wasm")?,
        false,
        false,
    )
    .await?;
    assert_valid_regular_agent_types(&agent_types);
    Ok(())
}

#[test]
async fn can_extract_http_mounts_from_rust_and_typescript_components() -> anyhow::Result<()> {
    for artifact in [
        "golem_it_agent_sdk_rust_release.wasm",
        "golem_it_agent_sdk_ts.wasm",
    ] {
        let agent_types = extract_agent_type_schemas(
            &PathBuf::from("../test-components").join(artifact),
            false,
            false,
        )
        .await?;
        assert_valid_regular_agent_types(&agent_types);
        let agent = agent_types
            .iter()
            .find(|agent| agent.type_name.0 == "HttpAgent")
            .expect("fixture must export HttpAgent");
        let mount = agent
            .http_mount
            .as_ref()
            .expect("HttpAgent must be mounted");
        assert!(mount.path_prefix.len() == 2);
        assert!(mount.static_bindings.is_empty());
        assert!(
            mount.filesystem_bindings
                == vec![FileMapping::compile("/query-file", "/query.txt").unwrap()]
        );
        assert!(mount.openapi_provider_method.is_none());
    }
    Ok(())
}

#[test]
async fn can_extract_agent_type_schemas_from_component_importing_p3_http() -> anyhow::Result<()> {
    let wasm_path = PathBuf::from_str("../test-components/golem_it_http_tests_release.wasm")?;

    // Guard: the fixture must actually import P3 `wasi:http`, otherwise a
    // future rebuild of the component would silently defeat the purpose of
    // this regression test.
    let config = create_wasmtime_config_without_fs_cache();
    let engine = wasmtime::Engine::new(&config)?;
    let component = wasmtime::component::Component::from_file(&engine, &wasm_path)?;
    let imports_p3_http = component
        .component_type()
        .imports(&engine)
        .any(|(name, _)| name.starts_with("wasi:http/") && name.contains("@0.3."));
    assert!(imports_p3_http);

    let agent_types = extract_agent_type_schemas(&wasm_path, false, false).await?;
    assert_valid_regular_agent_types(&agent_types);
    Ok(())
}

#[test]
async fn can_extract_tool_metadata_from_component_bytes() -> anyhow::Result<()> {
    let wasm =
        std::fs::read("../test-components/golem_it_tool_streaming_rust_provider_release.wasm")?;
    let metadata = extract_component_metadata_from_bytes(&wasm, true, false).await?;
    assert!(!metadata.tools.is_empty());
    Ok(())
}

#[test]
async fn metadata_extraction_links_the_shared_secret_resource() -> anyhow::Result<()> {
    for interface in ["types", "reveal", "disguise"] {
        let component = format!(
            r#"(component
                (import "golem:core/types@2.0.0" (instance $core
                    (export "secret" (type (sub resource)))
                ))
                (alias export $core "secret" (type $secret))
                (import "golem:secrets/{interface}@0.1.0" (instance
                    (export "secret" (type (eq $secret)))
                ))
            )"#
        );
        let metadata =
            extract_component_metadata_from_bytes(component.as_bytes(), false, false).await?;
        assert!(metadata.agent_types.is_empty());
    }
    Ok(())
}

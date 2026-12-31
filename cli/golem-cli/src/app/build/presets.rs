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

use crate::log::log_warn_action;
use crate::model::app::{Application, BuildPreset, Component};
use crate::model::app_raw::{BuiltinServer, Server};
use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::time::SystemTime;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BuiltArtifact {
    raw_bytes: u64,
    modified: SystemTime,
    presets: Vec<BuildPreset>,
    fast_presets: BTreeSet<String>,
}

fn record_path(application: &Application, component: &Component<'_>) -> PathBuf {
    application
        .absolute_temp_dir()
        .join("build-presets")
        .join(format!(
            "{}.json",
            blake3::hash(component.wasm().as_os_str().as_encoded_bytes()).to_hex()
        ))
}

async fn read(
    application: &Application,
    component: &Component<'_>,
) -> anyhow::Result<Option<BuiltArtifact>> {
    let path = record_path(application, component);
    let bytes = match tokio::fs::read(&path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to read {}", path.display()));
        }
    };
    let record: BuiltArtifact = serde_json::from_slice(&bytes)
        .with_context(|| format!("Invalid build preset record at {}", path.display()))?;
    let metadata = tokio::fs::metadata(component.wasm()).await?;
    Ok(
        (record.raw_bytes == metadata.len() && record.modified == metadata.modified()?)
            .then_some(record),
    )
}

/// Preserve the builder's selection when every build command skipped an unchanged artifact.
pub async fn record(application: &Application, component: &Component<'_>) -> anyhow::Result<()> {
    match read(application, component).await {
        Ok(Some(_)) => return Ok(()),
        Ok(None) => {}
        Err(error) => log_warn_action(
            "Ignoring",
            format!("Build preset record for {}: {error:#}", component.name()),
        ),
    }
    let metadata = tokio::fs::metadata(component.wasm()).await?;
    let record = BuiltArtifact {
        raw_bytes: metadata.len(),
        modified: metadata.modified()?,
        presets: component
            .applied_layers()
            .iter()
            .filter_map(|(layer, selection)| {
                selection.as_ref().map(|selection| BuildPreset {
                    layer: layer.to_string(),
                    selections: selection.split(", ").map(str::to_owned).collect(),
                })
            })
            .collect(),
        fast_presets: component.fast_presets().clone(),
    };
    let path = record_path(application, component);
    tokio::fs::create_dir_all(path.parent().unwrap()).await?;
    tokio::fs::write(&path, serde_json::to_vec(&record)?).await?;
    Ok(())
}

pub async fn warnings(application: &Application, server: Option<&Server>) -> Vec<String> {
    let mut warnings = Vec::new();
    if matches!(server, None | Some(Server::Builtin(BuiltinServer::Local))) {
        return warnings;
    }
    for name in application.component_names() {
        let component = application.component(name);
        match read(application, &component).await {
            Ok(Some(record)) if !record.fast_presets.is_empty() => warnings.push(
                format!("component {name} built with fast preset(s) {} to a non-local environment. Use a deployment preset for smaller components and faster startup.", record.fast_presets.into_iter().collect::<Vec<_>>().join(", ")),
            ),
            Ok(_) => {},
            Err(error) => log_warn_action("Ignoring", format!("Build preset record for {name}: {error:#}")),
        }
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::app::{ApplicationPreload, ComponentPresetSelector};
    use crate::model::app_raw;
    use std::path::Path;
    use test_r::test;

    fn application(root: &Path, preset: &str) -> Application {
        let raw =
            vec![app_raw::ApplicationWithSource::from_yaml_file(&root.join("golem.yaml")).unwrap()];
        let (preload, _, errors) = Application::preload_from_raw_apps(&raw).into_product();
        assert!(errors.is_empty(), "{errors:?}");
        let ApplicationPreload {
            application_name,
            environments,
            local_server,
            ..
        } = preload.unwrap();
        let (app, _, errors) = Application::from_raw_apps(
            root.to_path_buf(),
            application_name,
            environments,
            local_server,
            ComponentPresetSelector {
                environment: "local".parse().unwrap(),
                presets: vec![preset.parse().unwrap()],
            },
            raw,
        )
        .into_product();
        assert!(errors.is_empty(), "{errors:?}");
        app.unwrap()
    }

    #[test]
    async fn deploy_warnings_follow_the_artifact_builder_and_server_kind() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("golem.yaml"),
            r#"
app: build-presets
environments:
  local:
    server: local
components:
  app:main:
    componentWasm: component.wasm
    presets:
      quick: {}
      custom-dev:
        fast: true
"#,
        )
        .unwrap();
        let name = "app:main".parse().unwrap();
        let fast = application(dir.path(), "custom-dev");
        let quick = application(dir.path(), "quick");
        let cloud = Server::Builtin(BuiltinServer::Cloud);
        let custom: Server = serde_json::from_value(serde_json::json!({
            "url": "http://localhost:9000", "auth": {"staticToken": "test-token"}
        }))
        .unwrap();
        std::fs::write(fast.component(&name).wasm(), b"fast-built artifact").unwrap();
        record(&fast, &fast.component(&name)).await.unwrap();
        for server in [None, Some(&Server::Builtin(BuiltinServer::Local))] {
            assert!(warnings(&fast, server).await.is_empty());
        }
        for server in [&cloud, &custom] {
            let messages = warnings(&quick, Some(server)).await;
            assert_eq!(messages.len(), 1);
            assert!(messages[0].contains("app:main"));
            assert!(messages[0].contains("custom-dev"));
        }
        // An up-to-date build with a different selection must retain its builder.
        record(&quick, &quick.component(&name)).await.unwrap();
        assert!(warnings(&quick, Some(&cloud)).await[0].contains("custom-dev"));

        // Replacing the artifact invalidates the old record until the next successful build.
        std::fs::write(quick.component(&name).wasm(), b"unmarked quick artifact").unwrap();
        assert!(warnings(&quick, Some(&cloud)).await.is_empty());
        record(&quick, &quick.component(&name)).await.unwrap();
        assert!(warnings(&fast, Some(&cloud)).await.is_empty());

        std::fs::write(record_path(&fast, &fast.component(&name)), b"invalid json").unwrap();
        assert!(warnings(&fast, Some(&cloud)).await.is_empty());
        record(&fast, &fast.component(&name)).await.unwrap();
        assert_eq!(warnings(&fast, Some(&cloud)).await.len(), 1);
    }
}

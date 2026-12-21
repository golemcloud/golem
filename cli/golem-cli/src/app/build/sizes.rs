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

use crate::app::build::task_result_marker::{MeasureComponentSizeMarkerHash, TaskResultMarker};
use crate::fs;
use crate::log::log_warn_action;
use crate::model::app::{
    Application, BuildComponentSize, BuildPreset, BuildResult, BuildSizeReport,
};
use anyhow::Context;
use golem_common::model::component::ComponentName;
use golem_size_analysis::gzip::gzip_size;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io::{ErrorKind, Write};
use std::path::Path;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredSize {
    environment: String,
    component_name: ComponentName,
    preset: Vec<BuildPreset>,
    raw_bytes: u64,
}

#[derive(Serialize, Deserialize)]
struct MeasuredSize {
    raw_bytes: u64,
    gzip_bytes: u64,
}

fn measure(path: &Path, cache_dir: &Path, marker_dir: &Path) -> anyhow::Result<MeasuredSize> {
    let metadata = fs::metadata(path)?;
    let marker = TaskResultMarker::new(
        marker_dir,
        MeasureComponentSizeMarkerHash {
            path,
            len: metadata.len(),
            modified: metadata.modified()?,
        },
    )?;
    let cache = cache_dir.join(format!(
        "{}.json",
        blake3::hash(path.as_os_str().as_encoded_bytes()).to_hex()
    ));
    if marker.is_up_to_date() && cache.exists() {
        match serde_json::from_slice(&fs::read(&cache)?) {
            Ok(size) => return Ok(size),
            Err(error) => log_warn_action(
                "Ignoring",
                format!("Invalid build size cache at {}: {error}", cache.display()),
            ),
        }
    }
    marker.run(|| {
        let bytes = fs::read(path)?;
        let size = MeasuredSize {
            raw_bytes: bytes.len() as u64,
            gzip_bytes: gzip_size(&bytes),
        };
        fs::write(&cache, serde_json::to_vec(&size)?)?;
        Ok(size)
    })
}

/// Records only the artifacts of a fully successful explicit build command.
pub async fn record(
    application: &Application,
    completed: &BTreeSet<ComponentName>,
    report: BuildSizeReport,
) -> anyhow::Result<BuildResult> {
    let inputs = completed
        .iter()
        .map(|name| {
            let component = application.component(name);
            let preset = component
                .applied_layers()
                .iter()
                .filter(|(layer, _)| !layer.is_environment_preset())
                .filter_map(|(layer, selection)| {
                    selection.as_ref().map(|selection| BuildPreset {
                        layer: layer.to_string(),
                        selections: selection.split(", ").map(str::to_owned).collect(),
                    })
                })
                .collect::<Vec<_>>();
            (name.clone(), preset, component.wasm())
        })
        .collect::<Vec<_>>();
    let baseline = application.build_size_history();
    let cache_dir = application.build_size_cache_dir();
    let marker_dir = application
        .app_root_dir()
        .join(application.task_result_marker_dir());
    let environment = application.environment_name().to_string();

    tokio::task::spawn_blocking(move || {
        if inputs.is_empty() {
            return Ok(BuildResult {
                built: true,
                components: Vec::new(),
            });
        }
        let mut previous: Vec<StoredSize> = match std::fs::read(&baseline) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(history) => history,
                Err(error) => {
                    log_warn_action("Ignoring", format!("Invalid build size history at {}: {error}. Sizes will be reported as new.", baseline.display()));
                    Vec::new()
                }
            },
            Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Failed to read {}", baseline.display()));
            }
        };
        let mut components = Vec::with_capacity(inputs.len());
        for (component_name, preset, path) in inputs {
            let (raw_bytes, gzip_bytes) = (|| -> anyhow::Result<_> {
                match report {
                    BuildSizeReport::RawAndGzip => {
                        let size = measure(&path, &cache_dir, &marker_dir)?;
                        Ok((size.raw_bytes, Some(size.gzip_bytes)))
                    }
                    BuildSizeReport::Raw => {
                        let metadata = fs::metadata(&path)?;
                        anyhow::ensure!(metadata.is_file(), "Artifact is not a regular file");
                        Ok((metadata.len(), None))
                    }
                }
            })()
            .with_context(|| format!("Failed to measure {component_name} at {}", path.display()))?;
            let position = previous.iter().position(|entry| {
                entry.environment == environment
                    && entry.component_name == component_name
                    && entry.preset == preset
            });
            let delta_bytes = position
                .map(|position| {
                    i64::try_from(i128::from(raw_bytes) - i128::from(previous[position].raw_bytes))
                        .with_context(|| {
                            format!("Size change for {component_name} exceeds signed byte range")
                        })
                })
                .transpose()?;
            let row = BuildComponentSize {
                component_name,
                preset,
                raw_bytes,
                gzip_bytes,
                delta_bytes,
            };
            let stored = StoredSize {
                environment: environment.clone(),
                component_name: row.component_name.clone(),
                preset: row.preset.clone(),
                raw_bytes,
            };
            if let Some(position) = position {
                previous[position] = stored;
            } else {
                previous.push(stored);
            }
            components.push(row);
        }

        let directory = fs::parent_or_err(&baseline)?;
        fs::create_dir_all(directory)?;
        let mut temporary = tempfile::NamedTempFile::new_in(directory)
            .with_context(|| format!("Failed to prepare {}", baseline.display()))?;
        serde_json::to_writer(&mut temporary, &previous)
            .with_context(|| format!("Failed to write {}", baseline.display()))?;
        temporary.flush()?;
        temporary
            .persist(&baseline)
            .with_context(|| format!("Failed to replace {}", baseline.display()))?;
        Ok(BuildResult {
            built: true,
            components,
        })
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::app::{ApplicationPreload, ComponentPresetSelector};
    use crate::model::app_raw;
    use std::path::Path;
    use test_r::test;

    fn application(root: &Path, presets: &[&str]) -> Application {
        application_in_environment(root, presets, "local")
    }

    fn application_in_environment(root: &Path, presets: &[&str], environment: &str) -> Application {
        let manifest = root.join("golem.yaml");
        let raw = vec![app_raw::ApplicationWithSource::from_yaml_file(&manifest).unwrap()];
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
                environment: environment.parse().unwrap(),
                presets: presets.iter().map(|p| p.parse().unwrap()).collect(),
            },
            raw,
        )
        .into_product();
        assert!(errors.is_empty(), "{errors:?}");
        app.unwrap()
    }

    fn manifest(root: &Path) {
        std::fs::write(
            root.join("golem.yaml"),
            r#"
app: sizes
environments:
  local:
    server: local
componentTemplates:
  base:
    presets:
      app-env:local:
        componentWasm: wrong-intermediate.wasm
      optimized:
        default: true
        componentWasm: final-optimized.wasm
      quick:
        componentWasm: final-quick.wasm
components:
  app:zeta:
    templates: base
  app:alpha:
    templates: base
"#,
        )
        .unwrap();
    }

    fn names(values: &[&str]) -> BTreeSet<ComponentName> {
        values
            .iter()
            .map(|name| ComponentName((*name).to_owned()))
            .collect()
    }

    #[test]
    async fn build_sizes_preserve_preset_and_component_history() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        manifest(root);
        std::fs::write(root.join("final-optimized.wasm"), vec![42; 2000]).unwrap();
        std::fs::write(root.join("final-quick.wasm"), vec![13; 9000]).unwrap();
        let optimized = application(root, &[]);
        let quick = application(root, &["quick"]);
        let all = names(&["app:zeta", "app:alpha"]);
        let first = record(&optimized, &all, BuildSizeReport::Raw)
            .await
            .unwrap();
        assert_eq!(
            first
                .components
                .iter()
                .map(|r| r.component_name.as_str())
                .collect::<Vec<_>>(),
            ["app:alpha", "app:zeta"]
        );
        assert!(
            first
                .components
                .iter()
                .all(|r| r.delta_bytes.is_none() && r.raw_bytes == 2000)
        );
        assert_eq!(first.components[0].gzip_bytes, None);
        assert_eq!(
            first.components[0].preset,
            vec![BuildPreset {
                layer: "template:base:custom-presets".into(),
                selections: vec!["optimized".into()]
            }]
        );
        let text = first.render();
        assert!(text.contains("Built 2 components (preset: optimized)"));
        assert!(text.contains("2 KB"));
        assert!(text.contains("new"));
        assert!(
            record(&optimized, &all, BuildSizeReport::Raw)
                .await
                .unwrap()
                .components
                .iter()
                .all(|r| r.delta_bytes == Some(0))
        );
        assert!(
            record(&quick, &all, BuildSizeReport::Raw)
                .await
                .unwrap()
                .components
                .iter()
                .all(|r| r.delta_bytes.is_none())
        );
        std::fs::write(root.join("final-optimized.wasm"), vec![42; 3000]).unwrap();
        let alpha = names(&["app:alpha"]);
        assert_eq!(
            record(&optimized, &alpha, BuildSizeReport::Raw)
                .await
                .unwrap()
                .components[0]
                .delta_bytes,
            Some(1000)
        );
        assert_eq!(
            record(&optimized, &names(&["app:zeta"]), BuildSizeReport::Raw)
                .await
                .unwrap()
                .components[0]
                .delta_bytes,
            Some(1000)
        );
        assert!(
            record(&quick, &alpha, BuildSizeReport::Raw)
                .await
                .unwrap()
                .components[0]
                .delta_bytes
                == Some(0)
        );
        std::fs::write(root.join("final-optimized.wasm"), vec![42; 999]).unwrap();
        let reduced = record(&optimized, &alpha, BuildSizeReport::Raw)
            .await
            .unwrap();
        assert_eq!(reduced.components[0].delta_bytes, Some(-2001));
        assert!(reduced.render().contains("-2"));
        let yaml = std::fs::read_to_string(root.join("golem.yaml"))
            .unwrap()
            .replace("app:alpha:", "app:renamed:");
        std::fs::write(root.join("golem.yaml"), yaml).unwrap();
        let renamed = record(
            &application(root, &[]),
            &names(&["app:renamed"]),
            BuildSizeReport::Raw,
        )
        .await
        .unwrap();
        assert_eq!(renamed.components[0].delta_bytes, None);
    }

    #[test]
    async fn build_sizes_cache_measurements_without_caching_deltas() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        manifest(root);
        let path = root.join("final-optimized.wasm");
        let original: Vec<u8> = (0..4096).map(|n| (n % 251) as u8).collect();
        std::fs::write(&path, &original).unwrap();
        let app = application(root, &[]);
        let alpha = names(&["app:alpha"]);
        let raw = record(&app, &alpha, BuildSizeReport::Raw).await.unwrap();
        assert_eq!(raw.components[0].raw_bytes, 4096);
        assert_eq!(raw.components[0].gzip_bytes, None);
        assert_eq!(raw.components[0].delta_bytes, None);
        assert!(serde_json::to_value(&raw).unwrap()["components"][0]["gzipBytes"].is_null());
        assert!(!raw.render().lines().nth(1).unwrap().contains('('));
        assert!(!app.build_size_cache_dir().exists());
        assert!(!root.join(app.task_result_marker_dir()).exists());
        let first = record(&app, &alpha, BuildSizeReport::RawAndGzip)
            .await
            .unwrap();
        assert_eq!(first.components[0].gzip_bytes, Some(gzip_size(&original)));
        assert_eq!(first.components[0].delta_bytes, Some(0));
        assert!(first.render().lines().nth(1).unwrap().contains('('));
        assert_eq!(
            record(&app, &alpha, BuildSizeReport::Raw)
                .await
                .unwrap()
                .components[0]
                .gzip_bytes,
            None
        );
        let cache = std::fs::read_dir(app.build_size_cache_dir())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        std::fs::File::options()
            .write(true)
            .open(&cache)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
            .unwrap();
        let cache_modified = std::fs::metadata(&cache).unwrap().modified().unwrap();
        let cached = record(&app, &alpha, BuildSizeReport::RawAndGzip)
            .await
            .unwrap();
        assert_eq!(cached.components[0].raw_bytes, 4096);
        assert_eq!(
            cached.components[0].gzip_bytes,
            first.components[0].gzip_bytes
        );
        assert_eq!(cached.components[0].delta_bytes, Some(0));
        assert_eq!(
            std::fs::metadata(&cache).unwrap().modified().unwrap(),
            cache_modified
        );

        // A changed artifact of the same length must invalidate its gzip measurement,
        // including when its modification time moves backwards.
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(&path, vec![42; 4096]).unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(modified - std::time::Duration::from_secs(60))
            .unwrap();
        let changed = record(&app, &alpha, BuildSizeReport::RawAndGzip)
            .await
            .unwrap();
        assert_eq!(changed.components[0].raw_bytes, 4096);
        assert_eq!(
            changed.components[0].gzip_bytes,
            Some(gzip_size(&vec![42; 4096]))
        );
        assert_ne!(
            changed.components[0].gzip_bytes,
            first.components[0].gzip_bytes
        );
        assert_eq!(changed.components[0].delta_bytes, Some(0));

        // Length also invalidates the measurement if the timestamp is preserved.
        let modified = file.metadata().unwrap().modified().unwrap();
        std::fs::write(&path, vec![42; 5096]).unwrap();
        file.set_modified(modified).unwrap();
        assert_eq!(
            record(&app, &alpha, BuildSizeReport::Raw)
                .await
                .unwrap()
                .components[0]
                .delta_bytes,
            Some(1000)
        );
        assert_eq!(
            record(&app, &alpha, BuildSizeReport::RawAndGzip)
                .await
                .unwrap()
                .components[0]
                .delta_bytes,
            Some(0)
        );
        std::fs::remove_file(app.build_size_history()).unwrap();
        assert_eq!(
            record(&app, &alpha, BuildSizeReport::RawAndGzip)
                .await
                .unwrap()
                .components[0]
                .delta_bytes,
            None
        );
        for invalid in [Some(b"invalid cache".as_slice()), None] {
            match invalid {
                Some(bytes) => std::fs::write(&cache, bytes).unwrap(),
                None => std::fs::remove_file(&cache).unwrap(),
            }
            let recovered = record(&app, &alpha, BuildSizeReport::RawAndGzip)
                .await
                .unwrap();
            assert_eq!(recovered.components[0].raw_bytes, 5096);
            assert_eq!(
                recovered.components[0].gzip_bytes,
                Some(gzip_size(&vec![42; 5096]))
            );
            assert_eq!(recovered.components[0].delta_bytes, Some(0));
        }
    }

    #[test]
    async fn build_sizes_failures_and_partial_steps_leave_history_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        manifest(root);
        let manifest_path = root.join("golem.yaml");
        let yaml = std::fs::read_to_string(&manifest_path).unwrap().replace(
            "  app:zeta:\n    templates: base",
            "  app:zeta:\n    templates: base\n    componentWasm: zeta.wasm",
        );
        std::fs::write(&manifest_path, yaml).unwrap();
        std::fs::write(root.join("final-optimized.wasm"), [1, 2, 3]).unwrap();
        std::fs::write(root.join("zeta.wasm"), [4, 5]).unwrap();
        let app = application(root, &[]);
        let all = names(&["app:alpha", "app:zeta"]);
        record(&app, &all, BuildSizeReport::Raw).await.unwrap();
        let baseline = app.build_size_history();
        let original = std::fs::read(&baseline).unwrap();
        std::fs::write(root.join("final-optimized.wasm"), [1, 2, 3, 4]).unwrap();
        std::fs::remove_file(root.join("zeta.wasm")).unwrap();
        assert!(record(&app, &all, BuildSizeReport::Raw).await.is_err());
        assert_eq!(std::fs::read(&baseline).unwrap(), original);
        std::fs::create_dir(root.join("zeta.wasm")).unwrap();
        assert!(record(&app, &all, BuildSizeReport::Raw).await.is_err());
        assert_eq!(std::fs::read(&baseline).unwrap(), original);
        assert!(
            record(&app, &BTreeSet::new(), BuildSizeReport::Raw)
                .await
                .unwrap()
                .render()
                .is_empty()
        );
        assert_eq!(std::fs::read(&baseline).unwrap(), original);
        std::fs::write(&baseline, b"corrupt history").unwrap();
        assert!(record(&app, &all, BuildSizeReport::Raw).await.is_err());
        assert_eq!(std::fs::read(&baseline).unwrap(), b"corrupt history");
    }

    #[test]
    async fn build_sizes_recover_invalid_history() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        manifest(root);
        std::fs::write(root.join("final-optimized.wasm"), [1, 2, 3]).unwrap();
        let app = application(root, &[]);
        let alpha = names(&["app:alpha"]);
        record(&app, &alpha, BuildSizeReport::Raw).await.unwrap();
        let baseline = app.build_size_history();
        for invalid in ["invalid JSON", r#"[{"componentName":"app:alpha"}]"#] {
            std::fs::write(&baseline, invalid).unwrap();
            assert_eq!(
                record(&app, &alpha, BuildSizeReport::Raw)
                    .await
                    .unwrap()
                    .components[0]
                    .delta_bytes,
                None
            );
            assert_eq!(
                record(&app, &alpha, BuildSizeReport::Raw)
                    .await
                    .unwrap()
                    .components[0]
                    .delta_bytes,
                Some(0)
            );
        }
        std::fs::remove_file(&baseline).unwrap();
        std::fs::create_dir(&baseline).unwrap();
        assert!(record(&app, &alpha, BuildSizeReport::Raw).await.is_err());
    }

    #[test]
    async fn build_sizes_isolate_environments() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(
            root.join("golem.yaml"),
            r#"
app: sizes
environments:
  local:
    server: local
  prod:
    server: local
components:
  app:alpha:
    componentWasm: local.wasm
    presets:
      app-env:prod:
        componentWasm: prod.wasm
"#,
        )
        .unwrap();
        std::fs::write(root.join("local.wasm"), vec![1; 5000]).unwrap();
        std::fs::write(root.join("prod.wasm"), vec![2; 1000]).unwrap();
        let local = application_in_environment(root, &[], "local");
        let prod = application_in_environment(root, &[], "prod");
        let alpha = names(&["app:alpha"]);
        assert_eq!(
            record(&local, &alpha, BuildSizeReport::Raw)
                .await
                .unwrap()
                .components[0]
                .delta_bytes,
            None
        );
        let first_prod = record(&prod, &alpha, BuildSizeReport::Raw).await.unwrap();
        assert_eq!(first_prod.components[0].raw_bytes, 1000);
        assert_eq!(first_prod.components[0].delta_bytes, None);
        assert!(first_prod.components[0].preset.is_empty());
        std::fs::write(root.join("local.wasm"), vec![1; 6000]).unwrap();
        assert_eq!(
            record(&local, &alpha, BuildSizeReport::Raw)
                .await
                .unwrap()
                .components[0]
                .delta_bytes,
            Some(1000)
        );
        assert_eq!(
            record(&prod, &alpha, BuildSizeReport::Raw)
                .await
                .unwrap()
                .components[0]
                .delta_bytes,
            Some(0)
        );
    }

    #[test]
    async fn build_sizes_display_mixed_and_no_presets() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(
            root.join("golem.yaml"),
            r#"
app: sizes
environments:
  local:
    server: local
components:
  app:plain:
    componentWasm: plain.wasm
  app:custom:
    presets:
      optimized:
        componentWasm: custom.wasm
"#,
        )
        .unwrap();
        std::fs::write(root.join("plain.wasm"), vec![0; 999]).unwrap();
        std::fs::write(root.join("custom.wasm"), vec![0; 1000]).unwrap();
        let app = application(root, &[]);
        let result = record(
            &app,
            &names(&["app:plain", "app:custom"]),
            BuildSizeReport::Raw,
        )
        .await
        .unwrap();
        let text = result.render();
        assert!(text.starts_with("Built 2 components (preset: mixed)"));
        assert!(text.contains("app:custom (preset: optimized)  1 KB"));
        assert!(text.contains("app:plain (preset: none)  999 B"));
        assert!(text.find("app:custom").unwrap() < text.find("app:plain").unwrap());
        let plain = record(&app, &names(&["app:plain"]), BuildSizeReport::Raw)
            .await
            .unwrap();
        assert!(plain.components[0].preset.is_empty());
        assert!(
            plain
                .render()
                .starts_with("Built 1 component (preset: none)")
        );
    }

    #[test]
    async fn build_sizes_multiple_presets_keep_application_order() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        manifest(root);
        std::fs::write(root.join("final-optimized.wasm"), vec![0; 1_000_000]).unwrap();
        std::fs::write(root.join("final-quick.wasm"), [1, 2, 3]).unwrap();
        let alpha = names(&["app:alpha"]);
        for presets in [["quick", "optimized"], ["optimized", "quick"]] {
            let app = application(root, &presets);
            let result = record(&app, &alpha, BuildSizeReport::Raw).await.unwrap();
            assert!(result.components[0].delta_bytes.is_none());
            assert_eq!(result.components[0].preset[0].selections, presets);
            let expected = if presets[1] == "optimized" {
                1_000_000
            } else {
                3
            };
            assert_eq!(result.components[0].raw_bytes, expected);
        }
        let result = record(
            &application(root, &["optimized"]),
            &alpha,
            BuildSizeReport::Raw,
        )
        .await
        .unwrap();
        assert_eq!(result.components[0].preset[0].selections, ["optimized"]);
        assert!(result.render().contains("1 MB"));
    }

    #[test]
    async fn build_sizes_same_preset_on_independent_components_is_not_mixed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(
            root.join("golem.yaml"),
            r#"
app: sizes
environments:
  local:
    server: local
components:
  app:alpha:
    presets:
      optimized:
        componentWasm: alpha.wasm
  app:zeta:
    presets:
      optimized:
        componentWasm: zeta.wasm
"#,
        )
        .unwrap();
        std::fs::write(root.join("alpha.wasm"), [1, 2, 3]).unwrap();
        std::fs::write(root.join("zeta.wasm"), [4, 5, 6]).unwrap();
        let app = application(root, &["optimized"]);
        let result = record(
            &app,
            &names(&["app:alpha", "app:zeta"]),
            BuildSizeReport::Raw,
        )
        .await
        .unwrap();
        assert!(
            result
                .components
                .iter()
                .all(|row| { row.preset.len() == 1 && row.preset[0].selections == ["optimized"] })
        );
        let text = result.render();
        assert!(
            text.starts_with("Built 2 components (preset: optimized)"),
            "Both components use optimized, but the summary says: {text}"
        );
    }
}

// Copyright 2024-2026 Golem Cloud
// SPDX-License-Identifier: LicenseRef-Golem-Source-License-1.1

use super::{LocalEffects, PackageInspection};
use crate::app::build::task_result_marker::TaskResultMarker;
use anyhow::ensure;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

const MAX_PREPARATION_OUTPUTS: usize = 16_384;
const OUTPUT_INVENTORY: &str = "package-outputs.json";

fn check_output_paths<'a>(paths: impl Iterator<Item = &'a Path>) -> anyhow::Result<()> {
    let mut outputs = BTreeSet::from([Path::new("package-manifest.json")]);
    for path in paths {
        for ancestor in path
            .ancestors()
            .take_while(|path| !path.as_os_str().is_empty())
        {
            outputs.insert(ancestor);
            ensure!(
                outputs.len() <= MAX_PREPARATION_OUTPUTS,
                "Package output inventory limit exceeded"
            );
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct OutputMetadata {
    size: Option<u64>,
    modified: Option<SystemTime>,
}

fn output_inventory(root: &Path) -> anyhow::Result<BTreeMap<PathBuf, OutputMetadata>> {
    ensure!(
        fs::symlink_metadata(root)?.is_dir(),
        "Invalid package output directory"
    );
    let mut outputs = BTreeMap::new();
    for entry in walkdir::WalkDir::new(root).min_depth(1).follow_links(false) {
        let entry = entry?;
        let relative = entry.path().strip_prefix(root)?;
        if relative == Path::new(OUTPUT_INVENTORY) {
            continue;
        }
        ensure!(
            outputs.len() < MAX_PREPARATION_OUTPUTS,
            "Package output inventory limit exceeded"
        );
        let metadata = entry.path().symlink_metadata()?;
        ensure!(
            metadata.is_file() || metadata.is_dir(),
            "Package output is not a regular file or directory: {}",
            entry.path().display()
        );
        outputs.insert(
            relative.to_path_buf(),
            OutputMetadata {
                size: metadata.is_file().then_some(metadata.len()),
                modified: if metadata.is_file() {
                    Some(metadata.modified()?)
                } else {
                    None
                },
            },
        );
    }
    Ok(outputs)
}

/// A read-only package inventory, separate from component recipes and their execution.
#[derive(Clone, Debug)]
pub(crate) struct PackagePreparation {
    inspection: PackageInspection,
    identity: String,
    root: PathBuf,
    cleanup: BTreeSet<PathBuf>,
    manifest: PathBuf,
    manifest_inputs: serde_json::Value,
    app_root: PathBuf,
    cache_root: PathBuf,
}

pub(crate) struct PreparedPackages;

impl PackagePreparation {
    pub fn inspection(&self) -> &PackageInspection {
        &self.inspection
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub async fn inspect(
        app_root: &Path,
        cache_root: PathBuf,
        manifest: &Path,
        pins: &super::Pins,
        lock: &super::Pins,
        selected_tools: &std::collections::BTreeMap<String, Vec<golem_package::ToolSelection>>,
    ) -> anyhow::Result<Self> {
        let mut effects = LocalEffects::new(app_root, cache_root.clone());
        let inspection = golem_package::inspect(pins, lock, selected_tools, &mut effects).await?;
        let identity = inspection.identity()?;
        let manifest_inputs = Self::read_manifest_inputs(manifest)?;
        let parent = crate::model::app::Application::package_preparation_dir(app_root);
        let root = parent.join(format!(
            "root-{}",
            identity.strip_prefix("sha256:").expect("SHA-256 identity")
        ));
        for path in [
            parent.parent().expect("temporary directory"),
            &parent,
            &root,
        ] {
            match fs::symlink_metadata(path) {
                Ok(metadata) => ensure!(
                    metadata.is_dir(),
                    "Invalid package output directory {}",
                    path.display()
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
            }
        }
        let mut cleanup = BTreeSet::new();
        match fs::read_dir(&parent) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry?;
                    if entry.file_name().as_encoded_bytes().starts_with(b"root-")
                        && entry.file_type()?.is_dir()
                        && entry.path() != root
                    {
                        ensure!(
                            cleanup.len() < MAX_PREPARATION_OUTPUTS,
                            "Package cleanup candidate limit exceeded"
                        );
                        cleanup.insert(entry.path());
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        check_output_paths(inspection.assets().keys().map(PathBuf::as_path))?;
        ensure!(
            serde_json::to_vec(inspection.declarations())?.len() as u64 <= super::MAX_PACKAGE_BYTES,
            "Package declaration snapshot limit exceeded"
        );
        Ok(Self {
            inspection,
            identity,
            root,
            cleanup,
            manifest: manifest.into(),
            manifest_inputs,
            app_root: app_root.into(),
            cache_root,
        })
    }

    pub fn manifest(&self) -> PathBuf {
        self.root.join("package-manifest.json")
    }

    pub fn inputs(&self) -> Vec<PathBuf> {
        let mut inputs = BTreeSet::from([self.app_root.join("golem.lock"), self.manifest.clone()]);
        for pin in self.inspection.pins().values() {
            if let super::PackageSource::File(path) = super::PackageSource::parse(&pin.source) {
                inputs.insert(self.app_root.join(path));
            }
            inputs.insert(
                self.cache_root
                    .join(pin.digest.strip_prefix("sha256:").expect("checked pin")),
            );
        }
        inputs.into_iter().collect()
    }

    pub fn outputs(&self) -> Vec<PathBuf> {
        let mut outputs = vec![self.root.clone(), self.manifest()];
        outputs.extend(
            self.inspection
                .assets()
                .keys()
                .map(|path| self.root.join(path)),
        );
        outputs.extend(self.inspection.pins().values().map(|pin| {
            self.cache_root
                .join(pin.digest.strip_prefix("sha256:").expect("checked pin"))
        }));
        outputs
    }

    pub fn log(&self) {
        tracing::debug!(identity = %self.identity, inputs = ?self.inputs(), outputs = ?self.outputs(), cleanup = ?self.cleanup, "Inspected package preparation");
    }

    pub fn validate_inputs(&self) -> anyhow::Result<()> {
        ensure!(
            Self::read_manifest_inputs(&self.manifest)? == self.manifest_inputs,
            "Package manifest input changed; reload the project before execution"
        );
        let lock = super::load_lock(&self.app_root)?;
        golem_package::check_lock(self.inspection.pins(), &lock)?;
        Ok(())
    }

    fn read_manifest_inputs(manifest: &Path) -> anyhow::Result<serde_json::Value> {
        let mut application: crate::model::app_raw::Application =
            serde_yaml::from_slice(&super::read_regular(manifest, super::MAX_PACKAGE_BYTES)?)?;
        let tools = application
            .tools
            .extract_package_tools()
            .collect::<BTreeMap<_, _>>();
        Ok(serde_json::json!({"packages": application.packages, "tools": tools}))
    }

    pub async fn execute(
        &self,
        cancellation: &tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<(Arc<PreparedPackages>, bool)> {
        self.validate_inputs()?;
        let parent = self.root.parent().expect("unpack parent");
        for path in [parent.parent().expect("temporary directory"), parent] {
            match fs::create_dir(path) {
                Ok(()) => (),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    ensure!(
                        fs::symlink_metadata(path)?.is_dir(),
                        "Invalid package output directory {}",
                        path.display()
                    );
                }
                Err(error) => return Err(error.into()),
            }
        }
        let reused = self.root.exists() && self.verify_outputs().is_ok();
        if self.root.exists() && !reused {
            fs::remove_dir_all(&self.root)?;
        }
        for root in &self.cleanup {
            if root.try_exists()? {
                fs::remove_dir_all(root)?;
            }
        }
        if !reused {
            self.result_marker()?
                .run_async(async || {
                    fs::create_dir(&self.root)?;
                    let mut effects = LocalEffects::new(&self.app_root, self.cache_root.clone())
                        .with_cancellation(cancellation);
                    golem_package::materialize(&self.inspection, &self.root, &mut effects).await?;
                    File::create_new(self.manifest())?
                        .write_all(&serde_json::to_vec(self.inspection.declarations())?)?;
                    File::create_new(self.root.join(OUTPUT_INVENTORY))?
                        .write_all(&serde_json::to_vec(&output_inventory(&self.root)?)?)?;
                    Ok(())
                })
                .await?;
        } else {
            let mut effects = LocalEffects::new(&self.app_root, self.cache_root.clone())
                .with_cancellation(cancellation);
            golem_package::populate_cache(&self.inspection, &mut effects).await?;
        }
        Ok((Arc::new(PreparedPackages), reused))
    }

    fn result_marker(&self) -> anyhow::Result<TaskResultMarker> {
        TaskResultMarker::new(
            &crate::model::app::Application::task_result_marker_dir_for(&self.app_root),
            self,
        )
    }

    pub fn verify_outputs(&self) -> anyhow::Result<()> {
        ensure!(
            self.result_marker()?.is_up_to_date(),
            "Package outputs are incomplete or changed"
        );
        let expected: BTreeMap<PathBuf, OutputMetadata> = serde_json::from_slice(
            &super::read_regular(&self.root.join(OUTPUT_INVENTORY), super::MAX_PACKAGE_BYTES)?,
        )?;
        ensure!(
            !expected.is_empty() && output_inventory(&self.root)? == expected,
            "Package outputs are incomplete or changed"
        );
        for (path, asset) in self.inspection.assets() {
            if let golem_package::PackageAsset::File { digest, size, .. } = asset {
                let mut file = File::open(self.root.join(path))?;
                let mut hasher = Sha256::new();
                let bytes = std::io::copy(&mut file, &mut hasher)?;
                ensure!(
                    bytes == *size && format!("sha256:{:x}", hasher.finalize()) == *digest,
                    "Package output content changed: {}",
                    path.display()
                );
            }
        }
        ensure!(
            super::read_regular(&self.manifest(), super::MAX_PACKAGE_BYTES)?
                == serde_json::to_vec(self.inspection.declarations())?,
            "Package manifest output changed"
        );
        Ok(())
    }
}

impl crate::app::build::task_result_marker::TaskResultMarkerHashSource for &PackagePreparation {
    fn kind() -> &'static str {
        "PackagePreparation"
    }

    fn id(&self) -> anyhow::Result<Option<String>> {
        Ok(Some(self.identity.clone()))
    }

    fn source(
        &self,
    ) -> anyhow::Result<crate::app::build::task_result_marker::TaskResultMarkerHashSourceKind> {
        Ok(
            crate::app::build::task_result_marker::TaskResultMarkerHashSourceKind::HashFromString(
                serde_json::to_string(&(
                    &self.identity,
                    &self.manifest_inputs,
                    &self.root,
                    &self.cache_root,
                ))?,
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    fn projected_outputs_count_shared_ancestors_once_at_the_limit() {
        let mut paths = (0..MAX_PREPARATION_OUTPUTS - 2)
            .map(|index| PathBuf::from(format!("shared/{index}")))
            .collect::<Vec<_>>();
        check_output_paths(paths.iter().map(PathBuf::as_path)).unwrap();
        paths.push(PathBuf::from("shared/extra"));
        assert!(check_output_paths(paths.iter().map(PathBuf::as_path)).is_err());
        check_output_paths(std::iter::empty()).unwrap();
    }

    #[test]
    async fn package_preparation_repairs_damage_and_interrupted_completion() {
        let directory = tempfile::tempdir().unwrap();
        let manifest = directory.path().join("application.yaml");
        fs::write(&manifest, "app: recovery\n").unwrap();
        let preparation = PackagePreparation::inspect(
            directory.path(),
            directory.path().join("cache"),
            &manifest,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
        )
        .await
        .unwrap();
        let cancellation = tokio_util::sync::CancellationToken::new();
        assert!(!preparation.execute(&cancellation).await.unwrap().1);
        let original = fs::read(preparation.manifest()).unwrap();
        assert!(preparation.execute(&cancellation).await.unwrap().1);

        for damage in [
            "modified",
            "preserved-metadata",
            "metadata",
            "extra",
            "missing",
        ] {
            match damage {
                "modified" => fs::write(preparation.manifest(), b"modified").unwrap(),
                "preserved-metadata" => {
                    let modified = fs::metadata(preparation.manifest())
                        .unwrap()
                        .modified()
                        .unwrap();
                    let mut changed = original.clone();
                    changed[0] ^= 1;
                    fs::write(preparation.manifest(), changed).unwrap();
                    File::options()
                        .write(true)
                        .open(preparation.manifest())
                        .unwrap()
                        .set_modified(modified)
                        .unwrap();
                }
                "metadata" => {
                    let file = File::options()
                        .write(true)
                        .open(preparation.manifest())
                        .unwrap();
                    file.set_modified(
                        file.metadata().unwrap().modified().unwrap()
                            + std::time::Duration::from_secs(1),
                    )
                    .unwrap();
                }
                "extra" => fs::write(preparation.root.join("unexpected"), b"extra").unwrap(),
                _ => fs::remove_file(preparation.manifest()).unwrap(),
            }
            assert!(preparation.verify_outputs().is_err());
            assert!(!preparation.execute(&cancellation).await.unwrap().1);
            assert_eq!(fs::read(preparation.manifest()).unwrap(), original);
            assert!(preparation.verify_outputs().is_ok());
        }

        let mut interrupted =
            Box::pin(preparation.result_marker().unwrap().run_async(async || {
                fs::write(
                    preparation.root.join(OUTPUT_INVENTORY),
                    serde_json::to_vec(&output_inventory(&preparation.root)?)?,
                )?;
                std::future::pending::<anyhow::Result<()>>().await
            }));
        assert!(
            std::future::Future::poll(
                interrupted.as_mut(),
                &mut std::task::Context::from_waker(std::task::Waker::noop())
            )
            .is_pending()
        );
        drop(interrupted);
        assert!(preparation.verify_outputs().is_err());
        assert!(!preparation.execute(&cancellation).await.unwrap().1);
        assert!(preparation.execute(&cancellation).await.unwrap().1);
    }

    #[test]
    fn output_inventory_tracks_extracted_files_without_source_timestamp_ordering() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let file = root.join("nested/asset");
        fs::create_dir(file.parent().unwrap()).unwrap();
        fs::write(&file, b"original").unwrap();
        File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1))
            .unwrap();
        let expected = output_inventory(root).unwrap();
        fs::write(root.join(OUTPUT_INVENTORY), b"private snapshot").unwrap();
        assert_eq!(output_inventory(root).unwrap(), expected);
        fs::write(&file, b"modified content").unwrap();
        assert_ne!(output_inventory(root).unwrap(), expected);
        fs::remove_file(&file).unwrap();
        assert_ne!(output_inventory(root).unwrap(), expected);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root, &file).unwrap();
            assert!(output_inventory(root).is_err());
        }
    }
}

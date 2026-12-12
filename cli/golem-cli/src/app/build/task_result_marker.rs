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

use crate::app::build::task_result_marker::TaskResultMarkerHashSourceKind::{Hash, HashFromString};
use crate::bridge_gen::BridgeMode;
use crate::fs;
use crate::log::log_warn_action;
use crate::model::app::BridgeSdkTargetSource;
use crate::model::app_raw;
use crate::model::app_raw::{
    GenerateQuickJSCrate, GenerateQuickJSDTS, InjectToPrebuiltQuickJs, PreinitializeJs,
};
use crate::model::language::GuestLanguage;
use anyhow::{Context, anyhow, bail};
use golem_common::model::agent::AgentTypeName;
use golem_common::model::component::{ComponentName, ComponentRevision};
use golem_common::model::environment::EnvironmentId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub enum TaskResultMarkerHashSourceKind {
    // The string will be hashed
    HashFromString(String),
    // The string will be used as the hash, expected to be in hex format
    Hash(String),
}

pub trait TaskResultMarkerHashSource {
    fn kind() -> &'static str;

    /// The hashed value of id will be used as the task result marker filename.
    ///
    /// If id() returns None, then the source will be used as id.
    ///
    /// Specifying the id is optional when the complete input identifies the task.
    /// Tasks that overwrite shared outputs need an identity independent of mutable inputs.
    ///
    /// The main difference between id and source is that it should not include
    /// generic "task properties", only ids for the task. E.g.: the hash_input for rpc linking
    /// should contain all the main and dependency component names and types, while the id should
    /// only contain the main component name which the dependencies are linked into.
    fn id(&self) -> anyhow::Result<Option<String>>;

    /// The source will be used for calculating the hash value for the task result marker.
    /// It should contain all the properties of the task which should trigger re-runs.
    /// Note that currently we usually do not include file sources in these, as for those
    /// we use mod-time based checks together with task markers.
    fn source(&self) -> anyhow::Result<TaskResultMarkerHashSourceKind>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskResult {
    // NOTE: kind is optional, only used for debugging
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    // NOTE: id is optional, only used for debugging
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    // NOTE: hash_input is optional, only used for debugging
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash_input: Option<String>,

    pub cli_version: String,
    pub hash_hex: String,
    pub success: bool,
    outputs: BTreeMap<PathBuf, OutputMetadata>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OutputMetadata {
    size: Option<u64>,
    modified: Option<SystemTime>,
}

fn output_inventory(root: &Path) -> anyhow::Result<BTreeMap<PathBuf, OutputMetadata>> {
    anyhow::ensure!(
        std::fs::symlink_metadata(root)?.is_dir(),
        "Invalid task output directory"
    );
    let mut outputs = BTreeMap::new();
    for entry in walkdir::WalkDir::new(root).min_depth(1).follow_links(false) {
        let entry = entry?;
        anyhow::ensure!(
            outputs.len() < 16_384,
            "Task output inventory limit exceeded"
        );
        let metadata = entry.path().symlink_metadata()?;
        anyhow::ensure!(
            metadata.is_file() || metadata.is_dir(),
            "Task output is not a regular file or directory: {}",
            entry.path().display()
        );
        outputs.insert(
            entry.path().strip_prefix(root)?.to_path_buf(),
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

#[derive(Serialize)]
pub struct ResolvedExternalCommandMarkerHash<'a> {
    pub build_dir: &'a Path,
    pub command: &'a app_raw::ExternalCommand,
    pub npm_dependencies: Option<(String, Option<String>)>,
}

#[derive(Serialize)]
pub struct NpmInstallDepsMarkerHash<'a> {
    pub package_json_hash: &'a str,
    pub package_lock_hash: Option<&'a str>,
}

impl TaskResultMarkerHashSource for NpmInstallDepsMarkerHash<'_> {
    fn kind() -> &'static str {
        "NpmInstallDepsMarkerHash"
    }

    fn id(&self) -> anyhow::Result<Option<String>> {
        Ok(Some("npm-install-deps".to_string()))
    }

    fn source(&self) -> anyhow::Result<TaskResultMarkerHashSourceKind> {
        Ok(HashFromString(serde_json::to_string(self)?))
    }
}

#[derive(Serialize)]
pub struct MoonSyncDepsMarkerHash<'a> {
    pub moon_module_root: &'a Path,
    pub inputs_hash: &'a str,
}

impl TaskResultMarkerHashSource for MoonSyncDepsMarkerHash<'_> {
    fn kind() -> &'static str {
        "MoonSyncDepsMarkerHash"
    }

    fn id(&self) -> anyhow::Result<Option<String>> {
        Ok(Some(format!(
            "moon-sync-deps:{}",
            self.moon_module_root.display()
        )))
    }

    fn source(&self) -> anyhow::Result<TaskResultMarkerHashSourceKind> {
        Ok(HashFromString(serde_json::to_string(self)?))
    }
}

#[derive(Serialize)]
pub struct GoModDepsMarkerHash<'a> {
    pub go_module_root: &'a Path,
    pub go_mod_hash: &'a str,
    pub go_sum_hash: Option<&'a str>,
    pub inputs_hash: &'a str,
}

impl TaskResultMarkerHashSource for GoModDepsMarkerHash<'_> {
    fn kind() -> &'static str {
        "GoModDepsMarkerHash"
    }

    fn id(&self) -> anyhow::Result<Option<String>> {
        Ok(Some(format!(
            "go-mod-deps:{}",
            self.go_module_root.display()
        )))
    }

    fn source(&self) -> anyhow::Result<TaskResultMarkerHashSourceKind> {
        Ok(HashFromString(serde_json::to_string(self)?))
    }
}

impl TaskResultMarkerHashSource for ResolvedExternalCommandMarkerHash<'_> {
    fn kind() -> &'static str {
        "ResolvedExternalCommandMarkerHash"
    }

    fn id(&self) -> anyhow::Result<Option<String>> {
        let targets = self
            .command
            .targets
            .iter()
            .map(|target| {
                fs::absolute_lexical_path_from_base_dir(Path::new(target), self.build_dir)
            })
            .collect::<std::collections::BTreeSet<_>>();
        Ok(Some(serde_json::to_string(&targets)?))
    }

    fn source(&self) -> anyhow::Result<TaskResultMarkerHashSourceKind> {
        Ok(HashFromString(serde_json::to_string(self)?))
    }
}

#[derive(Serialize)]
pub struct GenerateQuickJSCrateCommandMarkerHash<'a> {
    pub build_dir: &'a Path,
    pub command: &'a GenerateQuickJSCrate,
}

impl TaskResultMarkerHashSource for GenerateQuickJSCrateCommandMarkerHash<'_> {
    fn kind() -> &'static str {
        "GenerateQuickJSCrateCommandMarkerHash"
    }

    fn id(&self) -> anyhow::Result<Option<String>> {
        Ok(Some(serde_json::to_string(
            &fs::absolute_lexical_path_from_base_dir(
                Path::new(&self.command.generate_quickjs_crate),
                self.build_dir,
            ),
        )?))
    }

    fn source(&self) -> anyhow::Result<TaskResultMarkerHashSourceKind> {
        Ok(HashFromString(serde_json::to_string(self)?))
    }
}

#[derive(Serialize)]
pub struct GenerateQuickJSDTSCommandMarkerHash<'a> {
    pub build_dir: &'a Path,
    pub command: &'a GenerateQuickJSDTS,
}

impl TaskResultMarkerHashSource for GenerateQuickJSDTSCommandMarkerHash<'_> {
    fn kind() -> &'static str {
        "GenerateQuickJSDTSCommandMarkerHash"
    }

    fn id(&self) -> anyhow::Result<Option<String>> {
        Ok(Some(serde_json::to_string(
            &fs::absolute_lexical_path_from_base_dir(
                Path::new(&self.command.generate_quickjs_dts),
                self.build_dir,
            ),
        )?))
    }

    fn source(&self) -> anyhow::Result<TaskResultMarkerHashSourceKind> {
        Ok(HashFromString(serde_json::to_string(self)?))
    }
}

#[derive(Serialize)]
pub struct InjectToPrebuiltQuickJsCommandMarkerHash<'a> {
    pub build_dir: &'a Path,
    pub command: &'a InjectToPrebuiltQuickJs,
}

impl TaskResultMarkerHashSource for InjectToPrebuiltQuickJsCommandMarkerHash<'_> {
    fn kind() -> &'static str {
        "InjectToPrebuiltQuickJsCommandMarkerHash"
    }

    fn id(&self) -> anyhow::Result<Option<String>> {
        Ok(Some(serde_json::to_string(
            &fs::absolute_lexical_path_from_base_dir(Path::new(&self.command.into), self.build_dir),
        )?))
    }

    fn source(&self) -> anyhow::Result<TaskResultMarkerHashSourceKind> {
        Ok(HashFromString(serde_json::to_string(self)?))
    }
}

#[derive(Serialize)]
pub struct PreinitializeJsCommandMarkerHash<'a> {
    pub build_dir: &'a Path,
    pub command: &'a PreinitializeJs,
}

impl TaskResultMarkerHashSource for PreinitializeJsCommandMarkerHash<'_> {
    fn kind() -> &'static str {
        "PreinitializeJsCommandMarkerHash"
    }

    fn id(&self) -> anyhow::Result<Option<String>> {
        Ok(Some(serde_json::to_string(
            &fs::absolute_lexical_path_from_base_dir(Path::new(&self.command.into), self.build_dir),
        )?))
    }

    fn source(&self) -> anyhow::Result<TaskResultMarkerHashSourceKind> {
        Ok(HashFromString(serde_json::to_string(self)?))
    }
}

pub struct ComponentGeneratorMarkerHash<'a> {
    pub component_name: &'a ComponentName,
    pub generator_kind: &'a str,
}

impl TaskResultMarkerHashSource for ComponentGeneratorMarkerHash<'_> {
    fn kind() -> &'static str {
        "ComponentGeneratorMarkerHash"
    }

    fn id(&self) -> anyhow::Result<Option<String>> {
        Ok(None)
    }

    fn source(&self) -> anyhow::Result<TaskResultMarkerHashSourceKind> {
        Ok(HashFromString(format!(
            "{}-{}",
            self.component_name, self.generator_kind
        )))
    }
}

pub struct GetServerComponentHash<'a> {
    pub environment_id: Option<&'a EnvironmentId>,
    pub component_name: &'a ComponentName,
    pub component_revision: ComponentRevision,
    // NOTE: use None for querying
    pub component_hash: Option<&'a str>,
}

impl TaskResultMarkerHashSource for GetServerComponentHash<'_> {
    fn kind() -> &'static str {
        "GetServerComponentHash"
    }

    fn id(&self) -> anyhow::Result<Option<String>> {
        Ok(Some(format!(
            "{:?}#{}#{}",
            self.environment_id, self.component_name, self.component_revision
        )))
    }

    fn source(&self) -> anyhow::Result<TaskResultMarkerHashSourceKind> {
        match self.component_hash {
            Some(hash) => Ok(Hash(hash.to_string())),
            None => bail!("Missing precalculated hash for {}", self.component_name),
        }
    }
}

pub struct GetServerIfsFileHash<'a> {
    pub environment_id: Option<&'a EnvironmentId>,
    pub component_name: &'a ComponentName,
    pub component_revision: ComponentRevision,
    pub target_path: &'a str,
    // NOTE: use None for querying
    pub file_hash: Option<&'a str>,
}

impl TaskResultMarkerHashSource for GetServerIfsFileHash<'_> {
    fn kind() -> &'static str {
        "GetServerIfsFileHash"
    }

    fn id(&self) -> anyhow::Result<Option<String>> {
        Ok(Some(format!(
            "{:?}#{}#{}#{}",
            self.environment_id, self.component_name, self.component_revision, self.target_path
        )))
    }

    fn source(&self) -> anyhow::Result<TaskResultMarkerHashSourceKind> {
        match self.file_hash {
            Some(hash) => Ok(Hash(hash.to_string())),
            None => bail!(
                "Missing precalculated hash for {} - {}",
                self.component_name,
                self.target_path
            ),
        }
    }
}

pub struct GenerateBridgeSdkMarkerHash<'a> {
    pub output_dir: &'a Path,
    pub source: &'a BridgeSdkTargetSource,
    pub tool_definition: Option<&'a golem_common::schema::tool::Tool>,
    pub target_name: &'a str,
    pub kind: &'static str,
    pub language: &'a GuestLanguage,
    pub bridge_mode: BridgeMode,
    pub rust_config: crate::bridge_gen::rust::RustBridgeGeneratorConfig,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerateBridgeSdkMarkerHashSource<'a> {
    source: &'a BridgeSdkTargetSource,
    tool_definition: Option<&'a golem_common::schema::tool::Tool>,
    target_name: &'a str,
    kind: &'static str,
    language: &'a GuestLanguage,
    bridge_mode: BridgeMode,
    rust_config: &'a crate::bridge_gen::rust::RustBridgeGeneratorConfig,
    generator_version: u32,
}

impl TaskResultMarkerHashSource for GenerateBridgeSdkMarkerHash<'_> {
    fn kind() -> &'static str {
        "GenerateBridgeSdkMarkerHash"
    }

    fn id(&self) -> anyhow::Result<Option<String>> {
        Ok(Some(
            fs::absolute_lexical_path(self.output_dir)?
                .display()
                .to_string(),
        ))
    }

    fn source(&self) -> anyhow::Result<TaskResultMarkerHashSourceKind> {
        Ok(HashFromString(serde_json::to_string(
            &GenerateBridgeSdkMarkerHashSource {
                source: self.source,
                tool_definition: self.tool_definition,
                target_name: self.target_name,
                kind: self.kind,
                language: self.language,
                bridge_mode: self.bridge_mode,
                rust_config: &self.rust_config,
                generator_version: 2,
            },
        )?))
    }
}

pub struct ExtractComponentMetadataMarkerHash<'a> {
    pub component_name: &'a ComponentName,
}

#[derive(Serialize)]
pub struct MeasureComponentSizeMarkerHash<'a> {
    pub path: &'a Path,
    pub len: u64,
    pub modified: std::time::SystemTime,
}

impl TaskResultMarkerHashSource for MeasureComponentSizeMarkerHash<'_> {
    fn kind() -> &'static str {
        "MeasureComponentSizeMarkerHash"
    }

    fn id(&self) -> anyhow::Result<Option<String>> {
        Ok(Some(serde_json::to_string(self.path)?))
    }

    fn source(&self) -> anyhow::Result<TaskResultMarkerHashSourceKind> {
        Ok(HashFromString(serde_json::to_string(self)?))
    }
}

pub struct OnDemandCommonTemplateMarkerHash<'a> {
    pub content_hash: &'a str,
}

impl TaskResultMarkerHashSource for OnDemandCommonTemplateMarkerHash<'_> {
    fn kind() -> &'static str {
        "OnDemandCommonTemplateMarkerHash"
    }

    fn id(&self) -> anyhow::Result<Option<String>> {
        Ok(Some("on-demand-common".to_string()))
    }

    fn source(&self) -> anyhow::Result<TaskResultMarkerHashSourceKind> {
        Ok(HashFromString(self.content_hash.to_string()))
    }
}

impl TaskResultMarkerHashSource for ExtractComponentMetadataMarkerHash<'_> {
    fn kind() -> &'static str {
        "ExtractComponentMetadataMarkerHash"
    }

    fn id(&self) -> anyhow::Result<Option<String>> {
        Ok(None)
    }

    fn source(&self) -> anyhow::Result<TaskResultMarkerHashSourceKind> {
        Ok(HashFromString(self.component_name.to_string()))
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerateBridgeReplMarkerHash<'a> {
    pub language: GuestLanguage,
    pub agent_type_names: &'a [&'a AgentTypeName],
}

impl TaskResultMarkerHashSource for GenerateBridgeReplMarkerHash<'_> {
    fn kind() -> &'static str {
        "GenerateBridgeReplMarkerHash"
    }

    fn id(&self) -> anyhow::Result<Option<String>> {
        Ok(Some(self.language.to_string()))
    }

    fn source(&self) -> anyhow::Result<TaskResultMarkerHashSourceKind> {
        Ok(HashFromString(serde_json::to_string(self)?))
    }
}

pub struct TaskResultMarker {
    kind: &'static str,
    id: String,
    hash_input: String,
    marker_file_path: PathBuf,
    hash_hex: String,
    previous_result: Option<TaskResult>,
    output_directory: Option<PathBuf>,
}

impl TaskResultMarker {
    /// Reads freshness without invalidating an existing marker.
    pub fn new<T: TaskResultMarkerHashSource>(dir: &Path, task: T) -> anyhow::Result<Self> {
        let (hash_input, hash_hex) = match task.source()? {
            HashFromString(hash_input) => {
                let mut hasher = blake3::Hasher::new();
                hasher.update(hash_input.as_bytes());
                (hash_input, hasher.finalize().to_hex().to_string())
            }
            Hash(hash) => (hash.clone(), hash),
        };

        let (id_hash_hex, id) = {
            match task.id()? {
                Some(id) => (Self::id_hash_hex::<T>(&id), id),
                None => (hash_hex.clone(), hash_input.clone()),
            }
        };

        let (marker_file_path, _marker_file_exists, previous_result) =
            Self::load_previous_result(dir, &id_hash_hex)?;

        Ok(Self {
            kind: T::kind(),
            id,
            hash_input,
            marker_file_path,
            hash_hex,
            previous_result,
            output_directory: None,
        })
    }

    pub fn track_outputs(mut self, directory: PathBuf) -> Self {
        self.output_directory = Some(directory);
        self
    }

    pub fn get_hash<T: TaskResultMarkerHashSource>(
        dir: &Path,
        task: T,
    ) -> anyhow::Result<Option<String>> {
        let id_hash_hex = {
            match task.id()? {
                Some(id) => Self::id_hash_hex::<T>(&id),
                None => bail!("missing id for get_hash, task kind: {}", T::kind()),
            }
        };

        let (_marker_file_path, _marker_file_exists, previous_result) =
            Self::load_previous_result(dir, &id_hash_hex)?;

        Ok(previous_result.map(|previous_result| previous_result.hash_hex))
    }

    fn id_hash_hex<T: TaskResultMarkerHashSource>(id: &str) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(T::kind().as_bytes());
        hasher.update(id.as_bytes());
        hasher.finalize().to_hex().to_string()
    }

    fn load_previous_result(
        dir: &Path,
        id_hash_hex: &str,
    ) -> anyhow::Result<(PathBuf, bool, Option<TaskResult>)> {
        let marker_file_path = dir.join(id_hash_hex);
        let marker_file_exists = marker_file_path.exists();

        let previous_result = {
            if marker_file_exists {
                match serde_json::from_str::<TaskResult>(&fs::read_to_string(&marker_file_path)?) {
                    Ok(result) if result.cli_version == crate::version() => Some(result),
                    Ok(_) => None,
                    Err(err) => {
                        log_warn_action(
                            "Ignoring",
                            format!(
                                "invalid task marker {}: {}",
                                marker_file_path.display(),
                                err
                            ),
                        );
                        None
                    }
                }
            } else {
                None
            }
        };

        Ok((marker_file_path, marker_file_exists, previous_result))
    }

    pub fn is_up_to_date(&self) -> bool {
        match &self.previous_result {
            Some(previous_result) => {
                previous_result.hash_hex == self.hash_hex
                    && previous_result.success
                    && self.output_directory.as_ref().is_none_or(|root| {
                        !previous_result.outputs.is_empty()
                            && output_inventory(root)
                                .is_ok_and(|current| current == previous_result.outputs)
                    })
            }
            None => false,
        }
    }

    fn success(self) -> anyhow::Result<()> {
        self.save_marker_file(true)
    }

    fn failure(self) -> anyhow::Result<()> {
        self.save_marker_file(false)
    }

    fn invalidate(&self) -> anyhow::Result<()> {
        match std::fs::remove_file(&self.marker_file_path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).with_context(|| {
                format!(
                    "Failed to invalidate task marker {}",
                    self.marker_file_path.display()
                )
            }),
        }
    }

    pub fn run<T>(self, run: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
        self.invalidate()?;
        self.result(run())
    }

    pub async fn run_async<T>(
        self,
        run: impl AsyncFnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        self.invalidate()?;
        self.result(run().await)
    }

    /// For tasks that intentionally rewrite their own inputs, record the resulting
    /// source identity only after successful execution. The task itself is unchanged.
    pub async fn run_async_with_final_source<T>(
        self,
        run: impl AsyncFnOnce() -> anyhow::Result<T>,
        final_source: impl FnOnce() -> anyhow::Result<Self>,
    ) -> anyhow::Result<T> {
        self.invalidate()?;
        let result = run().await?;
        let mut final_marker = final_source()?;
        anyhow::ensure!(
            self.kind == final_marker.kind
                && self.id == final_marker.id
                && self.marker_file_path == final_marker.marker_file_path,
            "The final source must identify the same task"
        );
        final_marker.output_directory = self.output_directory;
        final_marker.result(Ok(result))
    }

    fn save_marker_file(self, success: bool) -> anyhow::Result<()> {
        let mut outputs = BTreeMap::new();
        if success && let Some(root) = &self.output_directory {
            outputs = output_inventory(root)?;
            anyhow::ensure!(
                !outputs.is_empty(),
                "The task produced no files in {}",
                root.display()
            );
        }
        fs::create_dir_all(fs::parent_or_err(&self.marker_file_path)?)?;
        let mut staged =
            tempfile::NamedTempFile::new_in(fs::parent_or_err(&self.marker_file_path)?)?;
        use std::io::Write;
        staged.write_all(
            serde_json::to_string_pretty(&TaskResult {
                // kind/id/hash_input are debug-only, but cheap to write: they are already
                // held in memory, small in practice, and written once per task off the build
                // hot path. We keep them to aid debugging of stale/incremental rebuilds.
                kind: Some(self.kind.to_string()),
                id: Some(self.id),
                hash_input: Some(self.hash_input),
                cli_version: crate::version().to_string(),
                hash_hex: self.hash_hex,
                success,
                outputs,
            })?
            .as_bytes(),
        )?;
        staged.persist(&self.marker_file_path)?;
        Ok(())
    }

    fn result<T>(self, result: anyhow::Result<T>) -> anyhow::Result<T> {
        match result {
            Ok(result) => {
                self.success()?;
                Ok(result)
            }
            Err(source_err) => {
                self.failure().with_context(|| {
                    anyhow!(
                        "Failed to save failure marker for source error: {:?}",
                        source_err,
                    )
                })?;
                Err(source_err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge_gen::BridgeMode;
    use golem_common::model::diff::Hash;
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::tool_release::ToolReleaseId;
    use test_r::test;

    #[test]
    fn output_inventory_tracks_extracted_files_without_source_timestamp_ordering() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("unpacked");
        let file = root.join("nested/asset");
        let marker = || {
            TaskResultMarker::new(
                directory.path(),
                ExtractComponentMetadataMarkerHash {
                    component_name: &ComponentName("app:package".into()),
                },
            )
            .unwrap()
            .track_outputs(root.clone())
        };
        let write = |bytes: &[u8], seconds| {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, bytes).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(seconds))
                .unwrap();
        };
        marker()
            .run(|| {
                write(b"original", 1);
                Ok(())
            })
            .unwrap();
        assert!(marker().is_up_to_date());
        write(b"modified", 2);
        assert!(!marker().is_up_to_date());
        marker()
            .run(|| {
                write(b"original", 1);
                Ok(())
            })
            .unwrap();
        assert!(marker().is_up_to_date());
        std::fs::write(root.join("unexpected"), b"extra").unwrap();
        assert!(!marker().is_up_to_date());
        std::fs::remove_file(root.join("unexpected")).unwrap();
        assert!(marker().is_up_to_date());
        std::fs::remove_file(&file).unwrap();
        assert!(!marker().is_up_to_date());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(directory.path(), &file).unwrap();
            assert!(!marker().is_up_to_date());
        }
    }

    #[test]
    async fn interrupted_rerun_does_not_reuse_previous_success() {
        let directory = tempfile::tempdir().unwrap();
        let component = ComponentName("app:producer".into());
        let marker = || {
            TaskResultMarker::new(
                directory.path(),
                ExtractComponentMetadataMarkerHash {
                    component_name: &component,
                },
            )
            .unwrap()
        };
        marker().run(|| Ok(())).unwrap();
        assert!(marker().is_up_to_date());
        let mut rerun = Box::pin(marker().run_async(async || {
            assert!(!marker().is_up_to_date());
            std::future::pending::<anyhow::Result<()>>().await
        }));
        assert!(
            std::future::Future::poll(
                rerun.as_mut(),
                &mut std::task::Context::from_waker(std::task::Waker::noop()),
            )
            .is_pending()
        );
        drop(rerun);
        assert!(!marker().is_up_to_date());
        assert!(
            marker()
                .run(|| -> anyhow::Result<()> { anyhow::bail!("failed output write") })
                .is_err()
        );
        assert!(!marker().is_up_to_date());
        marker().run(|| Ok(())).unwrap();
        assert!(marker().is_up_to_date());
    }

    #[test]
    async fn final_source_records_only_successful_input_rewrites() {
        let directory = tempfile::tempdir().unwrap();
        let marker = |hash| {
            TaskResultMarker::new(
                directory.path(),
                NpmInstallDepsMarkerHash {
                    package_json_hash: hash,
                    package_lock_hash: None,
                },
            )
            .unwrap()
        };
        marker("before")
            .run_async_with_final_source(async || Ok(()), || Ok(marker("after")))
            .await
            .unwrap();
        assert!(marker("after").is_up_to_date());
        assert!(!marker("before").is_up_to_date());
        let failed = marker("after")
            .run_async_with_final_source(
                async || Ok(()),
                || anyhow::bail!("cannot read rewritten inputs"),
            )
            .await;
        assert!(failed.is_err());
        assert!(!marker("after").is_up_to_date());
        let different_task = marker("after")
            .run_async_with_final_source(
                async || Ok(()),
                || {
                    TaskResultMarker::new(
                        directory.path(),
                        ExtractComponentMetadataMarkerHash {
                            component_name: &ComponentName("app:other".into()),
                        },
                    )
                },
            )
            .await;
        assert!(
            different_task
                .unwrap_err()
                .to_string()
                .contains("same task")
        );
        assert!(!marker("after").is_up_to_date());
    }

    #[test]
    fn external_build_marker_tracks_shared_output_across_configuration_switches() {
        let directory = tempfile::tempdir().unwrap();
        let command = |mapping: &str| -> app_raw::ExternalCommand {
            serde_json::from_value(serde_json::json!({
                "command": "npx rollup -c",
                "targets": ["main.js"],
                "env": {"GOLEM_NODE_HTTP_ROUTERS": mapping}
            }))
            .unwrap()
        };
        let a = command("{\"3000\":{\"name\":\"A\",\"mount\":\"/a\"}}");
        let b = command("{\"3000\":{\"name\":\"B\",\"mount\":\"/b\"}}");
        let marker = |command| {
            TaskResultMarker::new(
                directory.path(),
                ResolvedExternalCommandMarkerHash {
                    build_dir: Path::new("component"),
                    command,
                    npm_dependencies: None,
                },
            )
            .unwrap()
        };
        assert!(!marker(&a).is_up_to_date());
        marker(&a).success().unwrap();
        assert!(marker(&a).is_up_to_date());
        assert!(!marker(&b).is_up_to_date());
        marker(&b).success().unwrap();
        assert!(!marker(&a).is_up_to_date());
        marker(&a).success().unwrap();
        assert!(marker(&a).is_up_to_date());
    }

    #[test]
    fn task_markers_reject_results_from_another_cli_version() {
        let dir = tempfile::tempdir().unwrap();
        let component = ComponentName("app:producer".into());
        let marker = || {
            TaskResultMarker::new(
                dir.path(),
                ExtractComponentMetadataMarkerHash {
                    component_name: &component,
                },
            )
            .unwrap()
        };
        let initial = marker();
        let path = initial.marker_file_path.clone();
        initial.success().unwrap();
        assert!(marker().is_up_to_date());

        let mut result: TaskResult =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        result.cli_version = format!("{}-other", crate::version());
        fs::write_str(&path, serde_json::to_string(&result).unwrap()).unwrap();

        let invalidated = marker();
        assert!(!invalidated.is_up_to_date());
        assert!(path.exists());
        invalidated.run(|| Ok(())).unwrap();
        assert!(marker().is_up_to_date());
    }

    #[test]
    fn bridge_sdk_marker_hash_source_includes_bridge_mode() {
        let component_name = ComponentName("app:producer".to_string());
        let source = BridgeSdkTargetSource::local(component_name);
        let agent_type_name = AgentTypeName("AlphaAgent".to_string());
        let language = GuestLanguage::Rust;

        let external_source = GenerateBridgeSdkMarkerHash {
            output_dir: Path::new("bridge/alpha"),
            source: &source,
            tool_definition: None,
            target_name: agent_type_name.as_str(),
            kind: "agent",
            language: &language,
            bridge_mode: BridgeMode::External,
            rust_config: Default::default(),
        }
        .source()
        .unwrap();
        let guest_source = GenerateBridgeSdkMarkerHash {
            output_dir: Path::new("bridge/alpha"),
            source: &source,
            tool_definition: None,
            target_name: agent_type_name.as_str(),
            kind: "agent",
            language: &language,
            bridge_mode: BridgeMode::Guest,
            rust_config: Default::default(),
        }
        .source()
        .unwrap();

        let TaskResultMarkerHashSourceKind::HashFromString(external_source) = external_source
        else {
            panic!("expected external bridge marker to hash from string");
        };
        let TaskResultMarkerHashSourceKind::HashFromString(guest_source) = guest_source else {
            panic!("expected guest bridge marker to hash from string");
        };

        assert_ne!(external_source, guest_source);
        let external: serde_json::Value = serde_json::from_str(&external_source).unwrap();
        let guest: serde_json::Value = serde_json::from_str(&guest_source).unwrap();
        assert_eq!(external["bridgeMode"], "external");
        assert_eq!(guest["bridgeMode"], "guest");
        assert_eq!(external["generatorVersion"], 2);
    }

    #[test]
    fn bridge_sdk_marker_hash_source_includes_rust_generator_configuration() {
        let source = BridgeSdkTargetSource::local(ComponentName("app:producer".to_string()));
        let language = GuestLanguage::Rust;
        let marker = |config| {
            GenerateBridgeSdkMarkerHash {
                output_dir: Path::new("bridge/alpha"),
                source: &source,
                tool_definition: None,
                target_name: "AlphaAgent",
                kind: "agent",
                language: &language,
                bridge_mode: BridgeMode::External,
                rust_config: config,
            }
            .source()
            .unwrap()
        };
        let default = marker(Default::default());
        let configured = marker(
            crate::bridge_gen::rust::RustBridgeGeneratorConfig::from_cli(
                &[".*=Eq".into()],
                &["anyhow = \"1\"".into()],
                Path::new("/work"),
            )
            .unwrap(),
        );
        let TaskResultMarkerHashSourceKind::HashFromString(default) = default else {
            panic!("expected bridge marker to hash from string");
        };
        let TaskResultMarkerHashSourceKind::HashFromString(configured) = configured else {
            panic!("expected bridge marker to hash from string");
        };
        assert_ne!(default, configured);
        let configured: serde_json::Value = serde_json::from_str(&configured).unwrap();
        assert!(configured["rustConfig"].is_object());
        assert_eq!(configured["rustConfig"]["deriveRules"][0]["pattern"], ".*");
        assert_eq!(
            configured["rustConfig"]["dependencies"]["anyhow"]["version"],
            "1"
        );
    }

    #[test]
    fn bridge_sdk_marker_hashes_do_not_collide_for_distinct_hyphenated_targets() {
        let marker_dir = tempfile::tempdir().unwrap();
        let language = GuestLanguage::Rust;
        let bridge_mode = BridgeMode::External;
        let left_source =
            BridgeSdkTargetSource::local(ComponentName::try_from("app:producer-a").unwrap());
        let right_source =
            BridgeSdkTargetSource::local(ComponentName::try_from("app:producer").unwrap());

        let left_marker = TaskResultMarker::new(
            marker_dir.path(),
            GenerateBridgeSdkMarkerHash {
                output_dir: Path::new("bridge/left"),
                source: &left_source,
                tool_definition: None,
                target_name: "b",
                kind: "agent",
                language: &language,
                bridge_mode,
                rust_config: Default::default(),
            },
        )
        .unwrap();
        let right_marker = TaskResultMarker::new(
            marker_dir.path(),
            GenerateBridgeSdkMarkerHash {
                output_dir: Path::new("bridge/right"),
                source: &right_source,
                tool_definition: None,
                target_name: "a-b",
                kind: "agent",
                language: &language,
                bridge_mode,
                rust_config: Default::default(),
            },
        )
        .unwrap();

        assert_ne!(left_marker.hash_hex, right_marker.hash_hex);
        assert_ne!(left_marker.marker_file_path, right_marker.marker_file_path);
    }

    #[test]
    fn mcp_bridge_marker_covers_import_and_projection_identity() {
        let source = |import_index, digest: &str| BridgeSdkTargetSource::McpImport {
            import_index,
            projection_digest: digest.into(),
            manifest_source: PathBuf::from("golem.yaml"),
        };
        let original = bridge_marker_source(&source(2, "first-projection"));
        assert_ne!(
            original,
            bridge_marker_source(&source(2, "changed-projection"))
        );
        assert_ne!(
            original,
            bridge_marker_source(&source(3, "first-projection"))
        );
    }

    #[test]
    fn remote_release_bridge_marker_covers_release_and_metadata_identity() {
        let release_id = ToolReleaseId::new();
        let remote_source = |release_id, metadata_version: &str, metadata: &[u8], source: &[u8]| {
            BridgeSdkTargetSource::RemoteRelease {
                release_id,
                version: "1.2.0".to_string(),
                metadata_version: metadata_version.to_string(),
                metadata_digest: Hash::new(blake3::hash(metadata)),
                source_digest: Hash::new(blake3::hash(source)),
                manifest_source: PathBuf::from("golem.yaml"),
            }
        };
        let base = remote_source(release_id, "0.1.0", b"metadata-a", b"source-a");
        let base_marker = bridge_marker_source(&base);

        for changed in [
            remote_source(ToolReleaseId::new(), "0.1.0", b"metadata-a", b"source-a"),
            remote_source(release_id, "0.2.0", b"metadata-a", b"source-a"),
            remote_source(release_id, "0.1.0", b"metadata-b", b"source-a"),
            remote_source(release_id, "0.1.0", b"metadata-a", b"source-b"),
        ] {
            assert_ne!(base_marker, bridge_marker_source(&changed));
        }
    }

    #[test]
    fn ambient_bridge_marker_covers_environment_release_and_metadata_identity() {
        let environment_id = EnvironmentId::new();
        let release_id = ToolReleaseId::new();
        let ambient_source = |environment_id,
                              release_id,
                              version: &str,
                              metadata_version: &str,
                              metadata: &[u8],
                              source: &[u8]| {
            BridgeSdkTargetSource::AmbientNative {
                environment_id,
                release_id,
                version: version.to_string(),
                metadata_version: metadata_version.to_string(),
                metadata_digest: Hash::new(blake3::hash(metadata)),
                source_digest: Hash::new(blake3::hash(source)),
                manifest_source: PathBuf::from("golem.yaml"),
            }
        };
        let base = ambient_source(
            environment_id,
            release_id,
            "1.0.0",
            "0.1.0",
            b"metadata-a",
            b"source-a",
        );
        let base_marker = bridge_marker_source(&base);

        for changed in [
            ambient_source(
                EnvironmentId::new(),
                release_id,
                "1.0.0",
                "0.1.0",
                b"metadata-a",
                b"source-a",
            ),
            ambient_source(
                environment_id,
                ToolReleaseId::new(),
                "1.0.0",
                "0.1.0",
                b"metadata-a",
                b"source-a",
            ),
            ambient_source(
                environment_id,
                release_id,
                "2.0.0",
                "0.1.0",
                b"metadata-a",
                b"source-a",
            ),
            ambient_source(
                environment_id,
                release_id,
                "1.0.0",
                "0.2.0",
                b"metadata-a",
                b"source-a",
            ),
            ambient_source(
                environment_id,
                release_id,
                "1.0.0",
                "0.1.0",
                b"metadata-b",
                b"source-a",
            ),
            ambient_source(
                environment_id,
                release_id,
                "1.0.0",
                "0.1.0",
                b"metadata-a",
                b"source-b",
            ),
        ] {
            assert_ne!(base_marker, bridge_marker_source(&changed));
        }
    }

    #[test]
    fn bridge_marker_has_one_owner_per_output_across_source_switches() {
        let marker_dir = tempfile::tempdir().unwrap();
        let output_dir = marker_dir.path().join("generated/search");
        let language = GuestLanguage::Rust;
        let source_a = BridgeSdkTargetSource::McpImport {
            import_index: 1,
            projection_digest: "projection-a".into(),
            manifest_source: PathBuf::from("golem.yaml"),
        };
        let source_b = BridgeSdkTargetSource::McpImport {
            import_index: 2,
            projection_digest: "projection-b".into(),
            manifest_source: PathBuf::from("golem.yaml"),
        };
        let marker = |source| {
            TaskResultMarker::new(
                marker_dir.path(),
                GenerateBridgeSdkMarkerHash {
                    output_dir: &output_dir,
                    source,
                    tool_definition: None,
                    target_name: "search",
                    kind: "tool",
                    language: &language,
                    bridge_mode: BridgeMode::Guest,
                    rust_config: Default::default(),
                },
            )
            .unwrap()
        };

        let first_a = marker(&source_a);
        let marker_path = first_a.marker_file_path.clone();
        assert!(!first_a.is_up_to_date());
        first_a.success().unwrap();

        let b = marker(&source_b);
        assert_eq!(b.marker_file_path, marker_path);
        assert!(!b.is_up_to_date());
        b.success().unwrap();

        let second_a = marker(&source_a);
        assert_eq!(second_a.marker_file_path, marker_path);
        assert!(!second_a.is_up_to_date());
        second_a.success().unwrap();

        assert!(marker(&source_a).is_up_to_date());
    }

    fn bridge_marker_source(source: &BridgeSdkTargetSource) -> String {
        let language = GuestLanguage::Rust;
        let marker = GenerateBridgeSdkMarkerHash {
            output_dir: Path::new("bridge/search"),
            source,
            tool_definition: None,
            target_name: "search",
            kind: "tool",
            language: &language,
            bridge_mode: BridgeMode::Guest,
            rust_config: Default::default(),
        }
        .source()
        .unwrap();
        let TaskResultMarkerHashSourceKind::HashFromString(marker) = marker else {
            panic!("expected bridge marker to hash from string");
        };
        marker
    }

    #[test]
    fn moon_sync_markers_do_not_collide_for_distinct_module_roots_with_identical_manifests() {
        let marker_dir = tempfile::tempdir().unwrap();
        let module_parent = tempfile::tempdir().unwrap();
        let manifest_hash = "identical-manifest-hash";

        let left_marker = TaskResultMarker::new(
            marker_dir.path(),
            MoonSyncDepsMarkerHash {
                moon_module_root: &module_parent.path().join("left"),
                inputs_hash: manifest_hash,
            },
        )
        .unwrap();
        let right_marker = TaskResultMarker::new(
            marker_dir.path(),
            MoonSyncDepsMarkerHash {
                moon_module_root: &module_parent.path().join("right"),
                inputs_hash: manifest_hash,
            },
        )
        .unwrap();

        assert_ne!(left_marker.marker_file_path, right_marker.marker_file_path);
    }
}

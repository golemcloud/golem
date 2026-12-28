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

use crate::app::context::validated_to_anyhow;
use crate::app::edit;
use crate::app::template::generator::InMemoryFs;
use crate::fs;
use crate::log::LogColorize;
use crate::model::app::{Application, WithSource};
use crate::validation::ValidationBuilder;
use anyhow::{Context, bail};
use golem_common::model::component::ComponentName;
use serde_json::Value as JsonValue;
use serde_yaml::Value as YamlValue;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tracing::warn;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplatePlanStep {
    Create { new: String },
    Overwrite { current: String, new: String },
    Merge { current: String, new: String },
    SkipSame { current: String },
}

pub struct TemplatePlan {
    file_steps: BTreeMap<PathBuf, anyhow::Result<TemplatePlanStep>>,
}

/// Routes generated declarations separately from source-code files.
/// Merged deployment contributions go to the root; loading combines them with included contributions.
pub fn plan_manifest_updates(
    application: Option<&Application>,
    root_manifest: &Path,
    target_component: Option<&ComponentName>,
    generated_from: &Path,
    manifest: &str,
) -> anyhow::Result<Vec<WithSource<String>>> {
    let Some(application) = application else {
        return Ok(vec![WithSource::new(
            root_manifest.to_path_buf(),
            manifest.to_string(),
        )]);
    };
    if let Some(component) = target_component
        && application.contains_component(component)
        && !application.is_editable_manifest(application.component(component).source())
    {
        bail!(
            "Cannot update component {component}: its source is not editable in the selected application. Add templates in the package's source application instead."
        );
    }
    let documents = edit::golem_yaml::split_documents(
        manifest,
        &[],
        crate::model::app_raw::NAMED_DECLARATION_SECTIONS,
    )?;
    let mut updates = Vec::new();
    for document in documents
        .into_iter()
        .map(split_nested_declarations)
        .collect::<anyhow::Result<Vec<_>>>()?
        .into_iter()
        .flatten()
    {
        let parsed: YamlValue = serde_yaml::from_str(&document)?;
        let (section, entries) = parsed
            .as_mapping()
            .and_then(|map| map.iter().next())
            .context("Expected a manifest declaration")?;
        let section = section.as_str().context("Expected a manifest key")?;
        let name = entries
            .as_mapping()
            .and_then(|map| map.keys().next())
            .and_then(YamlValue::as_str);
        let source = application.manifest_declaration_source(section, entries)?;
        let destination = match source {
            Some(source) => source.to_path_buf(),
            None if section == "agents" => {
                let component =
                    target_component.context("An agent template needs an assigned component")?;
                if application.contains_component(component) {
                    application.component(component).source().to_path_buf()
                } else {
                    root_manifest.to_path_buf()
                }
            }
            None => root_manifest.to_path_buf(),
        };
        if destination != root_manifest && !application.is_editable_manifest(&destination) {
            if section == "tools"
                && let Some(name) = name
                && declares_same_tool_release(&destination, name, &entries[name])?
            {
                continue;
            }
            bail!(
                "Cannot update {}: its source is not editable in the selected application. Add templates in the package's source application instead.",
                destination.display()
            );
        }
        let mut document = document;
        if section == "httpApi" {
            let mut http_api: crate::model::app_raw::HttpApi =
                serde_yaml::from_value(entries.clone())?;
            let mut changed = false;
            for (environment, deployments) in &mut http_api.deployments {
                for deployment in deployments {
                    let mut validation = ValidationBuilder::new();
                    let existing = application.http_api_deployment_for(
                        &mut validation,
                        environment,
                        deployment,
                        &destination,
                    )?;
                    validated_to_anyhow(
                        "Cannot resolve template HTTP deployment domain",
                        validation.build(()),
                        None,
                    )?;
                    if let Some(existing) = existing {
                        deployment.scheme = existing.scheme;
                        deployment.webhook_url = existing.webhook_url;
                        deployment.openapi_endpoint = existing.openapi_endpoint;
                        changed = true;
                    }
                }
            }
            if changed {
                document = serde_yaml::to_string(&BTreeMap::from([("httpApi", http_api)]))?;
            }
        }
        let destination_dir = fs::parent_or_err(&destination)?;
        if !fs::path_eq_normalized(generated_from, destination_dir) {
            if section == "components"
                && let Some(name) = name
            {
                let dir = rebase_manifest_path(
                    entries[name]["dir"].as_str().unwrap_or("."),
                    generated_from,
                    destination_dir,
                )?;
                document = edit::golem_yaml::merge_documents(
                    &document,
                    &serde_yaml::to_string(
                        &serde_json::json!({"components": {name: {"dir": dir}}}),
                    )?,
                )?;
            }
            let mut value: YamlValue = serde_yaml::from_str(&document)?;
            if rebase_declaration_paths(&mut value, section, generated_from, destination_dir)? {
                document = serde_yaml::to_string(&value)?;
            }
        }
        updates.push(WithSource::new(destination, document));
    }
    if let Some(update) = updates
        .iter_mut()
        .find(|update| update.source == root_manifest)
    {
        let header = manifest
            .lines()
            .take_while(|line| line.trim().is_empty() || line.trim_start().starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n");
        if !header.is_empty() {
            update.value = format!("{header}\n{}", update.value);
        }
    }
    Ok(updates)
}

/// Whether the manifest at `source` declares the tool `name` with the same release and settings.
/// Such a declaration of a development package already covers the one from the template.
fn declares_same_tool_release(
    source: &Path,
    name: &str,
    declaration: &YamlValue,
) -> anyhow::Result<bool> {
    if declaration.get("release").is_none() || !source.exists() {
        return Ok(false);
    }
    let manifest: YamlValue = serde_yaml::from_str(&fs::read_to_string(source)?)?;
    Ok(manifest
        .get("tools")
        .and_then(|tools| tools.get(name))
        .is_some_and(|existing| existing == declaration))
}

fn split_nested_declarations(document: String) -> anyhow::Result<Vec<String>> {
    let value: YamlValue = serde_yaml::from_str(&document)?;
    let Some((section, entries)) = value.as_mapping().and_then(|map| map.iter().next()) else {
        return Ok(vec![document]);
    };
    let section = section.as_str().context("Expected a section name")?;
    let grouped = crate::model::app_raw::NESTED_DECLARATION_GROUPS
        .iter()
        .find(|(candidate, _)| *candidate == section);
    let Some((_, selected_group)) = grouped else {
        return Ok(vec![document]);
    };
    if section == "tools" && !entries["middleware"].is_mapping() {
        return Ok(vec![document]);
    }
    let mut result = Vec::new();
    for (group, entries) in entries
        .as_mapping()
        .context("Expected declaration groups")?
    {
        let group = group.as_str().context("Expected a declaration group")?;
        if selected_group.is_some_and(|selected| selected != group) {
            result.push(serde_yaml::to_string(&BTreeMap::from([(
                section,
                BTreeMap::from([(group, entries)]),
            )]))?);
            continue;
        }
        for (name, declaration) in entries
            .as_mapping()
            .context("Expected named declarations")?
        {
            let name = name.as_str().context("Expected a declaration name")?;
            result.push(serde_yaml::to_string(&BTreeMap::from([(
                section,
                BTreeMap::from([(group, BTreeMap::from([(name, declaration)]))]),
            )]))?);
        }
    }
    Ok(result)
}

fn rebase_declaration_paths(
    value: &mut YamlValue,
    section: &str,
    from: &Path,
    to: &Path,
) -> anyhow::Result<bool> {
    let mut changed = false;
    match value {
        YamlValue::Mapping(map) => {
            for (key, value) in map {
                let key = key.as_str().unwrap_or("");
                let path = (section == "files" && key == "sourcePath")
                    || (section == "bridge" && key == "outputDir")
                    || (section == "localServer"
                        && matches!(key, "dataDir" | "portsFile" | "agentFilesystemRoot"))
                    || (section == "customCommands" && key == "dir");
                if path
                    && let Some(path) = value.as_str()
                    && !path.contains("{{")
                    && !path.contains("://")
                    && !Path::new(path).is_absolute()
                {
                    *value = YamlValue::String(rebase_manifest_path(path, from, to)?);
                    changed = true;
                } else if matches!(section, "clean" | "includes") {
                    if let Some(paths) = value.as_sequence_mut() {
                        for path in paths {
                            if let Some(text) = path.as_str() {
                                *path = YamlValue::String(rebase_manifest_path(text, from, to)?);
                                changed = true;
                            }
                        }
                    }
                } else if !matches!(key, "config" | "env" | "secretDefaults" | "initialCard") {
                    changed |= rebase_declaration_paths(
                        value,
                        if key == "files" { "files" } else { section },
                        from,
                        to,
                    )?;
                }
            }
        }
        YamlValue::Sequence(entries) => {
            for entry in entries {
                if matches!(section, "clean" | "includes")
                    && let Some(path) = entry.as_str()
                {
                    *entry = YamlValue::String(rebase_manifest_path(path, from, to)?);
                    changed = true;
                    continue;
                }
                if section == "customCommands"
                    && let Some(command) = entry.as_mapping_mut()
                    && !command.contains_key("dir")
                {
                    command.insert(
                        YamlValue::String("dir".into()),
                        YamlValue::String(".".into()),
                    );
                }
                changed |= rebase_declaration_paths(entry, section, from, to)?;
            }
        }
        _ => (),
    }
    Ok(changed)
}

fn rebase_manifest_path(value: &str, from: &Path, to: &Path) -> anyhow::Result<String> {
    let target = fs::absolute_lexical_path_from_base_dir(Path::new(value), from);
    let base = fs::absolute_lexical_path(to)?;
    let common = target
        .components()
        .zip(base.components())
        .take_while(|(a, b)| a == b)
        .count();
    if common == 0 {
        return fs::path_to_unix_str(&target);
    }
    let relative = std::iter::repeat_n(
        std::path::Component::ParentDir,
        base.components().count() - common,
    )
    .chain(target.components().skip(common))
    .collect::<PathBuf>();
    if relative.as_os_str().is_empty() {
        Ok(".".into())
    } else {
        fs::path_to_unix_str(&relative)
    }
}

pub struct SafeTemplatePlan {
    file_steps: BTreeMap<PathBuf, SafeTemplatePlanStep>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SafeTemplatePlanStep {
    Create { new: String },
    Merge { current: String, new: String },
    SkipSame { current: String },
}

pub struct UnsafeTemplatePlan {
    file_steps: BTreeMap<PathBuf, UnsafeTemplatePlanStep>,
}

pub enum UnsafeTemplatePlanStep {
    Overwrite { current: String, new: String },
    FailedPlan { error: anyhow::Error },
}

impl TemplatePlan {
    pub fn file_steps(&self) -> &BTreeMap<PathBuf, anyhow::Result<TemplatePlanStep>> {
        &self.file_steps
    }

    pub fn partition(self) -> (SafeTemplatePlan, UnsafeTemplatePlan) {
        let mut safe_steps = BTreeMap::new();
        let mut unsafe_steps = BTreeMap::new();

        for (path, step) in self.file_steps {
            match step {
                Ok(TemplatePlanStep::Create { new }) => {
                    safe_steps.insert(path, SafeTemplatePlanStep::Create { new });
                }
                Ok(TemplatePlanStep::Overwrite { current, new }) => {
                    unsafe_steps.insert(path, UnsafeTemplatePlanStep::Overwrite { current, new });
                }
                Ok(TemplatePlanStep::Merge { current, new }) => {
                    safe_steps.insert(path, SafeTemplatePlanStep::Merge { current, new });
                }
                Ok(TemplatePlanStep::SkipSame { current }) => {
                    safe_steps.insert(path, SafeTemplatePlanStep::SkipSame { current });
                }
                Err(error) => {
                    unsafe_steps.insert(path, UnsafeTemplatePlanStep::FailedPlan { error });
                }
            }
        }

        (
            SafeTemplatePlan {
                file_steps: safe_steps,
            },
            UnsafeTemplatePlan {
                file_steps: unsafe_steps,
            },
        )
    }
}

impl SafeTemplatePlan {
    pub fn is_empty(&self) -> bool {
        self.file_steps.is_empty()
    }

    pub fn file_steps(&self) -> &BTreeMap<PathBuf, SafeTemplatePlanStep> {
        &self.file_steps
    }
}

impl UnsafeTemplatePlan {
    pub fn is_empty(&self) -> bool {
        self.file_steps.is_empty()
    }

    pub fn file_steps(&self) -> &BTreeMap<PathBuf, UnsafeTemplatePlanStep> {
        &self.file_steps
    }

    pub fn overwrites(&self) -> impl Iterator<Item = &Path> {
        self.file_steps
            .iter()
            .filter_map(|(path, step)| match step {
                UnsafeTemplatePlanStep::Overwrite { .. } => Some(path.as_ref()),
                _ => None,
            })
    }

    pub fn failed_plans(&self) -> impl Iterator<Item = (&PathBuf, &anyhow::Error)> {
        self.file_steps
            .iter()
            .filter_map(|(path, step)| match step {
                UnsafeTemplatePlanStep::FailedPlan { error } => Some((path, error)),
                _ => None,
            })
    }
}

#[derive(Debug, Default)]
pub struct TemplatePlanBuilder {
    file_steps: BTreeMap<PathBuf, Vec<FallibleNamedTemplatePlanStep>>,
    layout_upgrade: MultiComponentLayoutUpgradePlan,
}

impl TemplatePlanBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Plans against the files as they will be after the layout upgrade is applied,
    /// so the upgrade and the template plan can be validated before either changes a file.
    pub fn with_layout_upgrade(layout_upgrade: MultiComponentLayoutUpgradePlan) -> Self {
        Self {
            file_steps: BTreeMap::new(),
            layout_upgrade,
        }
    }

    pub fn entries(&self) -> &BTreeMap<PathBuf, Vec<FallibleNamedTemplatePlanStep>> {
        &self.file_steps
    }

    pub fn add(&mut self, name: impl Into<String>, in_memory_fs: &InMemoryFs) {
        let name = name.into();
        for (path, new) in in_memory_fs.files() {
            let last_step = match self.last_step(path) {
                Some(step) => Some(step.step.as_ref().ok()),
                None => Some(None),
            };

            let Some(last_step) = last_step else {
                continue;
            };

            let next_step = self.plan_next_step_for_file(path, new, last_step, false);

            self.file_steps
                .entry(path.clone())
                .or_default()
                .push(FallibleNamedTemplatePlanStep {
                    name: name.clone(),
                    step: next_step,
                });
        }
    }

    pub fn add_manifest(&mut self, name: impl Into<String>, path: &Path, new: &str) {
        let last_step = self
            .last_step(path)
            .and_then(|step| step.step.as_ref().ok());
        let step = self.plan_next_step_for_file(path, new, last_step, true);
        self.file_steps.entry(path.to_path_buf()).or_default().push(
            FallibleNamedTemplatePlanStep {
                name: name.into(),
                step,
            },
        );
    }

    fn plan_next_step_for_file(
        &self,
        path: &Path,
        new: &str,
        last_step: Option<&TemplatePlanStep>,
        manifest: bool,
    ) -> anyhow::Result<TemplatePlanStep> {
        let current = if let Some(existing) = last_step {
            Some(existing.planned_contents().to_string())
        } else {
            self.layout_upgrade.current_contents(path)?
        };

        Ok(match current {
            None => TemplatePlanStep::Create {
                new: new.to_string(),
            },
            Some(current) => {
                if current == *new {
                    TemplatePlanStep::SkipSame { current }
                } else if let Some(merged) = if manifest {
                    Some(merge_with_validation(
                        &current,
                        new,
                        validate_yaml,
                        edit::golem_yaml::merge_documents,
                    )?)
                } else {
                    try_merge(path, &current, new)?
                } {
                    if merged == current {
                        TemplatePlanStep::SkipSame { current }
                    } else {
                        TemplatePlanStep::Merge {
                            new: merged,
                            current,
                        }
                    }
                } else {
                    TemplatePlanStep::Overwrite {
                        current,
                        new: new.to_string(),
                    }
                }
            }
        })
    }

    fn last_step(&self, path: &Path) -> Option<&FallibleNamedTemplatePlanStep> {
        self.file_steps.get(path).and_then(|steps| steps.last())
    }

    pub fn build(self) -> TemplatePlan {
        let mut file_steps = BTreeMap::new();

        for (path, steps) in self.file_steps {
            let flattened_step =
                steps
                    .into_iter()
                    .map(|named_step| named_step.step)
                    .reduce(|flattened, next| {
                        let flattened = flattened?;
                        let next = next?;

                        Ok(match flattened {
                            TemplatePlanStep::Create { .. } => match next {
                                TemplatePlanStep::Create { .. } => {
                                    bail!("Illegal template step sequence: Create, Create");
                                }
                                TemplatePlanStep::Overwrite { .. } => {
                                    bail!("Illegal template step sequence: Create, Overwrite");
                                }
                                TemplatePlanStep::Merge { current: _, new } => {
                                    TemplatePlanStep::Create { new }
                                }
                                TemplatePlanStep::SkipSame { current } => {
                                    TemplatePlanStep::Create { new: current }
                                }
                            },
                            TemplatePlanStep::Overwrite {
                                current: prev_current,
                                new: prev_new,
                            } => match next {
                                TemplatePlanStep::Create { .. } => {
                                    bail!("Illegal template step sequence: Overwrite, Create");
                                }
                                TemplatePlanStep::Overwrite { current, new } => {
                                    TemplatePlanStep::Overwrite { current, new }
                                }
                                TemplatePlanStep::Merge { .. } => {
                                    bail!("Illegal template step sequence: Overwrite, Merge")
                                }
                                TemplatePlanStep::SkipSame { .. } => TemplatePlanStep::Overwrite {
                                    current: prev_current,
                                    new: prev_new,
                                },
                            },
                            TemplatePlanStep::Merge {
                                current: prev_current,
                                new: prev_new,
                            } => match next {
                                TemplatePlanStep::Create { .. } => {
                                    bail!("Illegal template step sequence: Merge, Create");
                                }
                                TemplatePlanStep::Overwrite { .. } => {
                                    bail!("Illegal template step sequence: Merge, Overwrite");
                                }
                                TemplatePlanStep::Merge { current: _, new } => {
                                    if prev_current == new {
                                        TemplatePlanStep::SkipSame {
                                            current: prev_current,
                                        }
                                    } else {
                                        TemplatePlanStep::Merge {
                                            current: prev_current,
                                            new,
                                        }
                                    }
                                }
                                TemplatePlanStep::SkipSame { .. } => TemplatePlanStep::Merge {
                                    current: prev_current,
                                    new: prev_new,
                                },
                            },
                            TemplatePlanStep::SkipSame { .. } => match next {
                                TemplatePlanStep::Create { .. } => {
                                    bail!("Illegal template step sequence: SkipSame, Create");
                                }
                                TemplatePlanStep::Overwrite { .. } => {
                                    bail!("Illegal template step sequence: SkipSame, Overwrite");
                                }
                                TemplatePlanStep::Merge { current, new } => {
                                    TemplatePlanStep::Merge { current, new }
                                }
                                TemplatePlanStep::SkipSame { current } => {
                                    TemplatePlanStep::SkipSame { current }
                                }
                            },
                        })
                    });

            if let Some(flattened_step) = flattened_step {
                file_steps.insert(path.to_path_buf(), flattened_step);
            }
        }

        TemplatePlan { file_steps }
    }
}

#[derive(Debug)]
pub struct FallibleNamedTemplatePlanStep {
    pub name: String,
    pub step: anyhow::Result<TemplatePlanStep>,
}

impl TemplatePlanStep {
    fn planned_contents(&self) -> &str {
        match self {
            TemplatePlanStep::Create { new } => new,
            TemplatePlanStep::Overwrite { new, .. } => new,
            TemplatePlanStep::Merge { new, .. } => new,
            TemplatePlanStep::SkipSame { current } => current,
        }
    }
}

fn try_merge(path: &Path, current: &str, new: &str) -> anyhow::Result<Option<String>> {
    let file_name = fs::file_name_to_str(path)?;

    fn merge(file_name: &str, current: &str, new: &str) -> anyhow::Result<Option<String>> {
        Ok(match file_name {
            ".gitignore" => Some(edit::gitignore::merge(current, new)),
            "AGENTS.md" => Some(merge_with_validation(
                current,
                new,
                edit::agents_md::validate,
                edit::agents_md::merge_guides,
            )?),
            // A Go component's module files come only from the component
            // template, and `go mod tidy` rewrites them after the first build.
            // An existing pair is the component's own and is kept; the build
            // reconciles the SDK requirements and replaces in it, and tidy
            // resolves the rest from the sources.
            "go.mod" | "go.sum" => Some(current.to_string()),
            "main.go" => Some(merge_with_validation(
                current,
                new,
                edit::main_go::validate,
                edit::main_go::merge_imports,
            )?),
            "main.ts" => Some(merge_with_validation(
                current,
                new,
                edit::main_ts::validate,
                edit::main_ts::merge_imports,
            )?),
            "lib.rs" => Some(merge_with_validation(
                current,
                new,
                edit::main_rs::validate,
                edit::main_rs::merge_reexports,
            )?),
            "package.json" => Some(merge_with_validation(
                current,
                new,
                validate_json,
                edit::json::merge_object,
            )?),
            "Cargo.toml" => Some(merge_with_validation(
                current,
                new,
                validate_toml,
                edit::cargo_toml::merge_documents,
            )?),
            "tsconfig.json" => Some(merge_with_validation(
                current,
                new,
                validate_json,
                edit::json::merge_object,
            )?),
            "build.sbt" => Some(edit::build_sbt::merge_build_sbt(current, new)?),
            "plugins.sbt" => Some(edit::build_sbt::merge_plugins_sbt(current, new)?),
            "build.properties" => Some(edit::build_sbt::merge_properties(current, new)?),
            // Any other sbt file a template generates is a component's own build definition.
            // Its project directory is set by the multi-component layout upgrade; the template
            // only contributes its SDK versions.
            name if name.ends_with(".sbt") => {
                Some(edit::build_sbt::merge_component_sbt(current, new)?)
            }
            _ => None,
        })
    }

    merge(file_name, current, new)
        .inspect_err(|_err| {
            warn!("merge: file name: {}", file_name);
            warn!("merge: current:\n{}\n", current);
            warn!("merge: new:\n{}\n", new);
        })
        .with_context(|| format!("Failed to merge {}", file_name.log_color_error_highlight()))
}

fn ensure_valid(
    label: &str,
    source: &str,
    parse: fn(&str) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    parse(source).with_context(|| format!("{} content is not valid", label))?;
    Ok(())
}

fn merge_with_validation(
    current: &str,
    new: &str,
    parse: fn(&str) -> anyhow::Result<()>,
    merge: fn(&str, &str) -> anyhow::Result<String>,
) -> anyhow::Result<String> {
    ensure_valid("current", current, parse)?;
    ensure_valid("new", new, parse)?;
    let merged = merge(current, new)?;
    ensure_valid("merged", &merged, parse)?;
    Ok(merged)
}

fn validate_json(source: &str) -> anyhow::Result<()> {
    serde_json::from_str::<JsonValue>(source)?;
    Ok(())
}

fn validate_toml(source: &str) -> anyhow::Result<()> {
    source.parse::<toml_edit::DocumentMut>()?;
    Ok(())
}

fn validate_yaml(source: &str) -> anyhow::Result<()> {
    serde_yaml::from_str::<YamlValue>(source)?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MultiComponentLayoutUpgradePlanStep {
    Move {
        source: PathBuf,
        target: PathBuf,
        kind: MovedPathKind,
    },
    Rewrite {
        path: PathBuf,
        edit: TextEdit,
    },
}

impl MultiComponentLayoutUpgradePlanStep {
    pub fn move_file(source: PathBuf, target: PathBuf) -> Self {
        Self::Move {
            source,
            target,
            kind: MovedPathKind::File,
        }
    }

    pub fn move_dir(source: PathBuf, target: PathBuf) -> Self {
        Self::Move {
            source,
            target,
            kind: MovedPathKind::Dir,
        }
    }
}

/// What the source of a move must be, so that the validation of a plan can reject a
/// missing or different source before any move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MovedPathKind {
    File,
    Dir,
}

/// A targeted in-place edit applied to an existing source file as part of a
/// multi-component layout upgrade. Edits are designed to preserve any unrelated
/// user customizations in the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextEdit {
    /// Replace the argument of the first `.in(file("..."))` call inside the
    /// `lazy val <lazy_val> = project` block of an sbt file.
    ScalaSbtComponentDir { lazy_val: String, new_dir: String },
}

impl TextEdit {
    /// Apply the edit to `current` and return the new file contents.
    /// Returns an error if the file structure does not match what the edit expects.
    pub fn apply(&self, current: &str) -> anyhow::Result<String> {
        match self {
            TextEdit::ScalaSbtComponentDir { lazy_val, new_dir } => {
                crate::app::edit::build_sbt::rewrite_component_dir(current, lazy_val, new_dir)
            }
        }
    }

    /// Short, human-readable description of the edit, suitable for log lines.
    pub fn describe(&self) -> String {
        match self {
            TextEdit::ScalaSbtComponentDir { lazy_val, new_dir } => format!(
                "set componentDir of `lazy val {}` to {:?}",
                lazy_val, new_dir
            ),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MultiComponentLayoutUpgradePlan {
    steps: Vec<MultiComponentLayoutUpgradePlanStep>,
}

impl MultiComponentLayoutUpgradePlan {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, step: MultiComponentLayoutUpgradePlanStep) {
        self.steps.push(step);
    }

    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    pub fn steps(&self) -> &[MultiComponentLayoutUpgradePlanStep] {
        &self.steps
    }

    pub fn extend(&mut self, other: MultiComponentLayoutUpgradePlan) {
        self.steps.extend(other.steps);
    }

    /// Pairs of move sources, and pairs of distinct move targets, where one path is the same as
    /// or inside the other. Such moves cannot all be applied in order.
    pub fn overlapping_moves(&self) -> Vec<(&Path, &Path)> {
        let moves = self
            .steps
            .iter()
            .filter_map(|step| match step {
                MultiComponentLayoutUpgradePlanStep::Move { source, target, .. } => {
                    Some((source.as_path(), target.as_path()))
                }
                MultiComponentLayoutUpgradePlanStep::Rewrite { .. } => None,
            })
            .collect::<Vec<_>>();

        let overlaps = |a: &Path, b: &Path| a.starts_with(b) || b.starts_with(a);

        let mut result = Vec::new();
        for (idx, (source_a, target_a)) in moves.iter().enumerate() {
            for (source_b, target_b) in &moves[idx + 1..] {
                if overlaps(source_a, source_b) {
                    result.push((*source_a, *source_b));
                }
                if target_a != target_b && overlaps(target_a, target_b) {
                    result.push((*target_a, *target_b));
                }
            }
        }
        result
    }

    /// Contents of `path` as they will be after the plan is applied, read from the
    /// files as they are now. `None` when the path will not exist.
    pub fn current_contents(&self, path: &Path) -> anyhow::Result<Option<String>> {
        let mut source_path = path.to_path_buf();
        let mut edits = Vec::new();

        for step in self.steps.iter().rev() {
            match step {
                MultiComponentLayoutUpgradePlanStep::Move { source, target, .. } => {
                    if let Ok(rest) = source_path.strip_prefix(target) {
                        source_path = if rest.as_os_str().is_empty() {
                            source.clone()
                        } else {
                            source.join(rest)
                        };
                    } else if source_path.starts_with(source) {
                        return Ok(None);
                    }
                }
                MultiComponentLayoutUpgradePlanStep::Rewrite { path, edit } => {
                    if *path == source_path {
                        edits.push(edit);
                    }
                }
            }
        }

        if !source_path.exists() {
            return Ok(None);
        }

        let mut contents = fs::read_to_string(&source_path)?;
        for edit in edits.into_iter().rev() {
            contents = edit.apply(&contents)?;
        }
        Ok(Some(contents))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MultiComponentLayoutUpgradePlan, MultiComponentLayoutUpgradePlanStep, TemplatePlanBuilder,
        TemplatePlanStep, TextEdit,
    };
    use crate::app::template::generator::InMemoryFs;
    use std::collections::BTreeMap;
    use std::path::Path;
    use test_r::test;

    fn write(path: &Path, contents: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn template_plan_uses_loaded_declaration_sources() {
        use crate::model::app::{Application, ComponentPresetSelector};
        use crate::model::app_raw::ApplicationWithSource;
        use golem_common::model::component::ComponentName;

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let sources = [
            (
                "application.yaml",
                "app: source-aware\nenvironments:\n  local: {server: local}\n",
            ),
            (
                "components/main.yaml",
                "components:\n  app:main: {dir: ../code, componentWasm: main.wasm}\n",
            ),
            (
                "settings/defaults.yaml",
                "componentTemplates:\n  custom: {}\ncustomCommands:\n  test: [{command: echo old}]\nconfig:\n  local: {existing: 1}\nretryPolicyDefaults:\n  local: {}\nversion: {env: APP_VERSION}\nlocalServer: {dataDir: data}\nbridge: {}\n",
            ),
            (
                "api/exposure.yaml",
                "httpApi:\n  deployments:\n    local:\n      - subdomain: example\n        agents: {Existing: {}}\nmcp:\n  imports:\n    local: []\n  deployments:\n    local:\n      - subdomain: example\n        agents: {Existing: {}}\n",
            ),
            (
                "other/exposure.yaml",
                "httpApi:\n  deployments:\n    local:\n      - domain: other.example\n        agents: {Other: {}}\nmcp:\n  deployments:\n    local:\n      - domain: other-mcp.example\n        agents: {Other: {}}\n",
            ),
        ];
        let raw = sources
            .into_iter()
            .map(|(source, contents)| {
                write(&root.join(source), contents);
                ApplicationWithSource::from_yaml_string(root.join(source), contents).unwrap()
            })
            .collect::<Vec<_>>();
        let preload = Application::preload_from_raw_apps(&raw)
            .into_product()
            .0
            .unwrap();
        let (application, _, errors) = Application::from_raw_apps(
            root.to_path_buf(),
            preload.application_name,
            preload.environments,
            preload.local_server,
            ComponentPresetSelector {
                environment: "local".parse().unwrap(),
                presets: vec![],
            },
            raw,
        )
        .into_product();
        assert!(errors.is_empty(), "{errors:?}");
        let application = application.unwrap();
        let root_manifest = root.join("application.yaml");
        let component = ComponentName("app:main".into());
        for (declaration, destination) in [
            (
                "components:\n  app:main:\n    dir: code\n    # template hint\n    env: {SOURCE: generated}\n",
                "components/main.yaml",
            ),
            ("components:\n  app:new: {dir: new}\n", "application.yaml"),
            ("agents:\n  Added: {}\n", "components/main.yaml"),
            (
                "componentTemplates:\n  custom: {env: {NEW: value}}\n",
                "settings/defaults.yaml",
            ),
            (
                "customCommands:\n  test: [{command: echo new}]\n",
                "settings/defaults.yaml",
            ),
            (
                "config:\n  local: {existing: 2}\n",
                "settings/defaults.yaml",
            ),
            ("config:\n  local: {added: 3}\n", "application.yaml"),
            ("mcp:\n  imports:\n    local: []\n", "api/exposure.yaml"),
            ("mcp:\n  deployments: {}\n", "application.yaml"),
            (
                "retryPolicyDefaults:\n  local: {}\n",
                "settings/defaults.yaml",
            ),
            ("version: {env: NEW_VERSION}\n", "settings/defaults.yaml"),
            (
                "localServer: {portsFile: ports.json}\n",
                "settings/defaults.yaml",
            ),
            (
                "bridge: {ts: {external: {outputDir: clients}}}\n",
                "settings/defaults.yaml",
            ),
            (
                "httpApi:\n  deployments:\n    local:\n      - subdomain: example\n        agents: {Added: {}}\n",
                "application.yaml",
            ),
            (
                "mcp:\n  deployments:\n    local:\n      - subdomain: example\n        agents: {Added: {}}\n",
                "application.yaml",
            ),
            (
                "httpApi:\n  deployments:\n    local:\n      - domain: other.example\n        agents: {Added: {}}\n",
                "application.yaml",
            ),
            (
                "mcp:\n  deployments:\n    local:\n      - domain: other-mcp.example\n        agents: {Added: {}}\n",
                "application.yaml",
            ),
            (
                "httpApi:\n  deployments:\n    local:\n      - subdomain: added\n        agents: {Added: {}}\n",
                "application.yaml",
            ),
        ] {
            let updates = super::plan_manifest_updates(
                Some(&application),
                &root_manifest,
                Some(&component),
                root,
                declaration,
            )
            .unwrap();
            assert_eq!(updates.len(), 1, "{declaration}");
            assert_eq!(updates[0].source, root.join(destination), "{declaration}");
            if declaration.contains("# template hint") {
                assert!(updates[0].value.contains("# template hint"));
            }
        }
        let updates = super::plan_manifest_updates(
            Some(&application), &root_manifest, Some(&component), root,
            "mcp:\n  imports:\n    local: []\n  deployments:\n    local:\n      - subdomain: example\n        agents: {Added: {}}\n",
        ).unwrap();
        assert_eq!(updates.len(), 2);
        for update in updates {
            let value: serde_yaml::Value = serde_yaml::from_str(&update.value).unwrap();
            if value["mcp"]["imports"].is_mapping() {
                assert_eq!(update.source, root.join("api/exposure.yaml"));
            } else {
                assert_eq!(update.source, root_manifest);
                assert!(value["mcp"]["deployments"]["local"][0]["agents"]["Added"].is_mapping());
            }
        }
        for (source, contents) in sources {
            assert_eq!(
                std::fs::read_to_string(root.join(source)).unwrap(),
                contents
            );
        }
    }

    #[test]
    fn template_agents_keep_existing_http_deployment_settings() {
        use crate::model::app::{Application, ComponentPresetSelector};
        use crate::model::app_raw::ApplicationWithSource;

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let manifest = root.join("golem.yaml");
        let original = "app: demo\nenvironments:\n  local: {server: local}\nlocalServer: {customRequestPort: 9823}\nhttpApi:\n  deployments:\n    local:\n      - subdomain: demo\n        openapiEndpoint: /custom-openapi\n        webhookUrl: /custom-hooks\n        agents: {Existing: {}}\n";
        write(&manifest, original);
        let load = |raw: Vec<ApplicationWithSource>, environment: &str| {
            let preload = Application::preload_from_raw_apps(&raw)
                .into_product()
                .0
                .unwrap();
            let (application, _, errors) = Application::from_raw_apps(
                root.to_path_buf(),
                preload.application_name,
                preload.environments,
                preload.local_server,
                ComponentPresetSelector {
                    environment: environment.parse().unwrap(),
                    presets: vec![],
                },
                raw,
            )
            .into_product();
            assert!(errors.is_empty(), "{errors:?}");
            application.unwrap()
        };
        let application = load(
            vec![ApplicationWithSource::from_yaml_string(manifest.clone(), original).unwrap()],
            "local",
        );
        let updates = super::plan_manifest_updates(
            Some(&application), &manifest, None, root,
            "httpApi:\n  deployments:\n    local:\n      - subdomain: demo\n        agents: {Added: {}}\n",
        ).unwrap();
        let merged =
            crate::app::edit::golem_yaml::merge_documents(original, &updates[0].value).unwrap();
        let merged = load(
            vec![ApplicationWithSource::from_yaml_string(manifest.clone(), &merged).unwrap()],
            "local",
        );
        let deployment = &merged
            .http_api_deployments(&"local".parse().unwrap())
            .unwrap()
            [&golem_common::model::domain_registration::Domain("demo.localhost:9823".into())]
            .value;
        assert_eq!(deployment.openapi_prefix, "/custom-openapi/");
        assert_eq!(deployment.webhooks_prefix, "/custom-hooks/");
        assert_eq!(
            deployment
                .agents
                .keys()
                .map(|name| name.0.as_str())
                .collect::<Vec<_>>(),
            vec!["Added", "Existing"]
        );
        assert_eq!(std::fs::read_to_string(&manifest).unwrap(), original);

        let original = "app: demo\nenvironments:\n  staging: {server: local}\n";
        write(&manifest, original);
        let application = load(
            vec![ApplicationWithSource::from_yaml_string(manifest.clone(), original).unwrap()],
            "staging",
        );
        let updates = super::plan_manifest_updates(
            Some(&application), &manifest, None, root,
            "environments:\n  local: {server: local}\n  cloud: {server: cloud}\nhttpApi:\n  deployments:\n    local:\n      - subdomain: demo\n        agents: {Added: {}}\n",
        ).unwrap();
        let mut merged = original.to_owned();
        for update in updates {
            assert_eq!(update.source, manifest);
            merged = crate::app::edit::golem_yaml::merge_documents(&merged, &update.value).unwrap();
        }
        let merged = load(
            vec![ApplicationWithSource::from_yaml_string(manifest.clone(), &merged).unwrap()],
            "local",
        );
        let deployments = merged
            .http_api_deployments(&"local".parse().unwrap())
            .unwrap();
        assert_eq!(deployments.len(), 1);
        assert!(
            deployments
                .values()
                .next()
                .unwrap()
                .value
                .agents
                .contains_key(&"Added".parse().unwrap())
        );
        assert_eq!(std::fs::read_to_string(&manifest).unwrap(), original);

        let included = root.join("api.yaml");
        let original = "app: demo\nenvironments:\n  local: {server: local}\nlocalServer: {customRequestPort: 9823}\nincludes: [api.yaml]\n";
        for (settings, scheme, webhook, openapi) in [
            ("", None, None, None),
            (
                "\n        scheme: http\n        webhookUrl: /webhooks/\n        openapiEndpoint: /",
                Some("http"),
                Some("/webhooks/"),
                Some("/"),
            ),
            (
                "\n        scheme: https\n        webhookUrl: /custom-hooks\n        openapiEndpoint: /custom-openapi",
                Some("https"),
                Some("/custom-hooks"),
                Some("/custom-openapi"),
            ),
        ] {
            let declarations = format!(
                "httpApi:\n  deployments:\n    local:\n      - domain: unrelated.localhost:9823\n        agents: {{}}\n      - domain: demo.localhost:9823{settings}\n        agents: {{Existing: {{}}}}\n"
            );
            write(&manifest, original);
            write(&included, &declarations);
            let application = load(
                vec![
                    ApplicationWithSource::from_yaml_file(&manifest).unwrap(),
                    ApplicationWithSource::from_yaml_file(&included).unwrap(),
                ],
                "local",
            );
            let updates = super::plan_manifest_updates(
                Some(&application), &manifest, None, root,
                "httpApi:\n  deployments:\n    local:\n      - subdomain: demo\n        agents: {Added: {}}\n",
            ).unwrap();
            assert_eq!(updates.len(), 1);
            assert_eq!(updates[0].source, manifest);
            let generated: serde_yaml::Value = serde_yaml::from_str(&updates[0].value).unwrap();
            let deployment = &generated["httpApi"]["deployments"]["local"][0];
            assert_eq!(deployment["scheme"].as_str(), scheme);
            assert_eq!(deployment["webhookUrl"].as_str(), webhook);
            assert_eq!(deployment["openapiEndpoint"].as_str(), openapi);

            let merged =
                crate::app::edit::golem_yaml::merge_documents(original, &updates[0].value).unwrap();
            let merged = load(
                vec![
                    ApplicationWithSource::from_yaml_string(manifest.clone(), &merged).unwrap(),
                    ApplicationWithSource::from_yaml_file(&included).unwrap(),
                ],
                "local",
            );
            let deployment = &merged
                .http_api_deployments(&"local".parse().unwrap())
                .unwrap()
                [&golem_common::model::domain_registration::Domain("demo.localhost:9823".into())]
                .value;
            assert_eq!(
                deployment
                    .agents
                    .keys()
                    .map(|name| name.0.as_str())
                    .collect::<Vec<_>>(),
                vec!["Added", "Existing"],
            );
            assert_eq!(std::fs::read_to_string(&manifest).unwrap(), original);
            assert_eq!(std::fs::read_to_string(&included).unwrap(), declarations);
        }

        let original = "app: demo\nenvironments:\n  custom:\n    server: {url: 'https://management.example.com', auth: {staticToken: token}}\nhttpApi:\n  deployments:\n    custom:\n      - domain: api.example.com\n        scheme: https\n        agents: {}\n";
        write(&manifest, original);
        let application = load(
            vec![ApplicationWithSource::from_yaml_file(&manifest).unwrap()],
            "custom",
        );
        let error = super::plan_manifest_updates(
            Some(&application), &manifest, None, root,
            "httpApi:\n  deployments:\n    custom:\n      - subdomain: demo\n        agents: {Added: {}}\n",
        ).unwrap_err();
        let validation = error
            .downcast_ref::<crate::app::error::AppValidationError>()
            .expect("Invalid domains must use the validation error channel");
        assert_eq!(validation.errors.len(), 1);
        assert!(validation.errors[0].contains("full domain instead"));
        assert_eq!(std::fs::read_to_string(&manifest).unwrap(), original);

        std::fs::remove_file(&manifest).unwrap();
        let error = super::plan_manifest_updates(
            Some(&application), &manifest, None, root,
            "httpApi:\n  deployments:\n    custom:\n      - domain: api.example.com\n        agents: {Added: {}}\n",
        ).unwrap_err();
        assert!(
            error
                .downcast_ref::<crate::app::error::AppValidationError>()
                .is_none()
        );
        assert!(error.to_string().contains("Failed to read to string"));
        assert!(error.to_string().contains("golem.yaml"));
    }

    #[test]
    fn template_plan_routes_each_declaration_to_its_manifest_source() {
        use crate::model::app::{Application, ComponentPresetSelector};
        use crate::model::app_raw::ApplicationWithSource;
        use golem_common::model::component::ComponentName;

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let sources = [
            (
                "application.yaml",
                "# root comment\nmanifestVersion: 2.0.0\napp: source-aware\nenvironments:\n  local: {server: local}\nconfig:\n  local: {first: 1}\nclean: [root-output]\nhttpApi:\n  deployments:\n    local:\n      - subdomain: source-aware\n        agents: {Root: {}}\nmcp:\n  deployments:\n    local:\n    - subdomain: source-aware\n      agents: {Root: {}}\n",
            ),
            (
                "declarations/component.yaml",
                "# component comment\ncomponents:\n  app:main: {dir: ../code, componentWasm: main.wasm}\n",
            ),
            (
                "settings/agents.yaml",
                "# agent comment\nagents:\n  Existing: {config: {unchanged: true}}\n  Other: {}\n  Root: {}\nversion: {env: APP_VERSION}\nlocalServer: {dataDir: server-data}\nbridge: {}\nconfig:\n  local: {second: 2}\nretryPolicyDefaults:\n  local: {}\nresourceDefaults:\n  local: {}\nclean: [settings-output]\n",
            ),
            (
                "api/exposure.yaml",
                "# deployment comment\nhttpApi:\n  deployments:\n    local:\n      - subdomain: source-aware\n        agents: {Existing: {}}\nmcp:\n  deployments:\n    local:\n      - subdomain: source-aware\n        agents: {Existing: {}}\n",
            ),
            (
                "api/extra.yaml",
                "httpApi:\n  deployments:\n    local:\n      - subdomain: source-aware\n        agents: {Other: {}}\nmcp:\n  deployments:\n    local:\n      - subdomain: source-aware\n        agents: {Other: {}}\n",
            ),
        ];
        let mut raw = sources
            .iter()
            .map(|(path, contents)| {
                let path = root.join(path);
                write(&path, contents);
                ApplicationWithSource::from_yaml_file(&path).unwrap()
            })
            .collect::<Vec<_>>();
        let producer_source = root.join("common/golem.yaml");
        let producer_manifest = "app: producer\nenvironments:\n  local: {server: local}\ncomponents:\n  app:foreign: {componentWasm: foreign.wasm}\ntools:\n  shell: {release: {account: owner@example.com, name: shell, version: 1.0.0}}\n";
        write(&producer_source, producer_manifest);
        let mut producer = ApplicationWithSource::from_yaml_file(&producer_source).unwrap();
        producer.application.app = None;
        producer.application.environments.clear();
        producer.development_root = Some((root.join("common"), Some("producer".into())));
        raw.push(producer);
        let installed_source = root.join("packages/package-manifest.json");
        raw.push(ApplicationWithSource {
            source: installed_source.clone(),
            application: serde_yaml::from_str(
                "components:\n  app:installed: {componentWasm: installed.wasm}\nagents:\n  Packaged: {}\n",
            ).unwrap(),
            package_source: true,
            development_root: None,
        });
        let preload = Application::preload_from_raw_apps(&raw)
            .into_product()
            .0
            .unwrap();
        let (application, _, errors) = Application::from_raw_apps(
            root.to_path_buf(),
            preload.application_name,
            preload.environments,
            preload.local_server,
            ComponentPresetSelector {
                environment: "local".parse().unwrap(),
                presets: vec![],
            },
            raw,
        )
        .into_product();
        assert!(errors.is_empty(), "{errors:?}");
        let application = application.unwrap();
        let generated = "components:\n  app:main: {dir: code}\n  app:new: {dir: new-code, componentWasm: new.wasm}\nagents:\n  Existing: {config: {sourcePath: literal}}\n  Added: {}\nhttpApi:\n  deployments:\n    local: [{subdomain: source-aware, agents: {Added: {}}}]\nmcp:\n  deployments:\n    local:\n      - subdomain: source-aware\n        agents:\n          Existing: {}\n      - subdomain: source-aware\n        agents: {Added: {}}\nclean: [generated-output]\nsecretDefaults:\n  local: {new: value}\nconfig:\n  local: {first: 3, second: 4, added: 5}\n";
        let root_manifest = root.join("application.yaml");
        let component = ComponentName("app:main".into());
        let generated = format!(
            "manifestVersion: 2.0.0\napp: source-aware\nversion: {{git: {{tagPattern: 'v*', hashFallback: true}}}}\nlocalServer: {{portsFile: ports.json}}\nbridge: {{ts: {{external: {{outputDir: clients}}}}}}\n{generated}retryPolicyDefaults:\n  local:\n    new: {{priority: 1, predicate: true, policy: never}}\nresourceDefaults:\n  local:\n    new: {{limit: {{type: Capacity, value: 10}}, enforcementAction: reject, unit: item, units: items}}\n"
        );
        for application_index in 0..2 {
            let mut builder = TemplatePlanBuilder::new();
            for update in super::plan_manifest_updates(
                Some(&application),
                &root_manifest,
                Some(&component),
                root,
                &generated,
            )
            .unwrap()
            {
                builder.add_manifest("mixed template", &update.source, &update.value);
            }
            let plan = builder.build();
            let (safe, unsafe_plan) = plan.partition();
            assert!(
                unsafe_plan.is_empty(),
                "{:?}",
                unsafe_plan.failed_plans().collect::<Vec<_>>()
            );
            for (path, step) in safe.file_steps() {
                let contents = match step {
                    super::SafeTemplatePlanStep::Create { new }
                    | super::SafeTemplatePlanStep::Merge { new, .. } => new,
                    super::SafeTemplatePlanStep::SkipSame { current } => current,
                };
                if application_index == 1 {
                    let current = std::fs::read_to_string(path).unwrap();
                    assert_eq!(
                        serde_yaml::from_str::<serde_yaml::Value>(contents).unwrap(),
                        serde_yaml::from_str::<serde_yaml::Value>(&current).unwrap(),
                        "{}",
                        path.display()
                    );
                }
                write(path, contents);
            }
        }
        let value = |path: &str| {
            serde_yaml::from_str::<serde_yaml::Value>(
                &std::fs::read_to_string(root.join(path)).unwrap(),
            )
            .unwrap()
        };
        let root_value = value("application.yaml");
        assert!(root_value["components"]["app:main"].is_null());
        assert_eq!(root_value["components"]["app:new"]["dir"], "new-code");
        assert!(root_value["agents"].is_null());
        assert_eq!(
            (
                root_value["clean"][0].as_str(),
                root_value["clean"][1].as_str(),
                root_value["mcp"]["deployments"]["local"]
                    .as_sequence()
                    .unwrap()
                    .len(),
            ),
            (Some("root-output"), Some("generated-output"), 3)
        );
        let root_deployments = root_value["httpApi"]["deployments"]["local"]
            .as_sequence()
            .unwrap();
        for name in ["Root", "Added"] {
            assert!(
                root_deployments
                    .iter()
                    .any(|entry| entry["agents"][name].is_mapping())
            );
        }
        for section in ["version", "localServer", "bridge"] {
            assert!(root_value[section].is_null());
        }
        assert_eq!(
            std::fs::read_to_string(&producer_source).unwrap(),
            producer_manifest
        );
        assert_eq!(root_value["secretDefaults"]["local"]["new"], "value");
        assert_eq!(root_value["config"]["local"]["first"], 3);
        assert_eq!(root_value["config"]["local"]["added"], 5);
        assert!(root_value["config"]["local"]["second"].is_null());
        let components = value("declarations/component.yaml");
        assert_eq!(components["components"]["app:main"]["dir"], "../code");
        assert!(components["agents"]["Added"].is_mapping());
        assert!(components["agents"]["Existing"].is_null());
        let agents = value("settings/agents.yaml");
        assert_eq!(agents["version"]["git"]["tagPattern"], "v*");
        assert_eq!(agents["localServer"]["portsFile"], "../ports.json");
        assert_eq!(
            agents["bridge"]["ts"]["external"]["outputDir"],
            "../clients"
        );
        assert_eq!(agents["config"]["local"]["second"], 4);
        for section in ["retryPolicyDefaults", "resourceDefaults"] {
            assert!(root_value[section].is_null());
            assert!(agents[section]["local"]["new"].is_mapping());
        }
        assert_eq!(
            agents["agents"]["Existing"]["config"]["sourcePath"],
            "literal"
        );
        assert_eq!(agents["agents"]["Existing"]["config"]["unchanged"], true);
        let api = value("api/exposure.yaml");
        let deployments = api["httpApi"]["deployments"]["local"]
            .as_sequence()
            .unwrap();
        assert!(
            deployments
                .iter()
                .any(|entry| entry["agents"]["Existing"].is_mapping())
        );
        assert!(
            !deployments
                .iter()
                .any(|entry| entry["agents"]["Added"].is_mapping())
        );
        for (path, contents) in &sources {
            assert!(
                std::fs::read_to_string(root.join(path))
                    .unwrap()
                    .contains(contents.lines().next().unwrap())
            );
            if path.starts_with("api/") {
                assert_eq!(std::fs::read_to_string(root.join(path)).unwrap(), *contents);
            }
        }
        let raw = sources
            .iter()
            .map(|(path, _)| ApplicationWithSource::from_yaml_file(&root.join(path)).unwrap())
            .collect::<Vec<_>>();
        let preload = Application::preload_from_raw_apps(&raw)
            .into_product()
            .0
            .unwrap();
        let (reloaded, _, errors) = Application::from_raw_apps(
            root.to_path_buf(),
            preload.application_name,
            preload.environments,
            preload.local_server,
            ComponentPresetSelector {
                environment: "local".parse().unwrap(),
                presets: vec![],
            },
            raw,
        )
        .into_product();
        assert!(errors.is_empty(), "{errors:?}");
        let reloaded = reloaded.unwrap();
        let environment = "local".parse().unwrap();
        let http = reloaded
            .http_api_deployments(&environment)
            .unwrap()
            .values()
            .next()
            .unwrap();
        let mcp = reloaded
            .mcp_deployments(&environment)
            .unwrap()
            .values()
            .next()
            .unwrap();
        for name in ["Root", "Existing", "Other", "Added"] {
            let name = name.parse().unwrap();
            assert!(http.value.agents.contains_key(&name));
            assert!(mcp.value.agents.contains_key(&name));
        }
        let clean = reloaded.common_clean();
        assert_eq!(clean.len(), 3);
        for path in ["root-output", "settings-output", "generated-output"] {
            assert!(clean.iter().any(|entry| entry.value == path));
        }
        assert!(!root.join("golem.yaml").exists());
        for name in ["app:foreign", "app:installed"] {
            let foreign = ComponentName(name.into());
            for manifest in [
                format!("components:\n  {name}: {{dir: common}}\n"),
                "agents:\n  Added: {}\n".into(),
            ] {
                assert!(
                    super::plan_manifest_updates(
                        Some(&application),
                        &root_manifest,
                        Some(&foreign),
                        root,
                        &manifest
                    )
                    .is_err()
                );
            }
        }
        for manifest in [
            "components:\n  app:installed: {}\n",
            "agents:\n  Packaged: {}\n",
        ] {
            assert!(
                super::plan_manifest_updates(
                    Some(&application),
                    &root_manifest,
                    None,
                    root,
                    manifest
                )
                .is_err()
            );
        }
        let plan_shell = |settings: &str| {
            super::plan_manifest_updates(
                Some(&application),
                &root_manifest,
                None,
                root,
                &format!(
                    "tools:\n  shell: {{release: {{account: owner@example.com, name: shell, {settings}}}\n"
                ),
            )
        };
        assert!(plan_shell("version: 1.0.0}").unwrap().is_empty());
        for different in [
            "version: 2.0.0}",
            "version: 1.0.0}, filesystemAccess: allowed",
        ] {
            assert!(
                plan_shell(different)
                    .unwrap_err()
                    .to_string()
                    .contains("not editable")
            );
        }
        assert!(!installed_source.exists());
        let new_manifest = "app: new-app\nhttpApi:\n  deployments:\n    local:\n      - subdomain: new-app # local URL hint\n";
        assert_eq!(
            super::plan_manifest_updates(None, &root_manifest, None, root, new_manifest).unwrap()
                [0]
            .value,
            new_manifest
        );
        assert!(
            super::plan_manifest_updates(
                Some(&application),
                &root_manifest,
                None,
                root,
                "agents:\n  Unassigned: {}\n"
            )
            .is_err()
        );
    }

    #[test]
    fn layout_upgrade_current_contents_follow_moves_and_rewrites() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        write(&root.join("tsconfig.json"), "{}");
        write(&root.join("module/go.mod"), "module app");
        write(
            &root.join("app.sbt"),
            "lazy val app = project\n  .in(file(\".\"))\n",
        );
        write(&root.join("package.json"), "{\"name\":\"app\"}");

        let mut upgrade = MultiComponentLayoutUpgradePlan::new();
        upgrade.add(MultiComponentLayoutUpgradePlanStep::move_file(
            root.join("tsconfig.json"),
            root.join("ts-main/tsconfig.json"),
        ));
        upgrade.add(MultiComponentLayoutUpgradePlanStep::move_dir(
            root.join("module"),
            root.join("go-main"),
        ));
        upgrade.add(MultiComponentLayoutUpgradePlanStep::Rewrite {
            path: root.join("app.sbt"),
            edit: TextEdit::ScalaSbtComponentDir {
                lazy_val: "app".to_string(),
                new_dir: "scala-main".to_string(),
            },
        });

        let current = |path: &str| upgrade.current_contents(&root.join(path)).unwrap();

        assert_eq!(current("ts-main/tsconfig.json").as_deref(), Some("{}"));
        assert_eq!(current("tsconfig.json"), None);
        assert_eq!(current("go-main/go.mod").as_deref(), Some("module app"));
        assert_eq!(current("module/go.mod"), None);
        assert_eq!(
            current("app.sbt").as_deref(),
            Some("lazy val app = project\n  .in(file(\"scala-main\"))\n")
        );
        assert_eq!(
            current("package.json").as_deref(),
            Some("{\"name\":\"app\"}")
        );
        assert_eq!(current("go-main/missing.go"), None);

        assert!(root.join("tsconfig.json").exists());
        assert!(!root.join("ts-main").exists());
        assert!(!root.join("go-main").exists());
    }

    #[test]
    fn layout_upgrade_reports_overlapping_moves() {
        let root = Path::new("/app");
        let move_step = |source: &str, target: &str| {
            MultiComponentLayoutUpgradePlanStep::move_file(root.join(source), root.join(target))
        };

        let mut upgrade = MultiComponentLayoutUpgradePlan::new();
        upgrade.add(move_step("src", "ts-a/src"));
        upgrade.add(move_step("tsconfig.json", "ts-a/tsconfig.json"));
        upgrade.add(move_step("src", "ts-b/src"));
        upgrade.add(move_step("Cargo.toml", "ts-a/tsconfig.json/x"));

        assert_eq!(
            upgrade.overlapping_moves(),
            vec![
                (root.join("src").as_path(), root.join("src").as_path()),
                (
                    root.join("ts-a/tsconfig.json").as_path(),
                    root.join("ts-a/tsconfig.json/x").as_path()
                ),
            ]
        );

        let mut disjoint = MultiComponentLayoutUpgradePlan::new();
        disjoint.add(move_step("src", "ts-a/src"));
        disjoint.add(move_step("tsconfig.json", "ts-a/tsconfig.json"));
        disjoint.add(move_step("target", "rust-a/target"));
        assert!(disjoint.overlapping_moves().is_empty());
    }

    #[test]
    fn template_plan_reads_moved_files_at_their_upgraded_place() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        write(&root.join("tsconfig.json"), "{\"a\":1}");

        let mut upgrade = MultiComponentLayoutUpgradePlan::new();
        upgrade.add(MultiComponentLayoutUpgradePlanStep::move_file(
            root.join("tsconfig.json"),
            root.join("ts-main/tsconfig.json"),
        ));

        let mut builder = TemplatePlanBuilder::with_layout_upgrade(upgrade);
        builder.add(
            "component",
            &InMemoryFs::from_files(BTreeMap::from([(
                root.join("ts-main/tsconfig.json"),
                "{\"a\":1}".to_string(),
            )])),
        );
        let plan = builder.build();

        assert!(matches!(
            plan.file_steps()
                .get(&root.join("ts-main/tsconfig.json"))
                .unwrap()
                .as_ref()
                .unwrap(),
            TemplatePlanStep::SkipSame { .. }
        ));
    }
}

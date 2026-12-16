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

mod agents;
mod go;
mod requirements;
mod rust;
mod skills;
mod ts;

pub(crate) use skills::{
    ClaudePathState, ClaudeSkillsContext, ClaudeSkillsSyncMode, SkillSyncTarget,
    create_claude_symlink_if_needed, map_embedded_skill_target_path, resolve_claude_skills_context,
    warn_claude_path_is_file,
};

use crate::app::build::check::requirements::{
    ToolRequirement, ToolRequirementCheck, ToolRequirementSeverity, VersionRange,
    tool_requirements_for_language,
};
use crate::app::build::go_toolchain::{GoToolchain, inspect_go_toolchain};
use crate::app::build::plan::{BuildRequirement, CommonDependencies};
use crate::app::context::{BuildContext, validated_to_anyhow};
use crate::app::edit::golem_yaml;
use crate::fs;
use crate::log::LogColorize;
use crate::model::app::ApplicationConfig;
use crate::model::language::GuestLanguage;
use crate::process::which;
use crate::sdk_overrides::sdk_overrides;
use crate::validation::ValidationBuilder;
use anyhow::{Context, anyhow, bail, ensure};
use regex::Regex;
use semver::{Version as SemVerVersion, VersionReq};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;
use version_compare::{Cmp, Version};

pub(super) fn check_requirement(
    requirement: &BuildRequirement,
    config: &ApplicationConfig,
) -> anyhow::Result<()> {
    if let BuildRequirement::ExistingFile {
        path,
        component,
        build_excluded,
    } = requirement
    {
        ensure!(
            path.is_file(),
            "Build requires existing file {} for component '{}'; {}",
            path.display(),
            component,
            if *build_excluded {
                "the selected steps exclude building it; run the build step first"
            } else {
                "the component has no build commands; supply the artifact or declare and run its build commands"
            },
        );
    }
    if matches!(requirement, BuildRequirement::ManagedGoToolchain) {
        inspect_go_toolchain(config)?;
    }
    // Ordinary command programs are resolved when their command executes. Only
    // dependency preparation requires these programs before execution starts.
    if let BuildRequirement::Preparation { preparation } = requirement {
        if !preparation.manifest().exists() {
            return Ok(());
        }
        let (program, directory) = match preparation {
            CommonDependencies::Npm(directory) => ("npm", directory),
            CommonDependencies::Moon(directory) => ("moon", directory),
            CommonDependencies::Go(_) => {
                inspect_go_toolchain(config)?;
                return Ok(());
            }
        };
        let resolved = crate::process::resolve_command_for_execution(program, Some(directory))
                .with_context(|| format!("Build requires program '{program}' in {}; install it or repair the build command", directory.display()))?;
        let path = if resolved.program.is_absolute() {
            resolved.program
        } else {
            directory.join(resolved.program)
        };
        ensure!(
            path.is_file(),
            "Build requires program '{program}', but {} is not a file; install it or repair the build command",
            path.display()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            ensure!(
                std::fs::metadata(&path)?.permissions().mode() & 0o111 != 0,
                "Build program {} is not executable",
                path.display()
            );
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum DependencyMatcherSemantics {
    Rust,
    TypeScript,
}

#[derive(Clone, Debug)]
enum ExpectedDependencyKind {
    ExactPath(String),
    ExactValue(String),
    SemanticCompatibleVersion {
        base_version: String,
        use_version_hint: bool,
    },
}

impl ExpectedDependencyKind {
    /// Semver-compatible match against the version embedded in `spec` (e.g. `"^4.4.3"`),
    /// proposing the project's own spec as the fix hint when one is missing/wrong.
    fn version_hint(spec: &str) -> Self {
        ExpectedDependencyKind::SemanticCompatibleVersion {
            base_version: extract_version(spec).unwrap_or_else(|| spec.to_string()),
            use_version_hint: true,
        }
    }

    /// Semver-compatible match against `base_version`, without a version hint.
    fn compatible(base_version: impl Into<String>) -> Self {
        ExpectedDependencyKind::SemanticCompatibleVersion {
            base_version: base_version.into(),
            use_version_hint: false,
        }
    }
}

/// Whether the build-check force-adds a dependency when it is missing (`Required`) or
/// only verifies/updates it when it is already present (`Optional`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DependencyPresence {
    Required,
    Optional,
}

#[derive(Debug, PartialEq, Eq)]
enum DependencySpecCompliance {
    Compatible,
    NeedsUpdate,
    SkipWarn(String),
}

#[derive(Clone, Debug)]
pub struct DependencyFixStep {
    pub path: PathBuf,
    pub current: String,
    pub new: String,
}

#[derive(Clone, Debug, Default)]
pub struct DependencyFixPlan {
    pub steps: Vec<DependencyFixStep>,
    pub warnings: Vec<String>,
}

impl DependencyFixPlan {
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }
}

pub fn check_build_tool_requirements<'a>(
    ctx: &BuildContext<'_>,
    components: impl Iterator<Item = &'a golem_common::model::component::ComponentName>,
) -> anyhow::Result<BTreeSet<&'static str>> {
    let selected_languages = component_languages(ctx, components);

    if selected_languages.is_empty() {
        return Ok(BTreeSet::new());
    }

    let mut requirements = BTreeMap::<&'static str, ToolRequirement>::new();
    for language in &selected_languages {
        for requirement in tool_requirements_for_language(*language) {
            requirements.insert(requirement.key, *requirement);
        }
    }

    let app_root_dir = ctx.application().app_root_dir();
    let mut validation = ValidationBuilder::new();
    let checked = requirements.keys().copied().collect();

    for requirement in requirements.into_values() {
        let result = check_tool_requirement(ctx, app_root_dir, requirement);
        validation.with_context(vec![("tool", requirement.name.to_string())], |validation| {
            if let Err(error) = result {
                match requirement.severity {
                    ToolRequirementSeverity::Required => validation.add_error(error.to_string()),
                    ToolRequirementSeverity::Recommended => validation.add_warn(error.to_string()),
                }
            }
        });
    }

    if selected_languages.contains(&GuestLanguage::Go)
        && let Some(sdk_path) = &sdk_overrides()?.go_sdk_path
        && let Err(error) = go::check_go_sdk_bindings(Path::new(sdk_path))
    {
        validation.add_error(format!("{error:#}"));
    }

    validated_to_anyhow(
        "Build tool requirements check failed",
        validation.build(()),
        None,
    )?;
    Ok(checked)
}

pub(crate) fn plan_dependency_fixes(
    ctx: &BuildContext<'_>,
    claude_skills_ctx: &ClaudeSkillsContext,
) -> anyhow::Result<DependencyFixPlan> {
    let mut plan = DependencyFixPlan::default();
    plan.steps
        .extend(plan_manifest_schema_reference_fix_steps(ctx)?);

    let selected_languages = component_languages(
        ctx,
        ctx.application_context().selected_component_names().iter(),
    );
    if selected_languages.is_empty() {
        return Ok(plan);
    }

    let overrides = sdk_overrides()?;

    if selected_languages.contains(&GuestLanguage::TypeScript)
        || selected_languages.contains(&GuestLanguage::Effect)
    {
        let mut npm_roots = BTreeMap::<&Path, BTreeSet<GuestLanguage>>::new();
        for name in ctx.application_context().selected_component_names() {
            let app = ctx.application();
            if let Some(language @ (GuestLanguage::TypeScript | GuestLanguage::Effect)) =
                app.component(name).guest_language()
            {
                npm_roots
                    .entry(app.component_build_root(name))
                    .or_default()
                    .insert(language);
            }
        }
        for (root, languages) in npm_roots {
            if let Some(step) =
                ts::plan_package_json_fix_step(root, overrides, &languages, &mut plan.warnings)?
            {
                plan.steps.push(step);
            }
        }
        let tsconfig_steps = ts::plan_tsconfig_fix_steps(ctx)?;
        plan.steps.extend(tsconfig_steps);
    }

    if selected_languages.contains(&GuestLanguage::Rust) {
        let rust_steps = rust::plan_rust_cargo_fix_steps(ctx, overrides, &mut plan.warnings)?;
        plan.steps.extend(rust_steps);
    }

    if selected_languages.contains(&GuestLanguage::Go) {
        let go_steps = go::plan_go_mod_fix_steps(ctx, overrides)?;
        plan.steps.extend(go_steps);
    }

    if let Some(step) = agents::plan_agents_md_fix_step(ctx, &selected_languages)? {
        plan.steps.push(step);
    }

    plan.steps.extend(skills::plan_skill_fix_steps(
        ctx,
        &selected_languages,
        claude_skills_ctx,
    )?);

    Ok(plan)
}

fn plan_manifest_schema_reference_fix_steps(
    ctx: &BuildContext<'_>,
) -> anyhow::Result<Vec<DependencyFixStep>> {
    let root = ctx.application().app_root_dir();
    let common_dir = ctx.application().absolute_on_demand_common_dir();
    ctx.application()
        .all_sources()
        .iter()
        // Generated common manifests use the schema supplied by their template.
        .filter(|path| {
            !fs::absolute_lexical_path_from_base_dir(path, root).starts_with(&common_dir)
        })
        .map(|path| {
            let current = fs::read_to_string(path)?;
            let new = golem_yaml::update_existing_schema_references(
                &current,
                crate::manifest_schema_version!(),
            );
            Ok((path, current, new))
        })
        .filter_map(|result: anyhow::Result<_>| match result {
            Ok((path, current, new)) if current != new => Some(Ok(DependencyFixStep {
                path: path.clone(),
                current,
                new,
            })),
            Ok(_) => None,
            Err(error) => Some(Err(error)),
        })
        .collect()
}

fn component_languages<'a>(
    ctx: &BuildContext<'_>,
    components: impl Iterator<Item = &'a golem_common::model::component::ComponentName>,
) -> BTreeSet<GuestLanguage> {
    components
        .filter_map(|component_name| ctx.application().component(component_name).guest_language())
        .collect()
}

fn check_tool_requirement(
    ctx: &BuildContext<'_>,
    project_dir: &Path,
    requirement: ToolRequirement,
) -> anyhow::Result<()> {
    match requirement.check {
        ToolRequirementCheck::CommandVersion { command, args } => {
            check_command_version(project_dir, requirement, command, args)
        }
        ToolRequirementCheck::RustTargetInstalled { target } => {
            check_rust_target(project_dir, requirement, target)
        }
        ToolRequirementCheck::GolemGoToolchain => {
            let toolchain = inspect_go_toolchain(ctx.application_config()).map_err(|err| {
                anyhow!(
                    "{} is not available: {}\nHint: {}",
                    requirement.name.log_color_error_highlight(),
                    err,
                    requirement.install_hint
                )
            })?;
            check_go_toolchain_version(project_dir, requirement, toolchain.as_ref())
        }
    }
}

fn check_go_toolchain_version(
    project_dir: &Path,
    requirement: ToolRequirement,
    toolchain: Option<&GoToolchain>,
) -> anyhow::Result<()> {
    let output_text = match toolchain {
        Some(toolchain) => {
            let output = Command::new(&toolchain.go)
                .current_dir(project_dir)
                .args(["version"])
                .output()
                .map_err(|err| {
                    anyhow!(
                        "{} failed to run ({}): {}\nHint: {}",
                        requirement.name.log_color_error_highlight(),
                        toolchain.go.display(),
                        err,
                        requirement.install_hint
                    )
                })?;
            String::from_utf8_lossy(&output.stdout).to_string()
        }
        // A missing toolchain is checked against the pinned release version.
        // Platform and download configuration checks do not prove installation will succeed.
        None => crate::versions::go_toolchain::TAG.to_string(),
    };

    let Some(range) = requirement.version_range else {
        return Ok(());
    };

    let version = extract_version_or_quoted_major(output_text.as_str()).ok_or_else(|| {
        anyhow!(
            "{} version could not be detected from output\nHint: {}",
            requirement.name.log_color_error_highlight(),
            requirement.install_hint
        )
    })?;

    verify_version_range(requirement.name, &version, range).map_err(|err| {
        anyhow!(
            "{} {}\nHint: {}",
            requirement.name.log_color_error_highlight(),
            err,
            requirement.install_hint
        )
    })
}

fn check_command_version(
    project_dir: &Path,
    requirement: ToolRequirement,
    command: &str,
    args: &[&str],
) -> anyhow::Result<()> {
    let output = Command::new(which(command)?)
        .current_dir(project_dir)
        .args(args)
        .output()
        .map_err(|err| {
            anyhow!(
                "{} is not available: {}\nHint: {}",
                requirement.name.log_color_error_highlight(),
                err,
                requirement.install_hint
            )
        })?;

    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            "command failed without output".to_string()
        };

        bail!(
            "{} failed to run: {}\nHint: {}",
            requirement.name.log_color_error_highlight(),
            detail,
            requirement.install_hint
        );
    }

    if let Some(range) = requirement.version_range {
        let output_text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let version = extract_version_or_quoted_major(output_text.as_str()).ok_or_else(|| {
            anyhow!(
                "{} version could not be detected from output\nHint: {}",
                requirement.name.log_color_error_highlight(),
                requirement.install_hint
            )
        })?;

        verify_version_range(requirement.name, &version, range).map_err(|err| {
            anyhow!(
                "{} {}\nHint: {}",
                requirement.name.log_color_error_highlight(),
                err,
                requirement.install_hint
            )
        })?;
    }

    Ok(())
}

fn check_rust_target(
    project_dir: &Path,
    requirement: ToolRequirement,
    target: &str,
) -> anyhow::Result<()> {
    let output = Command::new(which("rustc")?)
        .current_dir(project_dir)
        .args(["--target", target, "--print", "target-libdir"])
        .output()
        .map_err(|err| {
            anyhow!(
                "{} is not available: {}\nHint: {}",
                "rustc".log_color_error_highlight(),
                err,
                requirement.install_hint
            )
        })?;

    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("rustc could not resolve target library path for {target}")
        };
        bail!(
            "{} check failed: {}\nHint: {}",
            requirement.name.log_color_error_highlight(),
            detail,
            requirement.install_hint
        );
    }

    let target_libdir = parse_target_libdir(output.stdout.as_slice())
        .map_err(|err| {
            anyhow!(
                "{} check failed: {}\nHint: {}",
                requirement.name.log_color_error_highlight(),
                err,
                requirement.install_hint
            )
        })?
        .ok_or_else(|| {
            anyhow!(
                "{} check failed: rustc returned an empty target library path for {}\nHint: {}",
                requirement.name.log_color_error_highlight(),
                target,
                requirement.install_hint
            )
        })?;

    let target_libdir_path = PathBuf::from(target_libdir);
    if !target_libdir_path.is_dir() {
        bail!(
            "{} is missing (target library directory does not exist: {})\nHint: {}",
            requirement.name.log_color_error_highlight(),
            target_libdir_path.display(),
            requirement.install_hint
        );
    }

    if !target_libdir_has_rust_target_libs(&target_libdir_path)? {
        bail!(
            "{} is missing (target library directory has no Rust target libraries: {})\nHint: {}",
            requirement.name.log_color_error_highlight(),
            target_libdir_path.display(),
            requirement.install_hint
        );
    }

    Ok(())
}

fn parse_target_libdir(stdout: &[u8]) -> anyhow::Result<Option<String>> {
    let text = String::from_utf8(stdout.to_vec()).map_err(|err| {
        anyhow!(
            "rustc returned non-UTF-8 output for target library path: {}",
            err
        )
    })?;

    Ok(text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.to_string()))
}

fn target_libdir_has_rust_target_libs(path: &Path) -> anyhow::Result<bool> {
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let file_name = entry.file_name();
        let file_name = file_name.to_string_lossy();

        if file_name.ends_with(".rlib") || file_name.ends_with(".rmeta") {
            return Ok(true);
        }
    }

    Ok(false)
}

fn extract_version(output: &str) -> Option<String> {
    let regex = Regex::new(r"([0-9]+\.[0-9]+(?:\.[0-9]+)?)").ok()?;
    regex
        .captures(output)
        .and_then(|captures| captures.get(1))
        .map(|matched| matched.as_str().to_string())
}

/// Like [`extract_version`], but also accepts a quoted bare major version, which current
/// JDKs print (`openjdk version "27"`). Used for tool `--version` output; dependency spec
/// checks keep the stricter [`extract_version`].
fn extract_version_or_quoted_major(output: &str) -> Option<String> {
    extract_version(output).or_else(|| {
        let regex = Regex::new(r#""([0-9]+)""#).ok()?;
        regex
            .captures(output)
            .and_then(|captures| captures.get(1))
            .map(|matched| matched.as_str().to_string())
    })
}

fn verify_version_range(name: &str, actual: &str, range: VersionRange) -> anyhow::Result<()> {
    let actual = Version::from(actual)
        .ok_or_else(|| anyhow!("detected version '{actual}' for {name} is not parseable"))?;

    if let Some(min_inclusive) = range.min_inclusive {
        let min = Version::from(min_inclusive)
            .ok_or_else(|| anyhow!("minimum version '{min_inclusive}' is not parseable"))?;

        if matches!(actual.compare(&min), Cmp::Lt) {
            bail!(
                "is too old: detected {}, expected {}",
                actual,
                version_range_to_text(range)
            );
        }
    }

    if let Some(max_exclusive) = range.max_exclusive {
        let max = Version::from(max_exclusive)
            .ok_or_else(|| anyhow!("maximum version '{max_exclusive}' is not parseable"))?;

        if !matches!(actual.compare(&max), Cmp::Lt) {
            bail!(
                "is too new: detected {}, expected {}",
                actual,
                version_range_to_text(range)
            );
        }
    }

    Ok(())
}

fn version_range_to_text(range: VersionRange) -> String {
    match (range.min_inclusive, range.max_exclusive) {
        (Some(min), Some(max)) => format!(">= {min}, < {max}"),
        (Some(min), None) => format!(">= {min}"),
        (None, Some(max)) => format!("< {max}"),
        (None, None) => "any version".to_string(),
    }
}

fn evaluate_dependency_spec_compliance(
    found_text: &str,
    expected: &ExpectedDependencyKind,
    semantics: DependencyMatcherSemantics,
) -> anyhow::Result<DependencySpecCompliance> {
    match expected {
        ExpectedDependencyKind::ExactPath(expected_path) => {
            if resolve_local_ts_dependency_path(found_text)?
                == resolve_local_ts_dependency_path(expected_path)?
            {
                Ok(DependencySpecCompliance::Compatible)
            } else {
                Ok(DependencySpecCompliance::NeedsUpdate)
            }
        }
        ExpectedDependencyKind::ExactValue(expected_value) => {
            if found_text == expected_value {
                Ok(DependencySpecCompliance::Compatible)
            } else if ["file:", "link:", "portal:"]
                .iter()
                .any(|prefix| found_text.starts_with(prefix))
            {
                Ok(DependencySpecCompliance::SkipWarn(format!(
                    "Skipped dependency check for local package spec '{}'",
                    found_text
                )))
            } else {
                Ok(DependencySpecCompliance::NeedsUpdate)
            }
        }
        ExpectedDependencyKind::SemanticCompatibleVersion {
            base_version,
            use_version_hint,
        } => {
            if *use_version_hint {
                let Some(actual_version) = extract_version(found_text) else {
                    return Ok(DependencySpecCompliance::SkipWarn(format!(
                        "Skipped dependency check for complex version spec '{}'",
                        found_text
                    )));
                };

                if verify_semantic_version_compatible_with_base(base_version, &actual_version)
                    .is_ok()
                {
                    return Ok(DependencySpecCompliance::Compatible);
                }

                return Ok(DependencySpecCompliance::NeedsUpdate);
            }

            if !looks_semver_compatible_spec(found_text) {
                return Ok(DependencySpecCompliance::SkipWarn(format!(
                    "Skipped dependency check for complex version spec '{}'",
                    found_text
                )));
            }

            if verify_semantic_version_compatibility(base_version, found_text, semantics).is_ok() {
                Ok(DependencySpecCompliance::Compatible)
            } else {
                Ok(DependencySpecCompliance::NeedsUpdate)
            }
        }
    }
}

fn verify_semantic_version_compatible_with_base(
    base_version: &str,
    actual_version: &str,
) -> anyhow::Result<()> {
    let expected_version = SemVerVersion::parse(base_version).map_err(|err| {
        anyhow!(
            "expected version '{}' has invalid semver format: {}",
            base_version,
            err
        )
    })?;
    let actual_version = SemVerVersion::parse(actual_version).map_err(|err| {
        anyhow!(
            "detected version '{}' has invalid semver format: {}",
            actual_version,
            err
        )
    })?;

    let compatible_with_expected =
        VersionReq::parse(&format!("^{}", expected_version)).map_err(|err| {
            anyhow!(
                "failed to build semantic compatibility requirement from '{}': {}",
                expected_version,
                err
            )
        })?;

    if compatible_with_expected.matches(&actual_version) {
        Ok(())
    } else {
        bail!(
            "semantic version incompatibility: detected {}, expected compatible with ^{}",
            actual_version,
            expected_version
        )
    }
}

fn verify_semantic_version_compatibility(
    base_version: &str,
    actual_spec: &str,
    semantics: DependencyMatcherSemantics,
) -> anyhow::Result<()> {
    let expected_version = SemVerVersion::parse(base_version).map_err(|err| {
        anyhow!(
            "expected version '{}' has invalid semver format: {}",
            base_version,
            err
        )
    })?;

    let actual_req = parse_semver_requirement(actual_spec, semantics)?;

    if actual_req.matches(&expected_version) {
        Ok(())
    } else {
        bail!(
            "semantic version incompatibility: requirement '{}' does not match expected base version {}",
            actual_spec,
            expected_version
        )
    }
}

fn parse_semver_requirement(
    spec: &str,
    semantics: DependencyMatcherSemantics,
) -> anyhow::Result<VersionReq> {
    if SemVerVersion::parse(spec).is_ok() {
        let normalized = match semantics {
            DependencyMatcherSemantics::Rust => format!("^{spec}"),
            DependencyMatcherSemantics::TypeScript => format!("={spec}"),
        };

        return VersionReq::parse(normalized.as_str()).map_err(|err| {
            anyhow!(
                "invalid semantic version requirement '{}': {}",
                normalized,
                err
            )
        });
    }

    VersionReq::parse(spec)
        .map_err(|err| anyhow!("invalid semantic version requirement '{}': {}", spec, err))
}

fn looks_semver_compatible_spec(spec: &str) -> bool {
    SemVerVersion::parse(spec).is_ok() || VersionReq::parse(spec).is_ok()
}

fn normalize_ts_dependency_path(path: &str) -> anyhow::Result<String> {
    let path = path
        .strip_prefix("file://")
        .or_else(|| path.strip_prefix("file:"))
        .unwrap_or(path);
    let normalized: PathBuf = fs::normalize_path_lexically(Path::new(path));
    Ok(fs::path_to_str(&normalized)?.to_string())
}

fn resolve_local_ts_dependency_path(path: &str) -> anyhow::Result<String> {
    let normalized = normalize_ts_dependency_path(path)?;
    let path = PathBuf::from(&normalized);
    if path.is_absolute() {
        return Ok(normalized);
    }

    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    normalize_ts_dependency_path(fs::path_to_str(&cwd.join(path))?)
}

fn expected_dependency_value(expected: &ExpectedDependencyKind) -> String {
    match expected {
        ExpectedDependencyKind::ExactPath(path) | ExpectedDependencyKind::ExactValue(path) => {
            path.clone()
        }
        ExpectedDependencyKind::SemanticCompatibleVersion {
            base_version,
            use_version_hint: _,
        } => base_version.clone(),
    }
}

#[cfg(test)]
mod test {
    use super::{
        DependencyMatcherSemantics, DependencySpecCompliance, ExpectedDependencyKind,
        evaluate_dependency_spec_compliance, extract_version_or_quoted_major,
        verify_semantic_version_compatibility, verify_version_range,
    };
    use crate::app::build::check::requirements::VersionRange;
    use crate::fs;
    use pretty_assertions::assert_eq;
    use test_r::test;

    #[test]
    fn version_or_quoted_major_is_extracted_from_version_outputs() {
        for (output, expected) in [
            (
                "openjdk version \"27\" 2026-09-15\nOpenJDK Runtime Environment Homebrew (build 27)",
                "27",
            ),
            (
                "openjdk version \"21.0.8\" 2025-07-15\nOpenJDK Runtime Environment (build 21.0.8+9)",
                "21.0.8",
            ),
            ("java version \"1.8.0_451\"", "1.8.0"),
            ("go version go1.25.1 linux/amd64", "1.25.1"),
        ] {
            assert_eq!(
                extract_version_or_quoted_major(output).as_deref(),
                Some(expected),
                "{output}"
            );
        }
        assert_eq!(extract_version_or_quoted_major("no version here"), None);
        verify_version_range("Java", "27", VersionRange::at_least("17")).unwrap();
        assert!(verify_version_range("Java", "11", VersionRange::at_least("17")).is_err());
    }

    #[test]
    fn dependency_version_check_accepts_semantic_compatible_version() {
        verify_semantic_version_compatibility("2.3.4", "2.0.1", DependencyMatcherSemantics::Rust)
            .unwrap();
    }

    #[test]
    fn dependency_version_check_accepts_semantic_compatible_requirement() {
        verify_semantic_version_compatibility("2.3.1", "^2.0.0", DependencyMatcherSemantics::Rust)
            .unwrap();
    }

    #[test]
    fn dependency_version_check_rejects_semantic_incompatible_version() {
        assert!(
            verify_semantic_version_compatibility(
                "2.0.0",
                "3.0.0",
                DependencyMatcherSemantics::Rust,
            )
            .is_err()
        );
    }

    #[test]
    fn dependency_version_check_rejects_semantic_incompatible_requirement() {
        assert!(
            verify_semantic_version_compatibility(
                "2.0.0",
                "~1.9.0",
                DependencyMatcherSemantics::Rust,
            )
            .is_err()
        );
    }

    #[test]
    fn dependency_version_check_applies_typescript_bare_exact_semantics() {
        assert!(
            verify_semantic_version_compatibility(
                "2.0.0",
                "2.0.1",
                DependencyMatcherSemantics::TypeScript,
            )
            .is_err()
        );
    }

    #[test]
    fn dependency_version_check_applies_rust_bare_caret_semantics() {
        verify_semantic_version_compatibility("2.0.1", "2.0.0", DependencyMatcherSemantics::Rust)
            .unwrap();
    }

    #[test]
    fn ts_non_sdk_semantic_check_accepts_newer_compatible_range_by_version_hint() {
        let compliance = evaluate_dependency_spec_compliance(
            "^4.60.1",
            &ExpectedDependencyKind::SemanticCompatibleVersion {
                base_version: "4.50.1".to_string(),
                use_version_hint: true,
            },
            DependencyMatcherSemantics::TypeScript,
        )
        .unwrap();

        assert_eq!(compliance, DependencySpecCompliance::Compatible);
    }

    #[test]
    fn ts_path_comparison_accepts_relative_file_path_equivalent_to_absolute_override() {
        let cwd = std::env::current_dir().unwrap();
        let sdk_path_buf = cwd.join("sdks/ts/packages/golem-ts-sdk");
        let sdk_path = fs::path_to_str(&sdk_path_buf).expect("sdk path must be valid UTF-8");
        let found = format!(
            "file:{}",
            sdk_path.replace(
                "/workspace/golem-alt-00/",
                "/workspace/golem-alt-00/../golem-alt-00/"
            )
        );
        let expected = format!("file:{sdk_path}");

        let compliance = evaluate_dependency_spec_compliance(
            &found,
            &ExpectedDependencyKind::ExactPath(expected),
            DependencyMatcherSemantics::TypeScript,
        )
        .unwrap();

        assert_eq!(compliance, DependencySpecCompliance::Compatible);
    }

    #[test]
    fn ts_exact_value_requires_the_pinned_version() {
        let expected = ExpectedDependencyKind::ExactValue("4.0.0-beta.98".to_string());

        assert_eq!(
            evaluate_dependency_spec_compliance(
                "4.0.0-beta.98",
                &expected,
                DependencyMatcherSemantics::TypeScript,
            )
            .unwrap(),
            DependencySpecCompliance::Compatible
        );
        assert_eq!(
            evaluate_dependency_spec_compliance(
                "^4.0.0-beta.98",
                &expected,
                DependencyMatcherSemantics::TypeScript,
            )
            .unwrap(),
            DependencySpecCompliance::NeedsUpdate
        );
    }
}

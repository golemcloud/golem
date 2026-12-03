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

use crate::app::build::go_inputs;
use crate::app::build::go_toolchain::{GoToolchain, ensure_go_toolchain};
use crate::app::build::task_result_marker::{
    AssemblePythonCommandMarkerHash, GenerateQuickJSCrateCommandMarkerHash,
    GenerateQuickJSDTSCommandMarkerHash, GoModDepsMarkerHash,
    InjectToPrebuiltQuickJsCommandMarkerHash, MoonSyncDepsMarkerHash, NpmInstallDepsMarkerHash,
    PreinitializeJsCommandMarkerHash, ResolvedExternalCommandMarkerHash, TaskResultMarker,
};
use crate::app::build::up_to_date_check::new_task_up_to_date_check;
use crate::app::context::BuildContext;
use crate::app::error::CustomCommandError;
use crate::fs;
use crate::log::{LogColorize, LogIndent, log_action, log_skipping_up_to_date, log_warn_action};
use crate::model::app_raw;
use crate::model::app_raw::{
    AssemblePython, GenerateQuickJSCrate, GenerateQuickJSDTS, InjectToPrebuiltQuickJs,
    PreinitializeJs,
};
use crate::model::language::GuestLanguage;
use crate::process::{CommandExt, normalized_program_name, resolve_command_for_execution, which};
use crate::sdk_overrides::sdk_overrides;
use anyhow::{Context as AnyhowContext, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use golem_common::model::component::ComponentName;
use std::path::Path;
use tokio::process::Command;
use wasm_rquickjs::{EmbeddingMode, JsModuleSpec};

pub async fn execute_build_command(
    ctx: &BuildContext<'_>,
    component_name: &ComponentName,
    command: &app_raw::BuildCommand,
) -> anyhow::Result<()> {
    let component = ctx.application().component(component_name);
    let base_build_dir = component.component_dir().to_path_buf();
    let go_component = component.guest_language() == Some(GuestLanguage::Go);
    match command {
        app_raw::BuildCommand::External(external_command) => {
            execute_external_command(
                ctx,
                &base_build_dir,
                external_command,
                go_component,
                ctx.application().component_build_root(component_name),
            )
            .await
        }
        app_raw::BuildCommand::QuickJSCrate(command) => {
            execute_quickjs_create(ctx, &base_build_dir, command)
        }
        app_raw::BuildCommand::QuickJSDTS(command) => {
            execute_quickjs_d_ts(ctx, &base_build_dir, command)
        }
        app_raw::BuildCommand::InjectToPrebuiltQuickJs(command) => {
            execute_inject_to_prebuilt_quick_js(ctx, &base_build_dir, command)
        }
        app_raw::BuildCommand::PreinitializeJs(command) => {
            execute_preinitialize_js(ctx, component_name, &base_build_dir, command).await
        }
        app_raw::BuildCommand::AssemblePython(command) => {
            execute_assemble_python(ctx, &base_build_dir, command).await
        }
    }
}

async fn execute_assemble_python(
    ctx: &BuildContext<'_>,
    base_build_dir: &Path,
    command: &AssemblePython,
) -> anyhow::Result<()> {
    let base_build_dir = Utf8Path::from_path(base_build_dir).unwrap();
    let source_dir = base_build_dir.join(&command.assemble_python);
    let pyproject = base_build_dir.join(&command.pyproject);
    let output = base_build_dir.join(&command.into);
    // An output inside the source directory would become one of the inputs
    // of the next build. Symbolic links are resolved, so that a directory
    // alias of the sources does not hide the overlap.
    if fs::path_starts_with_normalized(
        &fs::resolve_path(output.as_std_path())?,
        &fs::resolve_path(source_dir.as_std_path())?,
    ) {
        bail!(
            "the `assemblePython` output {output} is inside the source directory {source_dir}; \
             set `into` to a path outside it, such as one in the golem-temp directory"
        );
    }
    let wheel = python_sdk_wheel()?;
    let wheel_bytes = fs::read(&wheel).with_context(|| {
        format!(
            "cannot read the Python SDK wheel {wheel}; build it with \
             `cargo make python-sdk-wheel` in a Golem checkout"
        )
    })?;
    let wheel_digest = blake3::hash(&wheel_bytes).to_hex().to_string();

    let source_files = python_source_files(source_dir.as_std_path());

    new_task_up_to_date_check(ctx)
        .with_task_result_marker(AssemblePythonCommandMarkerHash {
            build_dir: base_build_dir.as_std_path(),
            command,
            source_files: &source_files,
            sdk_wheel: &wheel_digest,
        })?
        .with_sources(|| [&source_dir, &pyproject, &wheel])
        .with_targets(|| [&output])
        .run_async_or_skip(
            || async {
                log_action(
                    "Assembling",
                    format!(
                        "Python modules in {} into {}",
                        source_dir.log_color_highlight(),
                        output.log_color_highlight()
                    ),
                );
                let _indent = LogIndent::new();

                check_python_dependencies(&pyproject)?;
                let sdk = golem_python_assembler::read_sdk_wheel(wheel.as_std_path()).await?;
                let modules = command
                    .modules
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>();
                let component = golem_python_assembler::build(
                    sdk.prepared(),
                    &golem_python_assembler::Application {
                        sdk_dir: sdk.sdk_dir(),
                        source_dir: source_dir.as_std_path(),
                        entry_modules: &modules,
                    },
                )
                .await?;

                // Replace the output only after the build succeeded, so a failed
                // build keeps the last valid component.
                fs::create_dir_all(fs::parent_or_err(output.as_std_path())?)?;
                let staged = Utf8PathBuf::from(format!("{output}.partial"));
                fs::write(&staged, &component)?;
                fs::rename(&staged, &output)
            },
            || {
                log_skipping_up_to_date(format!(
                    "assembling Python modules in {} into {}",
                    source_dir.log_color_highlight(),
                    output.log_color_highlight()
                ));
            },
        )
        .await
}

/// The paths of the files in a Python source directory, relative to it and
/// sorted.
///
/// The modification-time check sees edited and added files, but not removed
/// or renamed ones, so the task marker also covers this list.
fn python_source_files(source_dir: &Path) -> Vec<String> {
    walkdir::WalkDir::new(source_dir)
        .sort_by_file_name()
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| !entry.file_type().is_dir())
        .filter_map(|entry| {
            entry
                .path()
                .strip_prefix(source_dir)
                .ok()
                .map(|path| path.to_string_lossy().into_owned())
        })
        .collect()
}

/// The `golem-py-sdk` wheel that Python components build with.
fn python_sdk_wheel() -> anyhow::Result<Utf8PathBuf> {
    match &sdk_overrides()?.python_sdk_wheel {
        Some(wheel) => Ok(Utf8PathBuf::from(wheel)),
        None => bail!(
            "the {} {} wheel is not published yet; build it with `cargo make python-sdk-wheel` \
             in a Golem checkout and set GOLEM_PYTHON_SDK_WHEEL to its path",
            golem_python_assembler::DISTRIBUTION,
            golem_python_assembler::sdk_version()
        ),
    }
}

/// Fails when `pyproject.toml` declares a dependency other than the SDK, or
/// a package source.
///
/// Python components contain only the application's modules and the SDK;
/// third-party packages are not assembled into them. The SDK always comes
/// from the wheel that the CLI builds with, so a project cannot select another
/// source for it.
fn check_python_dependencies(pyproject: &Utf8Path) -> anyhow::Result<()> {
    let text = fs::read_to_string(pyproject)?;
    let manifest: toml::Table =
        toml::from_str(&text).with_context(|| format!("{pyproject} is not valid TOML"))?;
    if let Some(uv) = manifest
        .get("tool")
        .and_then(|tool| tool.get("uv"))
        .and_then(toml::Value::as_table)
    {
        // Only the setting names go into the error: source values can contain
        // index or Git credentials.
        let mut declared = Vec::new();
        if let Some(sources) = uv.get("sources").and_then(toml::Value::as_table) {
            declared.extend(
                sources
                    .keys()
                    .map(|name| format!("`tool.uv.sources.{name}`")),
            );
        }
        for key in ["index", "index-url", "extra-index-url", "find-links"] {
            if uv.contains_key(key) {
                declared.push(format!("`tool.uv.{key}`"));
            }
        }
        if !declared.is_empty() {
            bail!(
                "{pyproject} declares the package source {}, but Python components build only \
                 with the {} wheel of the Golem CLI; remove it. To build with a local SDK wheel, \
                 set GOLEM_PYTHON_SDK_WHEEL instead",
                declared.join(", "),
                golem_python_assembler::DISTRIBUTION
            );
        }
    }
    let dependencies = match manifest
        .get("project")
        .and_then(|project| project.get("dependencies"))
    {
        None => return Ok(()),
        Some(toml::Value::Array(dependencies)) => dependencies,
        Some(_) => bail!("`project.dependencies` in {pyproject} is not a list"),
    };
    let sdk = format!(
        "{}=={}",
        golem_python_assembler::DISTRIBUTION,
        golem_python_assembler::sdk_version()
    );
    let mut rejected = Vec::new();
    for dependency in dependencies {
        let Some(requirement) = dependency.as_str() else {
            bail!("`project.dependencies` in {pyproject} contains a value that is not a string");
        };
        let name_end = requirement
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
            .unwrap_or(requirement.len());
        let name = normalized_python_name(&requirement[..name_end]);
        let specifier: String = requirement[name_end..]
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        // A direct reference (`name @ URL`) can contain credentials, so the
        // error shows only that the requirement has one.
        let shown = if specifier.contains('@') {
            format!("{} @ <URL omitted>", &requirement[..name_end])
        } else {
            requirement.to_owned()
        };
        if name != golem_python_assembler::DISTRIBUTION {
            rejected.push(format!("`{shown}`"));
        } else if specifier != format!("=={}", golem_python_assembler::sdk_version()) {
            bail!(
                "{pyproject} requires `{shown}`, but this Golem CLI builds with `{sdk}`; \
                 change the requirement to `{sdk}`"
            );
        }
    }
    if !rejected.is_empty() {
        bail!(
            "{pyproject} depends on {}, but Python components cannot contain third-party \
             packages yet; remove them from `project.dependencies`, which may list only `{sdk}`",
            rejected.join(", ")
        );
    }
    Ok(())
}

/// Normalizes a Python distribution name as PEP 503 does.
fn normalized_python_name(name: &str) -> String {
    let mut normalized = String::with_capacity(name.len());
    let mut separator = false;
    for c in name.chars() {
        if matches!(c, '-' | '_' | '.') {
            separator = true;
        } else {
            if separator && !normalized.is_empty() {
                normalized.push('-');
            }
            separator = false;
            normalized.push(c.to_ascii_lowercase());
        }
    }
    normalized
}

fn execute_inject_to_prebuilt_quick_js(
    ctx: &BuildContext<'_>,
    base_build_dir: &Path,
    command: &InjectToPrebuiltQuickJs,
) -> anyhow::Result<()> {
    let base_build_dir = Utf8Path::from_path(base_build_dir).unwrap();
    let base_wasm = base_build_dir.join(&command.inject_to_prebuilt_quickjs);
    let js_module = base_build_dir.join(&command.module);
    let target = base_build_dir.join(&command.into);

    new_task_up_to_date_check(ctx)
        .with_task_result_marker(InjectToPrebuiltQuickJsCommandMarkerHash {
            build_dir: base_build_dir.as_std_path(),
            command,
        })?
        .with_sources(|| [&base_wasm, &js_module])
        .with_targets(|| [&target])
        .run_or_skip(
            || {
                log_action(
                    "Injecting",
                    format!(
                        "JS module {} into QuickJS WASM {}",
                        js_module.log_color_highlight(),
                        base_wasm.log_color_highlight()
                    ),
                );
                let _indent = LogIndent::new();

                let js_source = std::fs::read_to_string(&js_module)
                    .with_context(|| format!("Failed to read JS module from {js_module}"))?;

                fs::create_dir_all(fs::parent_or_err(target.as_std_path())?)?;

                wasm_rquickjs::inject_js_into_component(&base_wasm, &target, &[&js_source])
                    .context("Failed to inject JS into QuickJS WASM component")
            },
            || {
                log_skipping_up_to_date(format!(
                    "injecting JS module {} into QuickJS WASM {}",
                    js_module.log_color_highlight(),
                    base_wasm.log_color_highlight()
                ));
            },
        )
}

async fn execute_preinitialize_js(
    ctx: &BuildContext<'_>,
    component_name: &ComponentName,
    base_build_dir: &Path,
    command: &PreinitializeJs,
) -> anyhow::Result<()> {
    let base_build_dir = Utf8Path::from_path(base_build_dir).unwrap();
    let input = base_build_dir.join(&command.preinitialize_js);
    let js_module = base_build_dir.join(&command.module);
    let output = base_build_dir.join(&command.into);

    new_task_up_to_date_check(ctx)
        .with_task_result_marker(PreinitializeJsCommandMarkerHash {
            build_dir: base_build_dir.as_std_path(),
            command,
        })?
        .with_sources(|| [&input, &js_module])
        .with_targets(|| [&output])
        .run_async_or_skip(
            || async {
                log_action(
                    "Pre-initializing",
                    format!(
                        "JS component {} into {}",
                        input.log_color_highlight(),
                        output.log_color_highlight()
                    ),
                );
                let _indent = LogIndent::new();

                let source = std::fs::read_to_string(&js_module)
                    .with_context(|| format!("Failed to read JS module from {js_module}"))?;
                fs::create_dir_all(fs::parent_or_err(output.as_std_path())?)?;
                let result = golem_common::javascript::preinitialize_js(
                    component_name,
                    &input,
                    &output,
                    source,
                    Some(&ctx.application_context().js_compilation_cache_dir),
                )
                .await?;
                if let Some(stats) = result.compilation_cache {
                    log_action(
                        "Compilation cache",
                        format!("{} hits, {} misses", stats.hits, stats.misses),
                    );
                }
                Ok(())
            },
            || {
                log_skipping_up_to_date(format!(
                    "pre-initializing JS component {} into {}",
                    input.log_color_highlight(),
                    output.log_color_highlight()
                ));
            },
        )
        .await
}

pub async fn execute_custom_command(
    ctx: &BuildContext<'_>,
    command_name: &str,
) -> Result<(), CustomCommandError> {
    let all_custom_commands = ctx.application().all_custom_commands();
    if !all_custom_commands.contains(command_name) {
        return Err(CustomCommandError::CommandNotFound);
    }

    log_action(
        "Executing",
        format!("custom command {}", command_name.log_color_highlight()),
    );
    let _indent = LogIndent::new();

    let common_custom_commands = ctx.application().common_custom_commands();
    if let Some(command) = common_custom_commands.get(command_name) {
        log_action(
            "Executing",
            format!(
                "common custom command {}",
                command_name.log_color_highlight(),
            ),
        );
        let _indent = LogIndent::new();

        for step in &command.value {
            if let Err(error) = execute_external_command(
                ctx,
                &command.source,
                step,
                false,
                ctx.application().app_root_dir(),
            )
            .await
            {
                return Err(CustomCommandError::CommandError { error });
            }
        }
    }

    for component_name in ctx.application().component_names() {
        let component = &ctx.application().component(component_name);
        if let Some(custom_command) = component.custom_commands().get(command_name) {
            log_action(
                "Executing",
                format!(
                    "custom command {} for component {}",
                    command_name.log_color_highlight(),
                    component_name.as_str().log_color_highlight()
                ),
            );
            let _indent = LogIndent::new();

            for step in custom_command {
                let go_component = component.guest_language() == Some(GuestLanguage::Go);
                if let Err(error) = execute_external_command(
                    ctx,
                    component.component_dir(),
                    step,
                    go_component,
                    ctx.application().component_build_root(component_name),
                )
                .await
                {
                    return Err(CustomCommandError::CommandError { error });
                }
            }
        }
    }

    Ok(())
}

fn execute_quickjs_create(
    ctx: &BuildContext<'_>,
    base_build_dir: &Path,
    command: &GenerateQuickJSCrate,
) -> anyhow::Result<()> {
    let base_build_dir = Utf8Path::from_path(base_build_dir).unwrap();
    let wit = base_build_dir.join(&command.wit);
    let generate_quickjs_crate = base_build_dir.join(&command.generate_quickjs_crate);

    let mut js_modules = Vec::new();
    let mut js_paths = Vec::new();
    for (name, spec) in &command.js_modules {
        let mode = if spec == "@composition" {
            EmbeddingMode::Composition
        } else if spec == "@slot" {
            EmbeddingMode::BinarySlot
        } else {
            let js = base_build_dir.join(spec);
            js_paths.push(js.clone().into_std_path_buf());
            EmbeddingMode::EmbedFile(js)
        };
        js_modules.push(JsModuleSpec {
            name: name.clone(),
            mode,
        });
    }

    new_task_up_to_date_check(ctx)
        .with_task_result_marker(GenerateQuickJSCrateCommandMarkerHash {
            build_dir: base_build_dir.as_std_path(),
            command,
        })?
        .with_sources(|| {
            std::iter::once(wit.as_std_path()).chain(js_paths.iter().map(|p| p.as_path()))
        })
        .with_targets(|| [&generate_quickjs_crate])
        .run_or_skip(
            || {
                log_action(
                    "Executing",
                    format!(
                        "WASM RQuickJS wrapper generator in directory {}",
                        base_build_dir.log_color_highlight()
                    ),
                );

                wasm_rquickjs::generate_wrapper_crate(
                    &wit,
                    &js_modules,
                    &generate_quickjs_crate,
                    command.world.as_deref(),
                )
            },
            || {
                log_skipping_up_to_date(format!(
                    "executing WASM RQuickJS wrapper generator in directory {}",
                    base_build_dir.log_color_highlight()
                ));
            },
        )
}

fn execute_quickjs_d_ts(
    ctx: &BuildContext<'_>,
    base_build_dir: &Path,
    command: &GenerateQuickJSDTS,
) -> anyhow::Result<()> {
    let base_build_dir = Utf8Path::from_path(base_build_dir).unwrap();
    let wit = &base_build_dir.join(&command.wit);
    let generate_quickjs_dts = &base_build_dir.join(&command.generate_quickjs_dts);

    new_task_up_to_date_check(ctx)
        .with_task_result_marker(GenerateQuickJSDTSCommandMarkerHash {
            build_dir: base_build_dir.as_std_path(),
            command,
        })?
        .with_sources(|| [&wit])
        .with_targets(|| [&generate_quickjs_dts])
        .run_or_skip(
            || {
                log_action(
                    "Executing",
                    format!(
                        "WASM RQuickJS d.ts generator in directory {}",
                        base_build_dir.log_color_highlight()
                    ),
                );

                wasm_rquickjs::generate_dts(wit, generate_quickjs_dts, command.world.as_deref())
                    .context("Failed to generate QuickJS DTS")
                    .map(|_| ())
            },
            || {
                log_skipping_up_to_date(format!(
                    "executing WASM RQuickJS d.ts generator in directory {}",
                    base_build_dir.log_color_highlight()
                ));
            },
        )
}

/// Runs one external command. `go_component` says whether it belongs to a Go
/// component: only then is `go` the managed toolchain and the component's
/// `go.mod` tidied first; anywhere else `go` is whatever is on `PATH`.
async fn execute_external_command(
    ctx: &BuildContext<'_>,
    base_command_dir: &Path,
    command: &app_raw::ExternalCommand,
    go_component: bool,
    build_root: &Path,
) -> anyhow::Result<()> {
    let app_root_dir = ctx.application().app_root_dir();

    let build_dir = command
        .dir
        .as_ref()
        .map(|dir| base_command_dir.join(dir))
        .unwrap_or_else(|| base_command_dir.to_path_buf());

    let (sources, targets, missing_target) = {
        if !command.sources.is_empty() && !command.targets.is_empty() {
            let mut targets = Vec::new();
            let mut missing_target = false;
            for pattern in &command.targets {
                let matches = fs::compile_and_collect_globs(
                    app_root_dir,
                    &build_dir,
                    std::slice::from_ref(pattern),
                )?;
                missing_target |= matches.is_empty();
                targets.extend(matches);
            }
            (
                fs::compile_and_collect_globs_with_expanders(
                    app_root_dir,
                    &build_dir,
                    &command.sources,
                    &[fs::GlobExpander::TsConfigInclude],
                )?,
                targets,
                missing_target,
            )
        } else {
            (vec![], vec![], false)
        }
    };

    new_task_up_to_date_check(ctx)
        .with_task_result_marker(ResolvedExternalCommandMarkerHash {
            build_dir: &build_dir,
            command,
        })?
        .with_skip_check(missing_target)
        .with_sources(|| sources)
        .with_targets(|| targets)
        .run_async_or_skip(
            || async {
                log_action(
                    "Executing",
                    format!(
                        "external command '{}' in directory {}",
                        command.command.log_color_highlight(),
                        build_dir.log_color_highlight()
                    ),
                );

                if !std::fs::exists(&build_dir)? {
                    log_action(
                        "Creating",
                        format!("directory {}", build_dir.log_color_highlight()),
                    );
                    std::fs::create_dir_all(&build_dir)?
                }

                if !command.rmdirs.is_empty() {
                    let _ident = LogIndent::new();
                    for dir in &command.rmdirs {
                        let dir = build_dir.join(dir);
                        fs::delete_logged("directory", &dir)?;
                    }
                }

                if !command.mkdirs.is_empty() {
                    let _ident = LogIndent::new();
                    for dir in &command.mkdirs {
                        let dir = build_dir.join(dir);
                        if !std::fs::exists(&dir)? {
                            log_action(
                                "Creating",
                                format!("directory {}", dir.log_color_highlight()),
                            );
                            std::fs::create_dir_all(dir)?
                        }
                    }
                }

                let command_tokens = shlex::split(&command.command).ok_or_else(|| {
                    anyhow::anyhow!("Failed to parse external command: {}", command.command)
                })?;
                if command_tokens.is_empty() {
                    return Err(anyhow!("Empty command!"));
                }

                ensure_common_deps_for_tool(
                    ctx,
                    command_tokens[0].as_str(),
                    &build_dir,
                    go_component,
                    build_root,
                )
                .await?;

                // In a Go component `go` is the managed toolchain, not whatever is on PATH.
                let go_toolchain = if go_component
                    && normalized_program_name(command_tokens[0].as_str()) == "go"
                {
                    Some(ensure_go_toolchain(ctx.application_config()).await?)
                } else {
                    None
                };

                let mut process = match &go_toolchain {
                    Some(toolchain) => {
                        let mut process = Command::new(&toolchain.go);
                        process.args(command_tokens.iter().skip(1));
                        process
                    }
                    None => {
                        let resolved_command = resolve_command_for_execution(
                            command_tokens[0].as_str(),
                            Some(&build_dir),
                        )?;
                        let mut process = Command::new(resolved_command.program);
                        process
                            .args(resolved_command.prefix_args)
                            .args(command_tokens.iter().skip(1));
                        process
                    }
                };

                process.current_dir(&build_dir).envs(&command.env);

                if let Some(toolchain) = &go_toolchain {
                    apply_go_toolchain_env(&mut process, toolchain)?;
                }
                configure_external_command_env(&mut process, command_tokens[0].as_str(), ctx);

                process
                    .stream_and_run(external_command_display_name(&command_tokens[0]))
                    .await
            },
            || {
                log_skipping_up_to_date(format!(
                    "executing external command '{}' in directory {}",
                    command.command.log_color_highlight(),
                    build_dir.log_color_highlight()
                ));
            },
        )
        .await
}

fn external_command_display_name(command: &str) -> &str {
    command
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(command)
}

async fn ensure_common_deps_for_tool(
    ctx: &BuildContext<'_>,
    tool: &str,
    build_dir: &Path,
    go_component: bool,
    build_root: &Path,
) -> anyhow::Result<()> {
    let normalized = normalized_program_name(tool);
    match normalized.as_str() {
        "node" | "npx" => {
            let package_json_path = build_root.join("package.json");
            if !package_json_path.exists() {
                return Ok(());
            }

            let ensure_key = format!("node:{}", build_root.display());
            ctx.tools_with_ensured_common_deps()
                .ensure_common_deps_for_tool_once(&ensure_key, || async {
                    ensure_npm_dependencies(ctx, build_root).await
                })
                .await
        }
        "moon" | "moonx" => {
            let build_root = fs::absolute_lexical_path(build_root)?;
            let build_dir = fs::absolute_lexical_path(build_dir)?;
            let Some(moon_module_root) = build_dir
                .ancestors()
                .take_while(|dir| dir.starts_with(&build_root))
                .find(|dir| dir.join("moon.mod").exists())
            else {
                return Ok(());
            };

            let moon_module_root = moon_module_root.to_path_buf();
            let ensure_key = format!("moon:{}", moon_module_root.display());
            ctx.tools_with_ensured_common_deps()
                .ensure_common_deps_for_tool_once(&ensure_key, || async {
                    ensure_moon_dependencies(ctx, &moon_module_root).await
                })
                .await
        }
        "go" => {
            // Each Go component is its own module, rooted exactly at build_dir
            // (the componentDir), so there is no ancestor walk like moon needs.
            let go_mod_path = build_dir.join("go.mod");
            if !go_component || !go_mod_path.exists() {
                return Ok(());
            }

            let toolchain = ensure_go_toolchain(ctx.application_config()).await?;

            let module_root = build_dir.to_path_buf();
            let ensure_key = format!("go:{}", module_root.display());
            ctx.tools_with_ensured_common_deps()
                .ensure_common_deps_for_tool_once(&ensure_key, || async {
                    ensure_go_dependencies(ctx, &module_root, &toolchain).await
                })
                .await
        }
        _ => Ok(()),
    }
}

async fn ensure_npm_dependencies(
    ctx: &BuildContext<'_>,
    app_root_dir: &Path,
) -> anyhow::Result<()> {
    let package_json_path = app_root_dir.join("package.json");
    let package_lock_path = app_root_dir.join("package-lock.json");
    let node_modules_path = app_root_dir.join("node_modules");

    let package_json_hash = blake3::hash(&std::fs::read(&package_json_path)?)
        .to_hex()
        .to_string();
    let package_lock_hash = if package_lock_path.exists() {
        Some(
            blake3::hash(&std::fs::read(&package_lock_path)?)
                .to_hex()
                .to_string(),
        )
    } else {
        None
    };

    let marker = TaskResultMarker::new(
        &app_root_dir.join(ctx.application().task_result_marker_dir()),
        NpmInstallDepsMarkerHash {
            package_json_hash: &package_json_hash,
            package_lock_hash: package_lock_hash.as_deref(),
        },
    )?;

    if marker.is_up_to_date() && std::fs::exists(&node_modules_path)? {
        return Ok(());
    }

    if std::fs::exists(&node_modules_path)? {
        log_warn_action(
            "Detected",
            format!(
                "dependency changes, executing {}",
                "npm install".log_color_highlight()
            ),
        );
    } else {
        log_warn_action(
            "Detected",
            format!(
                "missing {}, executing {}",
                "node_modules".log_color_highlight(),
                "npm install".log_color_highlight()
            ),
        );
    }

    marker.result(run_npm_install(app_root_dir).await)
}

async fn run_npm_install(app_root_dir: &Path) -> anyhow::Result<()> {
    Command::new(which("npm")?)
        .args(["install"])
        .current_dir(app_root_dir)
        .stream_and_run("npm")
        .await
}

async fn ensure_moon_dependencies(
    ctx: &BuildContext<'_>,
    app_root_dir: &Path,
) -> anyhow::Result<()> {
    let manifest_path = app_root_dir.join("moon.mod");
    let mooncakes_path = app_root_dir.join(".mooncakes");

    let mut inputs = blake3::Hasher::new();
    inputs.update(&std::fs::read(&manifest_path)?);
    if let Some(workspace) = app_root_dir
        .ancestors()
        .map(|dir| dir.join("moon.work"))
        .find(|path| path.exists())
    {
        inputs.update(&std::fs::read(workspace)?);
    }
    let inputs_hash = inputs.finalize().to_hex().to_string();

    let marker = TaskResultMarker::new(
        &ctx.application().task_result_marker_dir(),
        MoonSyncDepsMarkerHash {
            moon_module_root: app_root_dir,
            inputs_hash: &inputs_hash,
        },
    )?;

    if marker.is_up_to_date() && std::fs::exists(&mooncakes_path)? {
        return Ok(());
    }

    if std::fs::exists(&mooncakes_path)? {
        log_warn_action(
            "Detected",
            format!(
                "dependency changes, executing {}",
                "moon tree --package --target wasm".log_color_highlight()
            ),
        );
    } else {
        log_warn_action(
            "Detected",
            format!(
                "missing {}, executing {}",
                ".mooncakes".log_color_highlight(),
                "moon tree --package --target wasm".log_color_highlight()
            ),
        );
    }

    marker.result(run_moon_sync(app_root_dir).await)
}

async fn run_moon_sync(app_root_dir: &Path) -> anyhow::Result<()> {
    // Package discovery synchronizes dependency sources without compiling them.
    // Code generation needs the SDK sources before the first build.
    Command::new(which("moon")?)
        .args(["tree", "--package", "--target", "wasm"])
        .current_dir(app_root_dir)
        .stream_and_run("moon")
        .await
}

async fn ensure_go_dependencies(
    ctx: &BuildContext<'_>,
    module_root: &Path,
    toolchain: &GoToolchain,
) -> anyhow::Result<()> {
    let go_sum_path = module_root.join("go.sum");
    let marker_dir = ctx.application().task_result_marker_dir();

    // `go mod tidy` rewrites go.mod (indirect requires, block form) and writes
    // go.sum, so the marker is checked against the CURRENT state but recorded
    // against the POST-tidy state — otherwise every build would see a changed
    // go.mod and re-run tidy forever. Tidy resolves requirements from the
    // sources too, so any change to them also invalidates it (see go_inputs).
    let go_mod_deps_marker = |root: &Path| -> anyhow::Result<TaskResultMarker> {
        let inputs_hash = go_inputs::tidy_inputs_hash(root);
        let go_mod_hash = blake3::hash(&std::fs::read(root.join("go.mod"))?)
            .to_hex()
            .to_string();
        let go_sum_hash = if root.join("go.sum").exists() {
            Some(
                blake3::hash(&std::fs::read(root.join("go.sum"))?)
                    .to_hex()
                    .to_string(),
            )
        } else {
            None
        };
        TaskResultMarker::new(
            &marker_dir,
            GoModDepsMarkerHash {
                go_module_root: root,
                go_mod_hash: &go_mod_hash,
                go_sum_hash: go_sum_hash.as_deref(),
                inputs_hash: &inputs_hash,
            },
        )
    };

    // Up to date only if go.sum exists too: componentize-go refuses to build
    // without it.
    if go_mod_deps_marker(module_root)?.is_up_to_date() && go_sum_path.exists() {
        return Ok(());
    }

    if go_sum_path.exists() {
        log_warn_action(
            "Detected",
            format!(
                "dependency changes, executing {}",
                "go mod tidy".log_color_highlight()
            ),
        );
    } else {
        log_warn_action(
            "Detected",
            format!(
                "missing {}, executing {}",
                "go.sum".log_color_highlight(),
                "go mod tidy".log_color_highlight()
            ),
        );
    }

    run_go_mod_tidy(module_root, toolchain).await?;

    // Record success against the post-tidy go.mod/go.sum so the next build skips.
    go_mod_deps_marker(module_root)?.result(Ok(()))
}

async fn run_go_mod_tidy(module_root: &Path, toolchain: &GoToolchain) -> anyhow::Result<()> {
    let mut command = Command::new(&toolchain.go);
    command.args(["mod", "tidy"]).current_dir(module_root);
    apply_go_toolchain_env(&mut command, toolchain)?;
    command.stream_and_run("go").await
}

/// Makes the managed toolchain the `go` that a command and everything it spawns
/// use: componentize-go looks up `go` on PATH, and `GOTOOLCHAIN=local` keeps Go
/// from switching to an unpatched release named by a `toolchain` directive.
fn apply_go_toolchain_env(command: &mut Command, toolchain: &GoToolchain) -> anyhow::Result<()> {
    let path = match std::env::var_os("PATH") {
        Some(path) => {
            let mut dirs = vec![toolchain.bin_dir.clone()];
            dirs.extend(std::env::split_paths(&path));
            std::env::join_paths(dirs)?
        }
        None => toolchain.bin_dir.clone().into_os_string(),
    };
    command.env("PATH", path);
    if std::env::var_os("GOTOOLCHAIN").is_none() {
        command.env("GOTOOLCHAIN", "local");
    }
    Ok(())
}

fn configure_external_command_env(command: &mut Command, executable: &str, ctx: &BuildContext<'_>) {
    let executable_name = Path::new(executable)
        .file_name()
        .and_then(|name| name.to_str());

    if let Some("cargo") = executable_name {
        apply_cargo_term_color_env(command, ctx.should_colorize())
    }
}

fn apply_cargo_term_color_env(command: &mut Command, should_colorize: bool) {
    if std::env::var_os("CARGO_TERM_COLOR").is_some() {
        return;
    }

    let color = if should_colorize { "always" } else { "never" };
    command.env("CARGO_TERM_COLOR", color);
}

#[cfg(test)]
mod tests {
    use super::check_python_dependencies;
    use camino::Utf8PathBuf;
    use test_r::test;

    fn check(dependencies: &str) -> anyhow::Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8PathBuf::try_from(dir.path().join("pyproject.toml")).unwrap();
        std::fs::write(&path, format!("[project]\nname = \"app\"\n{dependencies}")).unwrap();
        check_python_dependencies(&path)
    }

    fn error(dependencies: &str) -> String {
        format!("{:#}", check(dependencies).unwrap_err())
    }

    #[test]
    fn python_dependencies_may_name_only_the_sdk() {
        check("").unwrap();
        check("dependencies = []").unwrap();
        // PEP 503 normalizes the name; the version must be the exact pin.
        check("dependencies = [\"Golem_Py.SDK == 0.0.0\"]").unwrap();

        let message = error(
            "dependencies = [\"golem-py-sdk==0.0.0\", \"requests>=2\", \"golem-py-sdk-extra\"]",
        );
        assert!(
            message.contains("depends on `requests>=2`, `golem-py-sdk-extra`"),
            "{message}"
        );
        assert!(
            message.contains("cannot contain third-party packages"),
            "{message}"
        );

        for requirement in ["golem-py-sdk", "golem-py-sdk==9.9.9", "golem-py-sdk>=0.0.0"] {
            let message = error(&format!("dependencies = [\"{requirement}\"]"));
            assert!(
                message.contains(&format!(
                    "requires `{requirement}`, but this Golem CLI builds with `golem-py-sdk==0.0.0`"
                )),
                "{message}"
            );
        }

        let message = error("dependencies = \"golem-py-sdk==0.0.0\"");
        assert!(message.contains("is not a list"), "{message}");

        // A direct reference names another source for the SDK; its URL can
        // contain credentials, so the error omits it.
        let message = error(
            "dependencies = [\"golem-py-sdk @ git+https://TOKEN@host/sdk.git\", \
             \"requests[socks] @ https://user:pass@host/r.whl\"]",
        );
        assert!(
            message.contains("requires `golem-py-sdk @ <URL omitted>`"),
            "{message}"
        );
        assert!(!message.contains("TOKEN"), "{message}");
        let message = error("dependencies = [\"requests[socks] @ https://user:pass@host/r.whl\"]");
        assert!(
            message.contains("depends on `requests @ <URL omitted>`"),
            "{message}"
        );
        assert!(!message.contains("user:pass"), "{message}");
    }

    #[test]
    fn python_projects_cannot_declare_package_sources() {
        let pin = "dependencies = [\"golem-py-sdk==0.0.0\"]\n";
        for (source, expected) in [
            (
                "[tool.uv.sources]\ngolem-py-sdk = { path = \"../patched-sdk\" }\n",
                "`tool.uv.sources.golem-py-sdk`",
            ),
            (
                "[tool.uv.sources]\ngolem-py-sdk = { git = \"https://TOKENSENTINEL@example.invalid/sdk.git\" }\n",
                "`tool.uv.sources.golem-py-sdk`",
            ),
            (
                "[[tool.uv.index]]\nname = \"private\"\nurl = \"https://USERSENTINEL:PASSSENTINEL@packages.example.invalid/simple\"\n",
                "`tool.uv.index`",
            ),
            (
                "[tool.uv]\nfind-links = [\"../wheels\"]\n",
                "`tool.uv.find-links`",
            ),
        ] {
            // Sources are rejected even when the project lists no dependencies.
            for dependencies in [pin, ""] {
                let message = error(&format!("{dependencies}{source}"));
                assert!(
                    message.contains(&format!("declares the package source {expected}, but")),
                    "{message}"
                );
                assert!(message.contains("set GOLEM_PYTHON_SDK_WHEEL"), "{message}");
                for value in [
                    "patched-sdk",
                    "wheels",
                    "example.invalid",
                    "TOKENSENTINEL",
                    "USERSENTINEL",
                    "PASSSENTINEL",
                ] {
                    assert!(!message.contains(value), "{value} is in {message}");
                }
            }
        }
        check(&format!("{pin}[tool.uv]\ndev-dependencies = []\n")).unwrap();
    }
}

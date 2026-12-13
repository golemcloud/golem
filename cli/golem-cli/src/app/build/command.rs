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
    GenerateQuickJSCrateCommandMarkerHash, GenerateQuickJSDTSCommandMarkerHash,
    GoModDepsMarkerHash, InjectToPrebuiltQuickJsCommandMarkerHash, MoonSyncDepsMarkerHash,
    NpmInstallDepsMarkerHash, PreinitializeJsCommandMarkerHash, ResolvedExternalCommandMarkerHash,
    TaskResultMarker,
};
use crate::app::build::up_to_date_check::new_task_up_to_date_check;
use crate::app::context::BuildContext;
use crate::app::error::CustomCommandError;
use crate::fs;
use crate::log::{LogColorize, LogIndent, log_action, log_skipping_up_to_date, log_warn_action};
use crate::model::app_raw;
use crate::model::app_raw::{
    GenerateQuickJSCrate, GenerateQuickJSDTS, InjectToPrebuiltQuickJs, PreinitializeJs,
};
use crate::model::language::GuestLanguage;
use crate::process::{
    CommandExt, ExitStatusExt, normalized_program_name, resolve_command_for_execution, which,
};
use anyhow::{Context as AnyhowContext, anyhow};
use camino::Utf8Path;
use golem_common::model::component::ComponentName;
use std::path::Path;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, BufReader};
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
            execute_external_command(ctx, &base_build_dir, external_command, go_component).await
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
            execute_preinitialize_js(ctx, &base_build_dir, command).await
        }
    }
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
    base_build_dir: &Path,
    command: &PreinitializeJs,
) -> anyhow::Result<()> {
    let base_build_dir = Utf8Path::from_path(base_build_dir).unwrap();
    let input = base_build_dir.join(&command.preinitialize_js);
    let output = base_build_dir.join(&command.into);

    new_task_up_to_date_check(ctx)
        .with_task_result_marker(PreinitializeJsCommandMarkerHash {
            build_dir: base_build_dir.as_std_path(),
            command,
        })?
        .with_sources(|| [&input])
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

                wasm_rquickjs::optimize_component_with_options(
                    &input,
                    &output,
                    "wizer-initialize",
                    &wasm_rquickjs::OptimizeOptions {
                        hostcall_fuel: Some(512 * 1024 * 1024),
                    },
                )
                .await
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
            if let Err(error) = execute_external_command(ctx, &command.source, step, false).await {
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
                if let Err(error) =
                    execute_external_command(ctx, component.component_dir(), step, go_component)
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
pub async fn execute_external_command(
    ctx: &BuildContext<'_>,
    base_command_dir: &Path,
    command: &app_raw::ExternalCommand,
    go_component: bool,
) -> anyhow::Result<()> {
    let app_root_dir = ctx.application().app_root_dir();

    let build_dir = command
        .dir
        .as_ref()
        .map(|dir| base_command_dir.join(dir))
        .unwrap_or_else(|| base_command_dir.to_path_buf());

    let (sources, mut targets) = {
        if !command.sources.is_empty()
            && (!command.targets.is_empty() || command.moonbit_artifact.is_some())
        {
            (
                fs::compile_and_collect_globs_with_expanders(
                    app_root_dir,
                    &build_dir,
                    &command.sources,
                    &[fs::GlobExpander::TsConfigInclude],
                )?,
                fs::compile_and_collect_globs(app_root_dir, &build_dir, &command.targets)?,
            )
        } else {
            (vec![], vec![])
        }
    };
    if let Some(destination) = &command.moonbit_artifact {
        targets.push(build_dir.join(destination));
    }

    new_task_up_to_date_check(ctx)
        .with_task_result_marker(ResolvedExternalCommandMarkerHash {
            build_dir: &build_dir,
            command,
        })?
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

                if let Some(destination) = &command.moonbit_artifact {
                    return stage_moonbit_artifact(&mut process, &build_dir.join(destination))
                        .await;
                }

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

pub async fn ensure_common_deps_for_tool(
    ctx: &BuildContext<'_>,
    tool: &str,
    build_dir: &Path,
    go_component: bool,
) -> anyhow::Result<()> {
    let normalized = normalized_program_name(tool);
    match normalized.as_str() {
        "node" | "npx" => {
            let package_json_path = ctx.application().app_root_dir().join("package.json");
            if !package_json_path.exists() {
                return Ok(());
            }

            let app_root_dir = ctx.application().app_root_dir().to_path_buf();
            ctx.tools_with_ensured_common_deps()
                .ensure_common_deps_for_tool_once("node", || async {
                    ensure_npm_dependencies(ctx, &app_root_dir).await
                })
                .await
        }
        "moon" | "moonx" => {
            let app_root_dir = fs::absolute_lexical_path(ctx.application().app_root_dir())?;
            let build_dir = fs::absolute_lexical_path(build_dir)?;
            let Some(moon_module_root) = build_dir
                .ancestors()
                .take_while(|dir| dir.starts_with(&app_root_dir))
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
        &ctx.application().task_result_marker_dir(),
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

async fn stage_moonbit_artifact(process: &mut Command, destination: &Path) -> anyhow::Result<()> {
    let mut child = process
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("Failed to start MoonBit artifact build")?;
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut artifact = None;
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let message: serde_json::Value = serde_json::from_str(&line)
            .context("Expected JSON output from moon build --output-json")?;
        if message["$message_type"] != "artifact" {
            if let Some(text) = message["message"].as_str() {
                crate::log::logln(format!(
                    "moon | {}:{}: {text}",
                    message["path"].as_str().unwrap_or_default(),
                    message["loc"].as_str().unwrap_or_default(),
                ));
                if let Some(context) = message["context"].as_str() {
                    crate::log::logln(context);
                }
            } else {
                crate::log::logln(format!("moon | {line}"));
            }
            continue;
        }
        let path = message["path"]
            .as_str()
            .map(std::path::PathBuf::from)
            .ok_or_else(|| anyhow!("MoonBit artifact message has no path"))?;
        anyhow::ensure!(
            path.is_absolute()
                && path
                    .extension()
                    .is_some_and(|extension| extension == "wasm"),
            "MoonBit build did not report an absolute Wasm artifact path: {}",
            path.display()
        );
        anyhow::ensure!(
            artifact.is_none(),
            "MoonBit build reported multiple artifacts; select exactly one package"
        );
        artifact = Some(path);
    }
    child.wait().await?.check_exit_status()?;
    let artifact = artifact.ok_or_else(|| anyhow!("MoonBit build reported no Wasm artifact; use --output-json and select a foreign-library package"))?;
    let source = tokio::fs::canonicalize(&artifact)
        .await
        .with_context(|| format!("Failed to locate MoonBit artifact {}", artifact.display()))?;
    if tokio::fs::canonicalize(destination).await.ok().as_ref() != Some(&source) {
        let bytes = tokio::fs::read(&source).await?;
        if !tokio::fs::read(destination)
            .await
            .is_ok_and(|existing| existing == bytes)
        {
            tokio::fs::create_dir_all(fs::parent_or_err(destination)?).await?;
            tokio::fs::write(destination, bytes)
                .await
                .with_context(|| {
                    format!(
                        "Failed to stage MoonBit artifact at {}",
                        destination.display()
                    )
                })?;
        }
    }
    Ok(())
}

async fn ensure_moon_dependencies(
    ctx: &BuildContext<'_>,
    app_root_dir: &Path,
) -> anyhow::Result<()> {
    let manifest_path = app_root_dir.join("moon.mod");
    let workspace_path = app_root_dir
        .ancestors()
        .map(|dir| dir.join("moon.work"))
        .find(|path| path.exists());
    let dependency_root = workspace_path
        .as_deref()
        .and_then(Path::parent)
        .unwrap_or(app_root_dir);
    let mooncakes_path = dependency_root.join(".mooncakes");
    let mut inputs = blake3::Hasher::new();
    inputs.update(&std::fs::read(&manifest_path)?);
    if let Some(workspace) = &workspace_path {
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
    // Resolve cached sources without requiring access to the registry.
    let moon = which("moon")?;
    let mut tree = Command::new(&moon);
    tree.args(["tree", "--package", "--target", "wasm"])
        .current_dir(app_root_dir);
    if tree.stream_and_wait_for_status("moon").await?.success() {
        return Ok(());
    }

    log_warn_action(
        "Warning:",
        "MoonBit dependency resolution failed; refreshing the registry before retrying",
    );
    // A missing or stale registry index can prevent dependency resolution.
    Command::new(&moon)
        .args(["update"])
        .current_dir(app_root_dir)
        .stream_and_run("moon")
        .await?;
    tree.stream_and_run("moon").await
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

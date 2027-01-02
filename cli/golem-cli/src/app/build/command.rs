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
use crate::app::build::plan::{BuildRequirement, CommonDependencies};
use crate::app::build::task_result_marker::{
    GenerateQuickJSCrateCommandMarkerHash, GenerateQuickJSDTSCommandMarkerHash,
    GoModDepsMarkerHash, InjectToPrebuiltQuickJsCommandMarkerHash, MoonSyncDepsMarkerHash,
    NpmDependencyInputs, NpmInstallDepsMarkerHash, PreinitializeJsCommandMarkerHash,
    ResolvedExternalCommandMarkerHash, TaskResultMarker,
};
use crate::app::context::BuildContext;
use crate::app::error::CustomCommandError;
use crate::fs;
use crate::log::{LogColorize, LogIndent, log_action, log_skipping_up_to_date, log_warn_action};
use crate::model::app_raw;
use crate::model::app_raw::{
    GenerateQuickJSCrate, GenerateQuickJSDTS, InjectToPrebuiltQuickJs, PreinitializeJs,
};
use crate::model::language::GuestLanguage;
use crate::process::{CommandExt, normalized_program_name, resolve_command_for_execution, which};
use anyhow::{Context as AnyhowContext, anyhow};
use camino::Utf8Path;
use golem_common::model::component::ComponentName;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use tokio::process::Command;
use wasm_rquickjs::{
    EmbeddingMode, GenerationTarget, JsModuleSpec, LazyModule, WrapperCrateOptions,
};

pub async fn execute_build_command(
    ctx: &BuildContext<'_>,
    component_name: &ComponentName,
    command: &app_raw::BuildCommand,
    requirements: &BTreeSet<BuildRequirement>,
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
                Some(requirements),
                ctx.application().component_build_root(component_name),
                None,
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
    }
}

fn read_lazy_modules(path: Option<&Utf8Path>) -> anyhow::Result<Vec<LazyModule>> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let json = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read lazy JS modules from {path}"))?;
    let modules: BTreeMap<String, String> = serde_json::from_str(&json)
        .with_context(|| format!("Failed to parse lazy JS modules from {path}"))?;
    Ok(modules
        .into_iter()
        .map(|(name, source)| LazyModule { name, source })
        .collect())
}

fn execute_inject_to_prebuilt_quick_js(
    ctx: &BuildContext<'_>,
    base_build_dir: &Path,
    command: &InjectToPrebuiltQuickJs,
) -> anyhow::Result<()> {
    let base_build_dir = Utf8Path::from_path(base_build_dir).unwrap();
    let base_wasm = base_build_dir.join(&command.inject_to_prebuilt_quickjs);
    let js_module = base_build_dir.join(&command.module);
    let lazy_modules = command
        .lazy_modules
        .as_ref()
        .map(|path| base_build_dir.join(path));
    let target = base_build_dir.join(&command.into);

    ctx.new_task_up_to_date_check()
        .with_task_result_marker(InjectToPrebuiltQuickJsCommandMarkerHash {
            build_dir: base_build_dir.as_std_path(),
            command,
        })?
        .with_sources(|| [&base_wasm, &js_module].into_iter().chain(&lazy_modules))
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

                wasm_rquickjs::inject_js_with_lazy_modules(
                    &base_wasm,
                    &target,
                    &[&js_source],
                    &read_lazy_modules(lazy_modules.as_deref())?,
                )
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
    let lazy_modules = command
        .lazy_modules
        .as_ref()
        .map(|path| base_build_dir.join(path));
    let output = base_build_dir.join(&command.into);

    ctx.new_task_up_to_date_check()
        .with_task_result_marker(PreinitializeJsCommandMarkerHash {
            build_dir: base_build_dir.as_std_path(),
            command,
        })?
        .with_sources(|| [&input, &js_module].into_iter().chain(&lazy_modules))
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
                let result = golem_component_host::javascript::preinitialize_js(
                    component_name,
                    &input,
                    &output,
                    source,
                    &read_lazy_modules(lazy_modules.as_deref())?,
                    Some(&ctx.application_context().js_compilation_cache_dir),
                    true,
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
    cancellation: &tokio_util::sync::CancellationToken,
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
            if let Err(error) = execute_custom_command_step(
                ctx,
                &command.source,
                step,
                false,
                ctx.application().app_root_dir(),
                cancellation,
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
                if let Err(error) = execute_custom_command_step(
                    ctx,
                    component.component_dir(),
                    step,
                    go_component,
                    ctx.application().component_build_root(component_name),
                    cancellation,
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

async fn execute_custom_command_step(
    ctx: &BuildContext<'_>,
    base_command_dir: &Path,
    command: &app_raw::ExternalCommand,
    go_component: bool,
    build_root: &Path,
    cancellation: &tokio_util::sync::CancellationToken,
) -> anyhow::Result<()> {
    let operation = ctx
        .application_context()
        .lock_application_for_writes(cancellation)
        .await?;
    execute_external_command(
        ctx,
        base_command_dir,
        command,
        go_component,
        None,
        build_root,
        Some(operation),
    )
    .await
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
            lazy: false,
        });
    }

    ctx.new_task_up_to_date_check()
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

                wasm_rquickjs::generate_wrapper_crate_with_options(
                    &wit,
                    &js_modules,
                    &generate_quickjs_crate,
                    command.world.as_deref(),
                    GenerationTarget::WasiP3,
                    &WrapperCrateOptions::default(),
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

    ctx.new_task_up_to_date_check()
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
    requirements: Option<&BTreeSet<BuildRequirement>>,
    build_root: &Path,
    mut custom_operation: Option<std::fs::File>,
) -> anyhow::Result<()> {
    let app_root_dir = ctx.application().app_root_dir();

    let build_dir = command
        .dir
        .as_ref()
        .map(|dir| base_command_dir.join(dir))
        .unwrap_or_else(|| base_command_dir.to_path_buf());

    let command_tokens = shlex::split(&command.command)
        .ok_or_else(|| anyhow!("Failed to parse external command: {}", command.command))?;
    let program = command_tokens.first().context("Empty command!")?;
    let preparation = common_dependencies_for_tool(program, &build_dir, go_component, build_root)?;
    let (sources, targets) = {
        if !command.sources.is_empty() && !command.targets.is_empty() {
            (
                fs::compile_and_collect_globs_with_expanders(
                    app_root_dir,
                    &build_dir,
                    &command.sources,
                    &[fs::GlobExpander::TsConfigSources],
                )?,
                fs::compile_and_collect_required_globs(app_root_dir, &build_dir, &command.targets)?,
            )
        } else {
            (vec![], vec![])
        }
    };

    let marker_source = || -> anyhow::Result<_> {
        Ok(ResolvedExternalCommandMarkerHash {
            build_dir: &build_dir,
            command,
            npm_dependencies: match &preparation {
                Some(CommonDependencies::Npm(root)) => Some(npm_dependency_inputs(root)?),
                _ => None,
            },
        })
    };
    let prepared_npm_inputs = std::sync::OnceLock::new();

    ctx.new_task_up_to_date_check()
        .with_task_result_marker(marker_source()?)?
        .with_sources(|| sources)
        .with_targets(|| targets)
        .run_async_or_skip_with_updated_inputs(
            async || {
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

                let preparation = common_dependencies_for_tool(
                    program, &build_dir, go_component, build_root,
                )?;
                if let Some(preparation) = &preparation {
                    if let Some(checked) = requirements {
                        anyhow::ensure!(
                            checked.iter().any(|requirement| matches!(
                                requirement,
                                BuildRequirement::Preparation { preparation: candidate } if candidate == preparation
                            )),
                            "Build command requires unchecked dependency preparation {preparation:?}"
                        );
                    } else {
                        super::check::check_requirement(
                            &BuildRequirement::Preparation { preparation: preparation.clone() },
                            ctx.application_config(),
                        )?;
                    }
                    ensure_common_dependencies(ctx, preparation).await?;
                }
                if let Some(CommonDependencies::Npm(root)) = &preparation {
                    // Record npm's input changes, not changes made by the user's command.
                    let _ = prepared_npm_inputs.set(npm_dependency_inputs(root)?);
                }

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

                // Standalone orchestration commands do not lock their child CLI invocations.
                // Commands declaring local writes retain the section through completion.
                if command.targets.is_empty()
                    && command.mkdirs.is_empty()
                    && command.rmdirs.is_empty()
                {
                    custom_operation.take();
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
            || {
                TaskResultMarker::new(
                    &ctx.application().task_result_marker_dir(),
                    ResolvedExternalCommandMarkerHash {
                        build_dir: &build_dir,
                        command,
                        npm_dependencies: prepared_npm_inputs.get().cloned(),
                    },
                )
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

pub(super) fn possible_common_dependencies_for_tool(
    tool: &str,
    build_dir: &Path,
    go_component: bool,
    build_root: &Path,
) -> anyhow::Result<Vec<CommonDependencies>> {
    let normalized = normalized_program_name(tool);
    Ok(match normalized.as_str() {
        "node" | "npx" => vec![CommonDependencies::Npm(build_root.to_path_buf())],
        "moon" | "moonx" => {
            let app_root_dir = fs::absolute_lexical_path(build_root)?;
            let build_dir = fs::absolute_lexical_path(build_dir)?;
            build_dir
                .ancestors()
                .take_while(|dir| dir.starts_with(&app_root_dir))
                .map(|root| CommonDependencies::Moon(root.to_path_buf()))
                .collect()
        }
        "go" if go_component => vec![CommonDependencies::Go(build_dir.to_path_buf())],
        _ => Vec::new(),
    })
}

fn common_dependencies_for_tool(
    tool: &str,
    build_dir: &Path,
    go_component: bool,
    build_root: &Path,
) -> anyhow::Result<Option<CommonDependencies>> {
    Ok(
        possible_common_dependencies_for_tool(tool, build_dir, go_component, build_root)?
            .into_iter()
            .find(|preparation| preparation.manifest().exists()),
    )
}

pub async fn ensure_common_deps_for_tool(
    ctx: &BuildContext<'_>,
    tool: &str,
    build_dir: &Path,
    go_component: bool,
    build_root: &Path,
) -> anyhow::Result<()> {
    match common_dependencies_for_tool(tool, build_dir, go_component, build_root)? {
        Some(preparation) => ensure_common_dependencies(ctx, &preparation)
            .await
            .map(|_| ()),
        None => Ok(()),
    }
}

async fn ensure_common_dependencies(
    ctx: &BuildContext<'_>,
    preparation: &CommonDependencies,
) -> anyhow::Result<bool> {
    match preparation {
        CommonDependencies::Npm(root) => {
            let ensure_key = format!("node:{}", root.display());
            ctx.tools_with_ensured_common_deps()
                .ensure_common_deps_for_tool_once(
                    &ensure_key,
                    || Ok(serde_json::to_string(&npm_dependency_inputs(root)?)?),
                    || async { ensure_npm_dependencies(ctx, root).await },
                )
                .await
        }
        CommonDependencies::Moon(root) => {
            let ensure_key = format!("moon:{}", root.display());
            ctx.tools_with_ensured_common_deps()
                .ensure_common_deps_for_tool_once(
                    &ensure_key,
                    || Ok(String::new()),
                    || async { ensure_moon_dependencies(ctx, root).await.map(|_| false) },
                )
                .await
        }
        CommonDependencies::Go(root) => {
            let toolchain = ensure_go_toolchain(ctx.application_config()).await?;
            let ensure_key = format!("go:{}", root.display());
            ctx.tools_with_ensured_common_deps()
                .ensure_common_deps_for_tool_once(
                    &ensure_key,
                    || Ok(String::new()),
                    || async {
                        ensure_go_dependencies(ctx, root, &toolchain)
                            .await
                            .map(|_| false)
                    },
                )
                .await
        }
    }
}

async fn ensure_npm_dependencies(
    ctx: &BuildContext<'_>,
    app_root_dir: &Path,
) -> anyhow::Result<bool> {
    let node_modules_path = app_root_dir.join("node_modules");
    let inputs = npm_dependency_inputs(app_root_dir)?;

    let marker = TaskResultMarker::new(
        &app_root_dir.join(ctx.application().task_result_marker_dir()),
        NpmInstallDepsMarkerHash { inputs: &inputs },
    )?;

    if marker.is_up_to_date() && std::fs::exists(&node_modules_path)? {
        return Ok(false);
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

    marker
        .run_async_with_updated_inputs(
            async || run_npm_install(app_root_dir).await,
            || {
                let inputs = npm_dependency_inputs(app_root_dir)?;
                TaskResultMarker::new(
                    &app_root_dir.join(ctx.application().task_result_marker_dir()),
                    NpmInstallDepsMarkerHash { inputs: &inputs },
                )
            },
        )
        .await?;
    Ok(true)
}

fn npm_dependency_inputs(root: &Path) -> anyhow::Result<NpmDependencyInputs> {
    let package_json_hash = blake3::hash(&std::fs::read(root.join("package.json"))?)
        .to_hex()
        .to_string();
    let package_lock_hash = match std::fs::read(root.join("package-lock.json")) {
        Ok(bytes) => Some(blake3::hash(&bytes).to_hex().to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let npmrc_hash = match std::fs::read(root.join(".npmrc")) {
        Ok(bytes) => Some(blake3::hash(&bytes).to_hex().to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    Ok(NpmDependencyInputs {
        package_json_hash,
        package_lock_hash,
        npmrc_hash,
    })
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

    marker
        .run_async(async || run_moon_sync(app_root_dir).await)
        .await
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
    let marker = go_mod_deps_marker(module_root)?;
    if marker.is_up_to_date() && go_sum_path.exists() {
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

    marker
        .run_async_with_updated_inputs(
            async || run_go_mod_tidy(module_root, toolchain).await,
            || go_mod_deps_marker(module_root),
        )
        .await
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

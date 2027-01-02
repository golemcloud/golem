// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1 (http://license.golem.cloud/LICENSE).

mod source_locations;

use self::source_locations::BundledModule;
use anyhow::{Context, anyhow};
use camino::Utf8Path;
use golem_common::model::component::ComponentName;
use golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache;
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::Path;
use std::time::SystemTime;
use wasm_rquickjs::OptimizeResult;

pub const JS_COMPILATION_CACHE_MAX_BYTES: u64 = 512 * 1024 * 1024;

/// Preinitializes the current JavaScript source in an unchanged guest template.
/// Only compiled native code is cached; each call initializes a fresh instance.
/// With `strip_core_names`, the output has no core Wasm `name` sections: trap backtraces show
/// function indexes, which `wasm-rquickjs decode-names` resolves with the name table extracted
/// from the output of the same call without it.
///
/// A failure names the component. When the initializer traps, the error keeps the guest's
/// diagnostics, such as a JavaScript exception and its stack, and the trap cause, such as
/// the qualified import that module-level code called. It drops the Wasm backtrace of the
/// guest runtime and the `unreachable` trap that follows a reported guest failure. Other
/// optimizer failures keep their original error.
pub async fn preinitialize_js(
    component_name: &ComponentName,
    input: &Utf8Path,
    output: &Utf8Path,
    source: String,
    cache_dir: Option<&Path>,
    strip_core_names: bool,
) -> anyhow::Result<OptimizeResult> {
    optimize_js(input, output, &[source], cache_dir, strip_core_names)
        .await
        .map_err(|error| preinitialization_error(component_name, error, None))
}

/// Like [`preinitialize_js`], for the bundled application in the file `module`.
///
/// When the initializer traps, the error also names the source files and lines of the JavaScript
/// stack with the source map in `<module>.map`. Sources are named relative to `app_root`.
pub async fn preinitialize_js_module(
    component_name: &ComponentName,
    input: &Utf8Path,
    output: &Utf8Path,
    module: &Utf8Path,
    app_root: &Path,
    cache_dir: Option<&Path>,
    strip_core_names: bool,
) -> anyhow::Result<OptimizeResult> {
    let sources = [std::fs::read_to_string(module)
        .with_context(|| format!("Failed to read JS module from {module}"))?];
    optimize_js(input, output, &sources, cache_dir, strip_core_names)
        .await
        .map_err(|error| {
            let module = BundledModule {
                path: module,
                source: &sources[0],
                app_root,
            };
            preinitialization_error(component_name, error, Some(module))
        })
}

async fn optimize_js(
    input: &Utf8Path,
    output: &Utf8Path,
    sources: &[String],
    cache_dir: Option<&Path>,
    strip_core_names: bool,
) -> anyhow::Result<OptimizeResult> {
    let engine_config = create_wasmtime_config_without_fs_cache();
    let cache_dir = if let Some(directory) = cache_dir {
        let directory = directory.to_path_buf();
        let prepared = tokio::task::spawn_blocking(move || {
            let directory = std::path::absolute(directory)?;
            std::fs::create_dir_all(&directory)?;
            Ok::<_, std::io::Error>(directory)
        })
        .await
        .context("Compilation cache preparation task failed")
        .and_then(|result| result.map_err(anyhow::Error::from));
        match prepared {
            Ok(directory) => Some(directory),
            Err(error) => {
                tracing::warn!(error = %error, "JavaScript compilation cache unavailable; compiling without cache");
                None
            }
        }
    } else {
        None
    };
    let cache_dir = cache_dir.as_deref();
    let cache_config = cache_dir.map(|directory| {
        let mut config = wasmtime::CacheConfig::new();
        config
            .with_directory(directory)
            .with_files_total_size_soft_limit(JS_COMPILATION_CACHE_MAX_BYTES);
        config
    });
    let result = wasm_rquickjs::optimize_component_with_options(
        input,
        output,
        "wizer-initialize",
        &wasm_rquickjs::OptimizeOptions {
            hostcall_fuel: Some(512 * 1024 * 1024),
            sources: Some(sources),
            engine_config: Some(&engine_config),
            cache_config: cache_config.as_ref(),
            strip_core_names,
        },
    )
    .await;
    if let Some(directory) = cache_dir {
        let directory = directory.to_path_buf();
        let cleanup = tokio::task::spawn_blocking(move || trim_compilation_cache(&directory)).await;
        if let Err(error) = cleanup
            .context("Compilation cache cleanup task failed")
            .and_then(|r| r)
        {
            tracing::warn!(error = %error, "Failed to trim JavaScript compilation cache");
        }
    }
    result
}

/// An application module that satisfies the guest slot of the agent and oplog processor templates
/// of TypeScript (default export), Effect and Scala (named exports). Initialization only evaluates
/// it.
const NAME_TABLE_STUB_APPLICATION: &str = r#"
export const golemAgent200Guest = {};
export const guest = golemAgent200Guest;
export const golemTool010Guest = {};
export const tool = golemTool010Guest;
export const toolMiddlewareGuest = {};
export const golemTool010ToolMiddlewareGuest = toolMiddlewareGuest;
export const saveSnapshot = {};
export const loadSnapshot = {};
export const oplogProcessor = {};
export default { guest, tool, toolMiddlewareGuest, saveSnapshot, loadSnapshot };
"#;

/// Extracts the name table of a JavaScript guest template, such as `agent_guest.wasm`.
///
/// It preinitializes the template like [`preinitialize_js`] with a stub application, keeping the
/// core names. The table depends only on the template, so `wasm-rquickjs decode-names` resolves the
/// trap frames of every application that the same optimizer preinitialized from it.
pub async fn template_name_table(
    template: &Utf8Path,
) -> anyhow::Result<wasm_rquickjs::names::ExtractedNames> {
    let directory = tempfile::tempdir().context("Failed to create a temporary directory")?;
    let named = Utf8Path::from_path(directory.path())
        .with_context(|| format!("Non-UTF-8 temporary path {}", directory.path().display()))?
        .join("named.wasm");
    preinitialize_js(
        &ComponentName("name-table:guest".to_string()),
        template,
        &named,
        NAME_TABLE_STUB_APPLICATION.to_string(),
        None,
        false,
    )
    .await?;
    let bytes = std::fs::read(&named).with_context(|| format!("Failed to read {named}"))?;
    wasm_rquickjs::names::extract(&bytes)
}

fn preinitialization_error(
    component_name: &ComponentName,
    error: anyhow::Error,
    module: Option<BundledModule<'_>>,
) -> anyhow::Error {
    let mut failed = format!("Failed to pre-initialize component {component_name}");
    if error.downcast_ref::<wasmtime::WasmBacktrace>().is_none() {
        return error.context(failed);
    }

    // The optimizer adds the guest's stderr tail as the outermost context.
    let guest_stderr = error
        .chain()
        .next()
        .map(ToString::to_string)
        .filter(|diagnostic| diagnostic.starts_with("Guest stderr"))
        .map(|diagnostic| {
            diagnostic
                .split_once('\n')
                .map_or("", |(_, stderr)| stderr)
                .trim()
                .to_string()
        })
        .filter(|diagnostic| !diagnostic.is_empty())
        .map(|diagnostic| match &module {
            Some(module) => {
                let resolved = module.resolve(&diagnostic);
                if let Some(location) = resolved.location {
                    failed = format!("{failed} at {location}");
                }
                resolved.text
            }
            None => diagnostic,
        });

    let root_cause = error.root_cause();
    let reported_abort = guest_stderr.is_some()
        && matches!(
            root_cause.downcast_ref::<wasmtime::Trap>(),
            Some(wasmtime::Trap::UnreachableCodeReached)
        );

    match (guest_stderr, reported_abort) {
        (Some(guest_stderr), true) => anyhow!("{failed}:\n{guest_stderr}"),
        (Some(guest_stderr), false) => anyhow!("{failed}: {root_cause}\n{guest_stderr}"),
        (None, _) => anyhow!("{failed}: {root_cause}"),
    }
}

fn trim_compilation_cache(directory: &Path) -> anyhow::Result<()> {
    // Wasmtime's background eviction has only a soft limit. Trim synchronously
    // after builds as well; concurrent compilation can temporarily exceed it.
    // Lock only maintenance, not compilation, so different apps build in parallel.
    let lock = std::fs::File::create(directory.with_extension("lock"))?;
    lock.lock()?;
    let mut entries = BTreeMap::new();
    let mut total = 0;
    for entry in walkdir::WalkDir::new(directory) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error)
                if error
                    .io_error()
                    .is_some_and(|e| e.kind() == ErrorKind::NotFound) =>
            {
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy();
        if name.starts_with('.') || name.contains(".wip-") || name.ends_with(".lock") {
            continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error)
                if error
                    .io_error()
                    .is_some_and(|e| e.kind() == ErrorKind::NotFound) =>
            {
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        total += metadata.len();
        let key = match name.strip_suffix(".stats") {
            Some(module) => entry.path().with_file_name(module),
            None => entry.path().to_path_buf(),
        };
        let (modified, size, paths) = entries
            .entry(key)
            .or_insert_with(|| (SystemTime::UNIX_EPOCH, 0, Vec::new()));
        // Cache hits update the stats file, not the compiled module.
        *modified = (*modified).max(metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH));
        *size += metadata.len();
        paths.push(entry.into_path());
    }
    if total > JS_COMPILATION_CACHE_MAX_BYTES {
        let mut entries: Vec<_> = entries.into_values().collect();
        entries.sort_by_key(|entry| entry.0);
        // Leave room for cache-worker metadata and concurrent publication.
        let target = JS_COMPILATION_CACHE_MAX_BYTES * 4 / 5;
        for (_, size, paths) in entries {
            for path in paths {
                match std::fs::remove_file(path) {
                    Ok(()) => (),
                    Err(error) if error.kind() == ErrorKind::NotFound => (),
                    Err(error) => return Err(error.into()),
                }
            }
            total -= size;
            if total <= target {
                break;
            }
        }
    }
    Ok(())
}

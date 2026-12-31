// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1 (http://license.golem.cloud/LICENSE).

use anyhow::{Context, ensure};
use camino::{Utf8Path, Utf8PathBuf};
use golem_common::model::component::ComponentName;
use golem_common::schema::agent::AgentTypeSchema;
use golem_component_host::extraction::extract_agent_type_schemas;
use golem_component_host::javascript::{
    JS_COMPILATION_CACHE_MAX_BYTES, preinitialize_js, template_name_table,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use test_r::{test, timeout};
use wasm_rquickjs::LazyModule;
use wasmtime::component::{
    Component, ComponentType, FutureReader, Lift, Linker, Resource, ResourceTable, ResourceType,
    Val,
};
use wasmtime::{Engine, Store};
use wasmtime_wasi::{IoCtx, IoData, IoView, WasiCtx, WasiCtxView, WasiView};

test_r::enable!();

struct GuestHost {
    table: ResourceTable,
    wasi: WasiCtx,
    io: IoCtx,
}

#[derive(Debug, ComponentType, Lift)]
#[component(record)]
struct Snapshot {
    payload: Vec<u8>,
    #[component(name = "mime-type")]
    mime_type: String,
}

impl IoView for GuestHost {
    fn table(&mut self) -> &mut ResourceTable {
        &mut self.table
    }

    fn io_ctx(&mut self) -> &mut IoCtx {
        &mut self.io
    }

    fn io_data(&mut self) -> IoData<'_> {
        IoData {
            table: &mut self.table,
            io_ctx: &mut self.io,
        }
    }
}

impl WasiView for GuestHost {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
            io_ctx: &mut self.io,
        }
    }
}

async fn snapshot_rejections(component: &Path, rejections: &[&str]) -> anyhow::Result<()> {
    let engine = Engine::new(&golem_common::wasmtime_config::create_wasmtime_config(
        false,
    ))?;
    let component = Component::from_file(&engine, component)?;
    let mut linker = Linker::<GuestHost>::new(&engine);
    wasmtime_wasi::p2::add_to_linker_async(&mut linker)?;
    wasmtime_wasi::p3::add_to_linker(&mut linker)?;
    // Effect reads the invocation's tracing context before running user effects.
    let mut context = linker.instance("golem:api/context@1.5.0")?;
    context.resource(
        "invocation-context",
        ResourceType::host::<()>(),
        |mut store, rep| {
            store
                .data_mut()
                .table
                .delete(Resource::<()>::new_own(rep))?;
            Ok(())
        },
    )?;
    context.func_wrap("current-context", |mut store, (): ()| {
        Ok((store.data_mut().table.push(())?,))
    })?;
    context.func_wrap(
        "[method]invocation-context.trace-id",
        |_, (_context,): (Resource<()>,)| Ok(("00000000000000000000000000000000".to_string(),)),
    )?;
    context.func_wrap(
        "[method]invocation-context.span-id",
        |_, (_context,): (Resource<()>,)| Ok(("0000000000000000".to_string(),)),
    )?;
    context.func_wrap(
        "[method]invocation-context.trace-context-headers",
        |_, (_context,): (Resource<()>,)| Ok((Vec::<(String, String)>::new(),)),
    )?;
    // The SDKs build the context of `initialize` from the caller and the cancel request.
    let mut invocation = linker.instance("golem:agent/invocation-context@2.0.0")?;
    invocation.func_new("caller", |_, _, _, results| {
        let anonymous = || Val::Variant("anonymous".into(), None);
        results[0] = Val::Record(vec![
            ("original".into(), anonymous()),
            ("immediate".into(), anonymous()),
            ("tokens".into(), Val::List(vec![])),
        ]);
        Ok(())
    })?;
    // No test requests a cancellation, so the future never resolves.
    invocation.func_wrap("cancel-requested", |mut store, (): ()| {
        let requested = std::future::pending::<wasmtime::Result<()>>();
        Ok((FutureReader::new(&mut store, requested)?,))
    })?;
    linker.define_unknown_imports_as_traps(&component)?;
    let (wasi, io) = WasiCtx::builder()
        .env("GOLEM_AGENT_TYPE", "JsGuestSmoke")
        .env("GOLEM_AGENT_ID", "12345678-1234-4234-8234-123456789abc")
        .inherit_stdout()
        .inherit_stderr()
        .build();
    let mut store = Store::new(
        &engine,
        GuestHost {
            table: ResourceTable::new(),
            wasi,
            io,
        },
    );
    store.set_fuel(u64::MAX)?;
    store.set_epoch_deadline(u64::MAX);
    let instance = linker.instantiate_async(&mut store, &component).await?;
    let (_, guest) = instance
        .get_export(&mut store, None, "golem:agent/guest@2.0.0")
        .context("missing guest")?;
    let (_, initialize) = instance
        .get_export(&mut store, Some(&guest), "initialize")
        .context("missing initialize")?;
    let initialize = instance
        .get_func(&mut store, initialize)
        .context("missing initialize function")?;
    // Dynamic values avoid assigning host resource types to unused schema capability cases.
    let constructor = Val::Record(vec![
        (
            "value-nodes".into(),
            Val::List(vec![Val::Variant(
                "record-value".into(),
                Some(Box::new(Val::List(vec![]))),
            )]),
        ),
        ("root".into(), Val::S32(0)),
    ]);
    let mut initialized = [Val::Bool(false)];
    initialize
        .call_async(
            &mut store,
            &[Val::String("JsGuestSmoke".into()), constructor],
            &mut initialized,
        )
        .await?;
    assert!(
        matches!(initialized[0], Val::Result(Ok(None))),
        "{initialized:?}"
    );
    let (_, snapshot) = instance
        .get_export(&mut store, None, "golem:api/save-snapshot@1.5.0")
        .context("missing save-snapshot")?;
    let (_, save) = instance
        .get_export(&mut store, Some(&snapshot), "save")
        .context("missing save")?;
    let save = instance
        .get_func(&mut store, save)
        .context("missing save function")?
        .typed::<(), (Result<Snapshot, String>,)>(&store)?;
    for expected in rejections {
        let (result,) = save.call_async(&mut store, ()).await?;
        assert_eq!(result.unwrap_err(), *expected);
    }
    // A later successful save on the same instance proves that no rejection trapped it.
    let (result,) = save.call_async(&mut store, ()).await?;
    let snapshot = result.map_err(|error| anyhow::anyhow!("unexpected decline: {error}"))?;
    assert_eq!(snapshot.mime_type, "application/octet-stream");
    assert!(snapshot.payload.ends_with(&[17, 43]));
    Ok(())
}

async fn smoke_test(
    guest: &Path,
    bundle: &Path,
    expected: &str,
    rejections: &[&str],
) -> anyhow::Result<()> {
    ensure!(
        std::fs::metadata(guest)
            .with_context(|| format!(
                "Missing JS guest {}; build its SDK agent template first",
                guest.display()
            ))?
            .len()
            > 0,
        "Empty JS guest: {}",
        guest.display()
    );
    let source = std::fs::read_to_string(bundle).with_context(|| {
        format!(
            "Failed to read JS bundle {}; run cargo make prepare-js-guest-tests",
            bundle.display()
        )
    })?;
    let directory = tempfile::tempdir()?;
    let injected = directory.path().join("injected.wasm");
    let initialized = directory.path().join("initialized.wasm");
    wasm_rquickjs::inject_js_into_component(
        Utf8Path::from_path(guest).context("Non-UTF-8 guest path")?,
        Utf8Path::from_path(&injected).context("Non-UTF-8 temporary path")?,
        &[&source],
    )?;
    let quick_agents = extract_agent_type_schemas(&injected, true, false).await?;
    assert_eq!(quick_agents.len(), 1);
    assert_eq!(quick_agents[0].type_name.0, "JsGuestSmoke");
    assert!(
        quick_agents[0]
            .description
            .starts_with(expected.trim_end_matches('0'))
    );
    assert_ne!(quick_agents[0].description, expected);
    golem_component_host::javascript::preinitialize_js(
        &ComponentName("js-guest:smoke".to_string()),
        Utf8Path::from_path(guest).context("Non-UTF-8 guest path")?,
        Utf8Path::from_path(&initialized).context("Non-UTF-8 temporary path")?,
        source,
        &[],
        None,
        true,
    )
    .await?;

    // Exercise the real discovery export with the production engine configuration.
    let agents = extract_agent_type_schemas(&initialized, true, false).await?;
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].type_name.0, "JsGuestSmoke");
    assert_eq!(agents[0].description, expected);
    snapshot_rejections(&initialized, rejections).await?;
    Ok(())
}

/// Preinitializes `source` in the TypeScript guest and returns the reported failure.
async fn preinitialization_failure(component: &str, source: &str) -> anyhow::Result<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let guest = root.join("sdks/ts/packages/golem-ts-sdk/wasm/agent_guest.wasm");
    ensure!(
        guest.is_file(),
        "Missing JS guest {}; build its SDK agent template first",
        guest.display()
    );
    let directory = tempfile::tempdir()?;
    let initialized = directory.path().join("initialized.wasm");
    let error = preinitialize_js(
        &ComponentName(component.to_string()),
        Utf8Path::from_path(&guest).context("Non-UTF-8 guest path")?,
        Utf8Path::from_path(&initialized).context("Non-UTF-8 temporary path")?,
        source.to_string(),
        &[],
        None,
        true,
    )
    .await
    .expect_err("preinitialization must fail");
    ensure!(
        !initialized.exists(),
        "a failed preinitialization wrote output"
    );
    Ok(format!("{error:#}"))
}

#[test]
#[timeout("120s")]
async fn module_level_host_call_names_import_and_component() -> anyhow::Result<()> {
    let text = preinitialization_failure(
        "js-guest:config-read",
        r#"import { getConfigValue } from 'golem:agent/host@2.0.0';
const metadata = { doc: undefined, aliases: [], examples: [], deprecated: undefined, role: undefined };
const graph = { typeNodes: [{ body: { tag: 'bool-type' }, metadata }], defs: [], root: 0 };
export default getConfigValue(['greeting'], graph);"#,
    )
    .await?;
    assert_eq!(
        text,
        "Failed to pre-initialize component js-guest:config-read: wizer pre-initialization \
         called unknown import `golem:agent/host@2.0.0#get-config-value` — this import is not \
         available during pre-initialization"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn module_level_throw_keeps_javascript_message_and_stack() -> anyhow::Result<()> {
    let text = preinitialization_failure(
        "js-guest:throw",
        "function loadSettings() { throw new TypeError('settings are missing'); }\n\
         export default loadSettings();",
    )
    .await?;
    assert!(
        text.starts_with("Failed to pre-initialize component js-guest:throw:\n"),
        "{text}"
    );
    assert!(
        text.contains("JavaScript error: TypeError: settings are missing\n"),
        "{text}"
    );
    assert!(text.contains("at loadSettings (user:"), "{text}");
    for noise in [
        "wasm backtrace",
        "agent_guest.wasm!",
        "unreachable",
        "panicked at",
        "RUST_BACKTRACE",
    ] {
        assert!(!text.contains(noise), "{noise:?} in:\n{text}");
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn guest_stderr_before_host_call_keeps_cause_and_stderr() -> anyhow::Result<()> {
    let text = preinitialization_failure(
        "js-guest:stderr-host-call",
        r#"import { getConfigValue } from 'golem:agent/host@2.0.0';
process.stderr.write('raw stderr line\n');
const metadata = { doc: undefined, aliases: [], examples: [], deprecated: undefined, role: undefined };
const graph = { typeNodes: [{ body: { tag: 'bool-type' }, metadata }], defs: [], root: 0 };
export default getConfigValue(['greeting'], graph);"#,
    )
    .await?;
    assert_eq!(
        text,
        "Failed to pre-initialize component js-guest:stderr-host-call: wizer pre-initialization \
         called unknown import `golem:agent/host@2.0.0#get-config-value` — this import is not \
         available during pre-initialization\nraw stderr line"
    );
    Ok(())
}

/// A top-level `await` suspends on async host work; an unavailable import names itself.
#[test]
#[timeout("120s")]
async fn module_level_await_names_async_import_and_component() -> anyhow::Result<()> {
    let text = preinitialization_failure(
        "js-guest:await-async-import",
        r#"import { beginCustomDurableInvocationAsync } from 'golem:durability/durability@1.6.0';
const metadata = { doc: undefined, aliases: [], examples: [], deprecated: undefined, role: undefined };
const graph = { typeNodes: [{ body: { tag: 'bool-type' }, metadata }], defs: [], root: 0 };
const value = { valueNodes: [{ tag: 'bool-value', val: true }], root: 0 };
export default await beginCustomDurableInvocationAsync('f', { graph, value }, { tag: 'read-local' });"#,
    )
    .await?;
    assert_eq!(
        text,
        "Failed to pre-initialize component js-guest:await-async-import: wizer pre-initialization \
         called unknown import `golem:durability/durability@1.6.0#begin-custom-durable-invocation-async` \
         — this import is not available during pre-initialization"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn non_trap_failure_keeps_original_error() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let input = Utf8Path::from_path(directory.path())
        .context("Non-UTF-8 temporary path")?
        .join("corrupt.wasm");
    let output = input.with_file_name("initialized.wasm");
    std::fs::write(&input, b"\0asm corrupt component")?;
    let sources = [String::new()];
    let original = wasm_rquickjs::optimize_component_with_options(
        &input,
        &output,
        "wizer-initialize",
        &wasm_rquickjs::OptimizeOptions {
            sources: Some(&sources),
            ..Default::default()
        },
    )
    .await
    .expect_err("a corrupt component must fail");
    let error = preinitialize_js(
        &ComponentName("js-guest:corrupt".to_string()),
        &input,
        &output,
        String::new(),
        &[],
        None,
        true,
    )
    .await
    .expect_err("a corrupt component must fail");
    assert_eq!(
        format!("{error:#}"),
        format!("Failed to pre-initialize component js-guest:corrupt: {original:#}")
    );
    Ok(())
}

fn bundle_directory(sdk: &str, fixture: &str) -> anyhow::Result<PathBuf> {
    let directory = std::env::var_os("GOLEM_JS_GUEST_BUNDLE_DIR").context(
        "GOLEM_JS_GUEST_BUNDLE_DIR is unset; run cargo make js-guest-tests to prepare and test fresh bundles",
    )?;
    Ok(PathBuf::from(directory).join(sdk).join(fixture))
}

fn bundle(sdk: &str) -> anyhow::Result<PathBuf> {
    Ok(bundle_directory(sdk, "smoke")?.join("smoke.mjs"))
}

/// The agent types that a split bundle declares with each build preset.
async fn discover_split_bundle(
    sdk: &str,
    fixture: &str,
    guest: &str,
) -> anyhow::Result<[Vec<AgentTypeSchema>; 2]> {
    let guest = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(guest);
    let guest = Utf8Path::from_path(&guest).context("Non-UTF-8 guest path")?;
    let bundle = bundle_directory(sdk, fixture)?;
    let source = std::fs::read_to_string(bundle.join("main.js"))?;
    let lazy_modules: Vec<_> = serde_json::from_str::<BTreeMap<String, String>>(
        &std::fs::read_to_string(bundle.join("main.chunks.json"))?,
    )?
    .into_iter()
    .map(|(name, source)| LazyModule { name, source })
    .collect();
    let directory = tempfile::tempdir()?;
    let directory = Utf8Path::from_path(directory.path()).context("Non-UTF-8 temporary path")?;
    let injected = directory.join("injected.wasm");
    let initialized = directory.join("initialized.wasm");
    wasm_rquickjs::inject_js_with_lazy_modules(guest, &injected, &[&source], &lazy_modules)?;
    preinitialize_js(
        &ComponentName(format!("js-guest:{sdk}-{fixture}")),
        guest,
        &initialized,
        source,
        &lazy_modules,
        None,
        true,
    )
    .await?;
    Ok([
        extract_agent_type_schemas(injected.as_std_path(), true, false).await?,
        extract_agent_type_schemas(initialized.as_std_path(), true, false).await?,
    ])
}

/// Dynamic imports of a split bundle work during top-level await: each module evaluates once, at
/// its `import()`, a nested import returns its namespace, and the failure of an optional module
/// stays catchable. A module that only a method imports does not evaluate during initialization.
async fn lazy_modules_test(sdk: &str, guest: &str) -> anyhow::Result<()> {
    for agents in discover_split_bundle(sdk, "lazy", guest).await? {
        assert_eq!(agents.len(), 1);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&agents[0].description)?,
            serde_json::json!({
                "names": ["b", "c"],
                "same": true,
                "optional": "optional dependency is unavailable",
                "evaluated": ["b", "c", "throws"],
            }),
        );
    }
    Ok(())
}

/// `listen()` registers a router after the application awaited a dynamic import.
#[test]
#[timeout("120s")]
async fn typescript_node_http_registration_with_lazy_modules() -> anyhow::Result<()> {
    let guest = "sdks/ts/packages/golem-ts-sdk/wasm/agent_guest.wasm";
    for agents in discover_split_bundle("ts", "lazy-node-http", guest).await? {
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].type_name.0, "LazyWeb");
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn typescript_lazy_modules() -> anyhow::Result<()> {
    lazy_modules_test("ts", "sdks/ts/packages/golem-ts-sdk/wasm/agent_guest.wasm").await
}

#[test]
#[timeout("120s")]
async fn effect_lazy_modules() -> anyhow::Result<()> {
    lazy_modules_test("effect", "sdks/effect/wasm/agent_guest.wasm").await
}

#[test]
#[timeout("120s")]
async fn typescript_guest() -> anyhow::Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    smoke_test(
        &root.join("sdks/ts/packages/golem-ts-sdk/wasm/agent_guest.wasm"),
        &bundle("ts")?,
        "TS initialized value: 41, clock: 0",
        &["save string rejection", "save Error rejection"],
    )
    .await
}

#[test]
#[timeout("120s")]
async fn effect_guest() -> anyhow::Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    smoke_test(
        &root.join("sdks/effect/wasm/agent_guest.wasm"),
        &bundle("effect")?,
        "Effect initialized value: 29, clock: 0",
        &[
            "save string rejection",
            "save Error rejection",
            "save defect",
        ],
    )
    .await
}

/// The table that `golem-js-name-table` makes from the TypeScript template with its stub
/// application resolves the trap frames of another application built from that template, whose
/// core names the build removed.
#[test]
#[timeout("300s")]
async fn template_name_table_decodes_stripped_application() -> anyhow::Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let template = Utf8PathBuf::from_path_buf(
        root.join("sdks/ts/packages/golem-ts-sdk/wasm/agent_guest.wasm"),
    )
    .unwrap();
    let source = std::fs::read_to_string(bundle("ts")?)?;
    let dir = tempfile::tempdir()?;
    let dir = Utf8Path::from_path(dir.path()).unwrap();
    let component = ComponentName("js-guest:names".to_string());
    let (stripped, named) = (dir.join("stripped.wasm"), dir.join("named.wasm"));

    let table = template_name_table(&template).await?;
    preinitialize_js(
        &component,
        &template,
        &stripped,
        source.clone(),
        &[],
        None,
        true,
    )
    .await?;
    preinitialize_js(&component, &template, &named, source, &[], None, false).await?;
    let stripped = std::fs::read(&stripped)?;

    assert_eq!(
        wasm_rquickjs::names::strip_core_names(&stripped)?,
        stripped,
        "the build must remove every core name section"
    );
    // The application's own names give the expected frame independently of the stub.
    let own_names: serde_json::Value =
        serde_json::from_slice(&wasm_rquickjs::names::extract(&std::fs::read(&named)?)?.table)?;
    let frame = own_names["modules"]
        .as_array()
        .context("no modules in the name table")?
        .iter()
        .enumerate()
        .find_map(|(module, names)| {
            names["functions"]
                .as_object()?
                .iter()
                .find(|(_, name)| *name == "JS_NewRuntime2")
                .map(|(function, _)| format!("{module}:{function}"))
        })
        .context("the named application has no JS_NewRuntime2")?;
    let decoded = wasm_rquickjs::names::decode(
        &stripped,
        &table.table,
        &table.digest.to_hex(),
        std::slice::from_ref(&frame),
    )?;
    assert_eq!(decoded, [format!("{frame} JS_NewRuntime2")]);
    Ok(())
}

#[test]
#[timeout("300s")]
async fn typescript_compilation_cache() -> anyhow::Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let guest = Utf8PathBuf::from_path_buf(
        root.join("sdks/ts/packages/golem-ts-sdk/wasm/agent_guest.wasm"),
    )
    .unwrap();
    let cache_test = ComponentName("js-guest:cache".to_string());
    let source = std::fs::read_to_string(bundle("ts")?)?;
    let edited = source.replace("TS initialized value:", "Edited TS initialized value:");
    assert_ne!(
        source, edited,
        "fixture must contain the description being edited"
    );
    let dir = tempfile::tempdir()?;
    let dir = Utf8Path::from_path(dir.path()).unwrap();
    let cache = dir.join("native-cache");
    let cold = dir.join("cold.wasm");
    let warm = dir.join("warm.wasm");
    let uncached = dir.join("uncached.wasm");
    let edited_cached = dir.join("edited-cached.wasm");
    let edited_uncached = dir.join("edited-uncached.wasm");

    let stats = preinitialize_js(
        &cache_test,
        &guest,
        &cold,
        source.clone(),
        &[],
        Some(cache.as_std_path()),
        true,
    )
    .await?
    .compilation_cache
    .unwrap();
    assert!(stats.misses > 0);
    let stats = preinitialize_js(
        &cache_test,
        &guest,
        &warm,
        source.clone(),
        &[],
        Some(cache.as_std_path()),
        true,
    )
    .await?
    .compilation_cache
    .unwrap();
    assert!(stats.hits > 0);
    assert_eq!(stats.misses, 0);
    assert!(
        preinitialize_js(
            &cache_test,
            &guest,
            &uncached,
            source.clone(),
            &[],
            None,
            true
        )
        .await?
        .compilation_cache
        .is_none()
    );
    assert_eq!(std::fs::read(&cold)?, std::fs::read(&warm)?);
    assert_eq!(std::fs::read(&cold)?, std::fs::read(&uncached)?);

    let blocked = dir.join("not-a-directory");
    std::fs::write(&blocked, "occupied")?;
    let fallback = dir.join("fallback.wasm");
    assert!(
        preinitialize_js(
            &cache_test,
            &guest,
            &fallback,
            source.clone(),
            &[],
            Some(blocked.as_std_path()),
            true
        )
        .await?
        .compilation_cache
        .is_none()
    );
    assert_eq!(std::fs::read(&fallback)?, std::fs::read(&uncached)?);

    let stats = preinitialize_js(
        &cache_test,
        &guest,
        &edited_cached,
        edited.clone(),
        &[],
        Some(cache.as_std_path()),
        true,
    )
    .await?
    .compilation_cache
    .unwrap();
    assert!(
        stats.hits > 0,
        "a JS edit must reuse compiled template code"
    );
    assert_eq!(stats.misses, 0);
    preinitialize_js(
        &cache_test,
        &guest,
        &edited_uncached,
        edited.clone(),
        &[],
        None,
        true,
    )
    .await?;
    assert_eq!(
        std::fs::read(&edited_cached)?,
        std::fs::read(&edited_uncached)?
    );
    let agents = extract_agent_type_schemas(edited_cached.as_std_path(), true, false).await?;
    assert_eq!(
        agents[0].description,
        "Edited TS initialized value: 41, clock: 0"
    );

    let parallel_a = dir.join("parallel-a.wasm");
    let parallel_b = dir.join("parallel-b.wasm");
    let (a, b) = tokio::join!(
        preinitialize_js(
            &cache_test,
            &guest,
            &parallel_a,
            source.clone(),
            &[],
            Some(cache.as_std_path()),
            true
        ),
        preinitialize_js(
            &cache_test,
            &guest,
            &parallel_b,
            edited,
            &[],
            Some(cache.as_std_path()),
            true
        ),
    );
    a?;
    b?;
    assert_eq!(std::fs::read(&parallel_a)?, std::fs::read(&uncached)?);
    assert_eq!(
        std::fs::read(&parallel_b)?,
        std::fs::read(&edited_uncached)?
    );

    let mut engine_config =
        golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache();
    engine_config.cranelift_opt_level(wasmtime::OptLevel::None);
    let mut cache_config = wasmtime::CacheConfig::new();
    cache_config.with_directory(cache.as_std_path());
    let sources = [source.clone()];
    let other_engine = dir.join("other-engine.wasm");
    let stats = wasm_rquickjs::optimize_component_with_options(
        &guest,
        &other_engine,
        "wizer-initialize",
        &wasm_rquickjs::OptimizeOptions {
            hostcall_fuel: Some(512 * 1024 * 1024),
            sources: Some(&sources),
            lazy_modules: &[],
            engine_config: Some(&engine_config),
            cache_config: Some(&cache_config),
            strip_core_names: false,
        },
    )
    .await?
    .compilation_cache
    .unwrap();
    assert!(stats.misses > 0, "different engine configuration must miss");

    // A damaged artifact is disposable: the build must recompile, not fail.
    for entry in walkdir::WalkDir::new(&cache) {
        let entry = entry?;
        if entry.file_type().is_file() {
            std::fs::write(entry.path(), [])?;
        }
    }
    let recovered = dir.join("recovered.wasm");
    let stats = preinitialize_js(
        &cache_test,
        &guest,
        &recovered,
        source,
        &[],
        Some(cache.as_std_path()),
        true,
    )
    .await?
    .compilation_cache
    .unwrap();
    assert!(stats.misses > 0);
    assert_eq!(std::fs::read(&recovered)?, std::fs::read(&uncached)?);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn compilation_cache_evicts_cold_entries_together() -> anyhow::Result<()> {
    use std::fs::{File, FileTimes};
    use std::time::{Duration, SystemTime};

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let guest = Utf8PathBuf::from_path_buf(
        root.join("sdks/ts/packages/golem-ts-sdk/wasm/agent_guest.wasm"),
    )
    .unwrap();
    let cache_test = ComponentName("js-guest:cache".to_string());
    let source = std::fs::read_to_string(bundle("ts")?)?;
    let directory = tempfile::tempdir()?;
    let directory = Utf8Path::from_path(directory.path()).unwrap();
    let cache = directory.join("native-cache");
    let output = directory.join("output.wasm");
    std::fs::create_dir(&cache)?;
    let now = SystemTime::now();
    for (name, module_age, stats_age) in [("hot", 40, 0), ("cold", 20, 10), ("recent", 1, 1)] {
        for (suffix, length, age) in [
            ("", 180 * 1024 * 1024, module_age),
            (".stats", 1, stats_age),
        ] {
            let file = File::create(cache.join(format!("{name}{suffix}")))?;
            file.set_len(length)?;
            file.set_times(FileTimes::new().set_modified(now - Duration::from_secs(age * 86400)))?;
        }
    }
    for name in ["entry.wip-123", ".cleanup.wip-123", "maintenance.lock"] {
        std::fs::write(cache.join(name), "in progress")?;
    }
    preinitialize_js(
        &cache_test,
        &guest,
        &output,
        source,
        &[],
        Some(cache.as_std_path()),
        true,
    )
    .await?;
    for name in [
        "hot",
        "hot.stats",
        "recent",
        "recent.stats",
        "entry.wip-123",
        ".cleanup.wip-123",
        "maintenance.lock",
    ] {
        assert!(cache.join(name).exists(), "must retain {name}");
    }
    assert!(!cache.join("cold").exists());
    assert!(!cache.join("cold.stats").exists());
    let size: u64 = walkdir::WalkDir::new(&cache)
        .into_iter()
        .map(|entry| {
            let entry = entry?;
            Ok::<_, anyhow::Error>(if entry.file_type().is_file() {
                entry.metadata()?.len()
            } else {
                0
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?
        .into_iter()
        .sum();
    assert!(size <= JS_COMPILATION_CACHE_MAX_BYTES * 4 / 5);
    Ok(())
}

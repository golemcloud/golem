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

use crate::model::agent::{AgentConfigSource, AgentError};
use crate::model::component_metadata::OplogProcessorConfigDeclaration;
use crate::model::parsed_function_name::ParsedFunctionName;
use crate::schema::agent::wit::{decode_agent_error_rejecting_quota_with, decode_agent_type, wire};
use crate::schema::agent::{AgentConfigDeclarationSchema, AgentTypeSchema};
use crate::schema::config::{
    PROCESSOR_CONFIG_MAX_BYTES, PROCESSOR_CONFIG_MAX_DEPTH, PROCESSOR_CONFIG_MAX_NODES,
};
use crate::schema::tool::validation::{validate_tool, validate_tool_middleware};
use crate::schema::tool::wit::tool_middleware_from_wit;
use crate::schema::tool::wit::wire as tool_wire;
use crate::schema::tool::{Tool, ToolMiddleware};
use crate::wasmtime_config::create_wasmtime_config;
use anyhow::anyhow;
use golem_schema::schema::SchemaValueStreamHandleRep;
use golem_schema::schema::wit::wire as schema_wire;
use golem_schema::schema::wit::{
    DecodeBudget, GraphDecoder, PermissionCardHandleDropper, PermissionCardHandleRep,
    QuotaTokenHandleDropper, QuotaTokenHandleRep, SecretHandleDropper, SecretHandleRep,
};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{debug, error, trace};
use wasmtime::component::types::{ComponentInstance, ComponentItem};
use wasmtime::component::{
    Component, Func, Instance, Linker, LinkerInstance, ResourceTable, ResourceType,
};
use wasmtime::{AsContextMut, Engine, Store, StoreLimits, StoreLimitsBuilder};
use wasmtime_wasi::cli::StdoutStream;
use wasmtime_wasi::p2::pipe;
use wasmtime_wasi::{IoCtx, IoData, IoView, WasiCtx, WasiCtxView, WasiView};
use wasmtime_wasi_http::{WasiHttpCtx, WasiHttpCtxView, WasiHttpView, default_hooks};

const AGENT_INTERFACE_NAME: &str = "golem:agent/guest@2.0.0";
const AGENT_FUNCTION_NAME: &str = "discover-agent-types";
const OPLOG_PROCESSOR_INTERFACE_PREFIX: &str = "golem:api/oplog-processor";
const TOOL_INTERFACE_NAME: &str = "golem:tool/guest@0.1.0";
const TOOL_FUNCTION_NAME: &str = "discover-tools";
const MIDDLEWARE_INTERFACE_NAME: &str = "golem:tool/tool-middleware-guest@0.1.0";
const MIDDLEWARE_FUNCTION_NAME: &str = "discover-tool-middlewares";
const PROCESSOR_DISCOVERY_FUEL: u64 = 1_000_000_000;
const PROCESSOR_DISCOVERY_MEMORY: usize = 256 * 1024 * 1024;
const PROCESSOR_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(30);

enum ComponentSource<'a> {
    Path(&'a Path),
    Bytes(&'a [u8]),
}

/// Agent, tool, and middleware metadata discovered in a single component
/// instantiation. A list is empty when its discovery interface is absent.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExtractedComponentMetadata {
    pub agent_types: Vec<AgentTypeSchema>,
    pub tools: Vec<Tool>,
    pub tool_middlewares: Vec<ToolMiddleware>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oplog_processor_config: Option<OplogProcessorConfigDeclaration>,
}

/// Extracts the agent types, tools, and middleware implemented by a WASM component
/// using a single component instantiation.
///
/// Agent types come from `golem:agent/guest.discover-agent-types`. When tool
/// extraction is enabled, `fail_on_missing_discover_method` requires at least
/// one agent, tool, or middleware discovery interface, so middleware-only components are
/// valid. Agent-type-only extraction still requires the agent interface.
/// Tools come from `golem:tool/guest.discover-tools` and are always optional:
/// components without the tool guest interface yield an empty tool list.
///
/// Returns the schema-native [`AgentTypeSchema`] and [`Tool`] models. This is
/// the canonical extraction path: it does not downgrade to the legacy
/// `AgentType`, so it preserves capability types (`QuotaToken`, `Secret`) and
/// rich scalars that the legacy schema model cannot represent.
pub async fn extract_component_metadata_with_streams(
    wasm_path: &Path,
    stdout: Option<impl StdoutStream + 'static>,
    stderr: Option<impl StdoutStream + 'static>,
    fail_on_missing_discover_method: bool,
    enable_fs_cache: bool,
) -> anyhow::Result<ExtractedComponentMetadata> {
    extract_component_metadata_impl(
        ComponentSource::Path(wasm_path),
        stdout,
        stderr,
        fail_on_missing_discover_method,
        enable_fs_cache,
        true,
    )
    .await
}

/// Same as [`extract_component_metadata_with_streams`], but inherits stdout and
/// stderr from the current process.
pub async fn extract_component_metadata(
    wasm_path: &Path,
    fail_on_missing_discover_method: bool,
    enable_fs_cache: bool,
) -> anyhow::Result<ExtractedComponentMetadata> {
    extract_component_metadata_with_streams(
        wasm_path,
        None::<pipe::MemoryOutputPipe>,
        None::<pipe::MemoryOutputPipe>,
        fail_on_missing_discover_method,
        enable_fs_cache,
    )
    .await
}

/// Same as [`extract_component_metadata`], but extracts metadata directly from
/// an in-memory component binary.
pub async fn extract_component_metadata_from_bytes(
    wasm_bytes: &[u8],
    fail_on_missing_discover_method: bool,
    enable_fs_cache: bool,
) -> anyhow::Result<ExtractedComponentMetadata> {
    extract_component_metadata_from_bytes_with_streams(
        wasm_bytes,
        None::<pipe::MemoryOutputPipe>,
        None::<pipe::MemoryOutputPipe>,
        fail_on_missing_discover_method,
        enable_fs_cache,
    )
    .await
}

pub async fn extract_component_metadata_from_bytes_with_streams(
    wasm_bytes: &[u8],
    stdout: Option<impl StdoutStream + 'static>,
    stderr: Option<impl StdoutStream + 'static>,
    fail_on_missing_discover_method: bool,
    enable_fs_cache: bool,
) -> anyhow::Result<ExtractedComponentMetadata> {
    extract_component_metadata_impl(
        ComponentSource::Bytes(wasm_bytes),
        stdout,
        stderr,
        fail_on_missing_discover_method,
        enable_fs_cache,
        true,
    )
    .await
}

async fn extract_component_metadata_impl(
    wasm: ComponentSource<'_>,
    stdout: Option<impl StdoutStream + 'static>,
    stderr: Option<impl StdoutStream + 'static>,
    fail_on_missing_discover_method: bool,
    enable_fs_cache: bool,
    include_tools: bool,
) -> anyhow::Result<ExtractedComponentMetadata> {
    let config = create_wasmtime_config(enable_fs_cache);
    let engine = Engine::new(&config)?;
    let mut linker: Linker<Host> = Linker::new(&engine);
    linker.allow_shadowing(true);

    wasmtime_wasi::p2::add_to_linker_with_options_async(
        &mut linker,
        &wasmtime_wasi::p2::bindings::LinkOptions::default(),
    )?;
    // WASI P3 interfaces are imported by components built against the newer
    // WASI snapshots (e.g. `wasi:cli/environment@0.3.0-rc-...`). The p2 linker
    // above only satisfies p2 imports; this adds the p3 ones so mixed
    // p2/p3 components instantiate cleanly.
    wasmtime_wasi::p3::add_to_linker(&mut linker)?;
    // `wasi:http` is not covered by either `wasmtime_wasi::p2::add_to_linker_*`
    // or `wasmtime_wasi::p3::add_to_linker`; the p2 http interfaces are added
    // explicitly here. P3 `wasi:http` — like every other import outside the
    // allowlist in `dynamic_import` — is satisfied by the mock instances
    // registered below, which fail loudly if actually invoked: agent
    // discovery must never perform real HTTP calls. Because shadowing is
    // allowed and `dynamic_import` runs after these static registrations,
    // the mocks take precedence for the interfaces they cover.
    wasmtime_wasi_http::p2::add_only_http_to_linker_async(&mut linker)?;

    let mut builder = WasiCtx::builder();

    if let Some(stdout) = stdout {
        builder.stdout(stdout);
    } else {
        builder.inherit_stdout();
    }

    if let Some(stderr) = stderr {
        builder.stderr(stderr);
    } else {
        builder.inherit_stderr();
    }

    // Language runtimes read the program name while they initialize, as in an executor Store;
    // extraction only has the component bytes, so it uses a fixed name.
    let (wasi, io) = builder.arg("component").env("RUST_BACKTRACE", "1").build();

    let host = Host {
        table: Arc::new(Mutex::new(ResourceTable::new())),
        wasi: Arc::new(Mutex::new(wasi)),
        io: Arc::new(Mutex::new(io)),
        wasi_http: WasiHttpCtx::new(),
        limits: StoreLimitsBuilder::new()
            .memory_size(PROCESSOR_DISCOVERY_MEMORY)
            .build(),
    };

    let component = match wasm {
        ComponentSource::Path(path) => Component::from_file(&engine, path)?,
        ComponentSource::Bytes(bytes) => Component::new(&engine, bytes)?,
    };
    let mut store = Store::new(&engine, host);
    store.set_epoch_deadline(u64::MAX);

    let mut linker_instance = linker.root();
    let component_type = component.component_type();
    let processor_interface = component_type.exports(&engine).find(|(name, _)| {
        let name = *name;
        name == OPLOG_PROCESSOR_INTERFACE_PREFIX
            || name.starts_with(&format!("{OPLOG_PROCESSOR_INTERFACE_PREFIX}@"))
    });
    if processor_interface.is_some() {
        store.set_fuel(PROCESSOR_DISCOVERY_FUEL)?;
        store.fuel_async_yield_interval(Some(100_000))?;
        store.limiter(|host| &mut host.limits);
    } else {
        store.set_fuel(u64::MAX)?;
    }
    for (name, item) in component_type.imports(&engine) {
        let name = name.to_string();
        match item.ty {
            ComponentItem::ComponentFunc(_) => {}
            ComponentItem::CoreFunc(_) => {}
            ComponentItem::Module(_) => {}
            ComponentItem::Component(_) => {}
            ComponentItem::ComponentInstance(ref inst) => {
                dynamic_import(&name, &engine, &mut linker_instance, inst)?;
            }
            ComponentItem::Type(_) => {}
            ComponentItem::Resource(_) => {}
        }
    }

    debug!("Instantiating component");
    let (instance, oplog_processor_config) = if let Some((interface, _)) = processor_interface {
        tokio::time::timeout(PROCESSOR_DISCOVERY_TIMEOUT, async {
            let instance = linker.instantiate_async(&mut store, &component).await?;
            let describe = find_exported_function(
                &mut store,
                &instance,
                interface,
                "describe-installation-config",
            )
            .ok_or_else(|| anyhow!("Oplog processor must export describe-installation-config"))?;
            let config = discover_processor_config(&mut store, describe).await?;
            Ok::<_, anyhow::Error>((instance, Some(config)))
        })
        .await
        .map_err(|_| anyhow!("Oplog processor config discovery timed out"))??
    } else {
        (
            linker.instantiate_async(&mut store, &component).await?,
            None,
        )
    };

    let agent_discover = find_exported_function(
        &mut store,
        &instance,
        AGENT_INTERFACE_NAME,
        AGENT_FUNCTION_NAME,
    );
    let tool_discover = include_tools
        .then(|| {
            find_exported_function(
                &mut store,
                &instance,
                TOOL_INTERFACE_NAME,
                TOOL_FUNCTION_NAME,
            )
        })
        .flatten();

    let middleware_discover = include_tools
        .then(|| {
            find_exported_function(
                &mut store,
                &instance,
                MIDDLEWARE_INTERFACE_NAME,
                MIDDLEWARE_FUNCTION_NAME,
            )
        })
        .flatten();

    if fail_on_missing_discover_method
        && oplog_processor_config.is_none()
        && agent_discover.is_none()
        && tool_discover.is_none()
        && middleware_discover.is_none()
    {
        let expected = if include_tools {
            format!(
                "Function {AGENT_FUNCTION_NAME} in interface {AGENT_INTERFACE_NAME}, {TOOL_FUNCTION_NAME} in interface {TOOL_INTERFACE_NAME}, or {MIDDLEWARE_FUNCTION_NAME} in interface {MIDDLEWARE_INTERFACE_NAME}"
            )
        } else {
            format!("Function {AGENT_FUNCTION_NAME} in interface {AGENT_INTERFACE_NAME}")
        };
        return Err(anyhow!("{expected} not found"));
    }

    let agent_types = if let Some(func) = agent_discover {
        discover_agent_types(&mut store, func).await?
    } else {
        Vec::new()
    };

    let tools = if let Some(func) = tool_discover {
        discover_tools(&mut store, func).await?
    } else {
        Vec::new()
    };

    let tool_middlewares = if let Some(func) = middleware_discover {
        discover_tool_middlewares(&mut store, func).await?
    } else {
        Vec::new()
    };

    Ok(ExtractedComponentMetadata {
        agent_types,
        tools,
        tool_middlewares,
        oplog_processor_config,
    })
}

/// Same as [`extract_component_metadata_with_streams`], but extracts only the
/// agent types: `golem:tool/guest.discover-tools` is not called, so invalid
/// tool metadata does not fail agent-type-only extraction.
pub async fn extract_agent_type_schemas_with_streams(
    wasm_path: &Path,
    stdout: Option<impl StdoutStream + 'static>,
    stderr: Option<impl StdoutStream + 'static>,
    fail_on_missing_discover_method: bool,
    enable_fs_cache: bool,
) -> anyhow::Result<Vec<AgentTypeSchema>> {
    let metadata: Pin<
        Box<dyn Future<Output = anyhow::Result<ExtractedComponentMetadata>> + Send + '_>,
    > = Box::pin(extract_component_metadata_impl(
        ComponentSource::Path(wasm_path),
        stdout,
        stderr,
        fail_on_missing_discover_method,
        enable_fs_cache,
        false,
    ));
    Ok(metadata.await?.agent_types)
}

/// Same as [`extract_agent_type_schemas_with_streams`], but inherits stdout and
/// stderr from the current process.
pub async fn extract_agent_type_schemas(
    wasm_path: &Path,
    fail_on_missing_discover_method: bool,
    enable_fs_cache: bool,
) -> anyhow::Result<Vec<AgentTypeSchema>> {
    extract_agent_type_schemas_with_streams(
        wasm_path,
        None::<pipe::MemoryOutputPipe>,
        None::<pipe::MemoryOutputPipe>,
        fail_on_missing_discover_method,
        enable_fs_cache,
    )
    .await
}

#[derive(wasmtime::component::ComponentType, wasmtime::component::Lift)]
#[component(record)]
struct InstallationConfigField {
    path: Vec<String>,
    #[component(name = "value-type")]
    value_type: schema_wire::TypeNodeIndex,
    #[component(name = "default-value")]
    default_value: Option<schema_wire::SchemaValueTree>,
}

#[derive(wasmtime::component::ComponentType, wasmtime::component::Lift)]
#[component(record)]
struct InstallationConfigSchema {
    schema: schema_wire::SchemaGraph,
    fields: Vec<InstallationConfigField>,
}

async fn discover_processor_config(
    store: &mut Store<Host>,
    func: Func,
) -> anyhow::Result<OplogProcessorConfigDeclaration> {
    let func = func.typed::<(), (InstallationConfigSchema,)>(&mut *store)?;
    let (description,) = func.call_async(&mut *store, ()).await?;
    decode_processor_config(description)
}

fn decode_processor_config(
    description: InstallationConfigSchema,
) -> anyhow::Result<OplogProcessorConfigDeclaration> {
    anyhow::ensure!(
        description.fields.len() < PROCESSOR_CONFIG_MAX_NODES,
        "Oplog processor config discovery exceeds the expanded size limit"
    );
    let budget = DecodeBudget::new(
        PROCESSOR_CONFIG_MAX_DEPTH,
        PROCESSOR_CONFIG_MAX_NODES,
        PROCESSOR_CONFIG_MAX_BYTES,
    );
    let decoder = GraphDecoder::new_bounded(&description.schema, &budget)?;
    let graph = decoder.decode_graph()?;
    let fields = description
        .fields
        .into_iter()
        .map(|field| {
            anyhow::ensure!(
                field.path.len() <= PROCESSOR_CONFIG_MAX_DEPTH,
                "Oplog processor config field path exceeds the nesting limit"
            );
            for segment in &field.path {
                budget.charge_bytes(segment.len() + 1)?;
            }
            Ok(AgentConfigDeclarationSchema {
                source: AgentConfigSource::Local,
                path: field.path,
                value_type: decoder.decode_type_at(field.value_type)?,
                default_value: field
                    .default_value
                    .as_ref()
                    .map(|value| budget.decode_value(value))
                    .transpose()?,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let declaration = OplogProcessorConfigDeclaration {
        schema: graph,
        fields,
    };
    declaration.validate()?;
    Ok(declaration)
}

async fn discover_agent_types(
    store: &mut Store<Host>,
    func: Func,
) -> anyhow::Result<Vec<AgentTypeSchema>> {
    let typed_func = func
        .typed::<(), (Result<Vec<wire::AgentType>, wire::AgentError>,)>(&mut *store)
        .map_err(|e| {
            anyhow::anyhow!(
        "The component's golem:agent/guest interface does not match the expected type signature. \
         This usually means the golem-rust (or golem-ts) SDK version used to build the component \
         is incompatible with this version of golem-cli. \
         Try updating the SDK dependency or setting GOLEM_RUST_PATH / GOLEM_TS_PACKAGES_PATH \
         to point to a compatible local SDK: {e}"
    )
        })?;
    let results = typed_func.call_async(&mut *store, ()).await?;

    match results.0 {
        Ok(results) => {
            let mut agent_types: Vec<AgentTypeSchema> = Vec::with_capacity(results.len());
            for wire_type in results {
                let schema = decode_agent_type(&wire_type)
                    .map_err(|e| anyhow!("Failed to decode discovered agent type: {e:?}"))?;
                schema.validate().map_err(|e| {
                    anyhow!("Invalid agent type returned by discover-agent-types: {e}")
                })?;
                agent_types.push(schema);
            }
            trace!("Discovered agent types: {:#?}", agent_types);
            Ok(agent_types)
        }
        Err(agent_error) => {
            let agent_error: AgentError =
                decode_agent_error_rejecting_quota_with(agent_error, store.data_mut())
                    .map_err(|e| anyhow!("Failed to decode discovered agent error: {e:?}"))?;
            error!("Error while discovering agent types: {agent_error}");
            Err(anyhow!(agent_error.to_string()))
        }
    }
}

async fn discover_tools(store: &mut Store<Host>, func: Func) -> anyhow::Result<Vec<Tool>> {
    let typed_func = func
        .typed::<(), (Result<Vec<tool_wire::Tool>, tool_wire::ToolError>,)>(&mut *store)
        .map_err(|e| {
            anyhow::anyhow!(
        "The component's golem:tool/guest interface does not match the expected type signature. \
         This usually means the golem-rust (or golem-ts) SDK version used to build the component \
         is incompatible with this version of golem-cli. \
         Try updating the SDK dependency or setting GOLEM_RUST_PATH / GOLEM_TS_PACKAGES_PATH \
         to point to a compatible local SDK: {e}"
    )
        })?;
    let results = typed_func.call_async(&mut *store, ()).await?;

    match results.0 {
        Ok(results) => {
            let mut tools: Vec<Tool> = Vec::with_capacity(results.len());
            for wire_tool in results {
                let tool = Tool::try_from(&wire_tool)
                    .map_err(|e| anyhow!("Failed to decode discovered tool: {e}"))?;
                if let Err(errors) = validate_tool(&tool) {
                    let errors = errors
                        .iter()
                        .map(|e| e.to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(match tool.name() {
                        Some(name) => {
                            anyhow!("Invalid tool `{name}` returned by discover-tools: {errors}")
                        }
                        None => anyhow!("Invalid tool returned by discover-tools: {errors}"),
                    });
                }
                tools.push(tool);
            }
            trace!("Discovered tools: {:#?}", tools);
            Ok(tools)
        }
        Err(tool_error) => {
            let message = format_wire_tool_error(&tool_error);
            error!("Error while discovering tools: {message}");
            Err(anyhow!(message))
        }
    }
}

async fn discover_tool_middlewares(
    store: &mut Store<Host>,
    func: Func,
) -> anyhow::Result<Vec<ToolMiddleware>> {
    let typed_func = func
        .typed::<(), (Result<Vec<tool_wire::ToolMiddleware>, tool_wire::ToolError>,)>(&mut *store)
        .map_err(|error| anyhow!("Middleware discovery has an invalid signature: {error}"))?;
    let (result,) = typed_func.call_async(&mut *store, ()).await?;
    result
        .map_err(|error| anyhow!(format_wire_tool_error(&error)))?
        .into_iter()
        .map(|wire| {
            let middleware = tool_middleware_from_wit(wire)
                .map_err(|error| anyhow!("Invalid discovered middleware: {error}"))?;
            validate_tool_middleware(&middleware).map_err(|errors| {
                anyhow!(
                    "Invalid middleware returned by discover-tool-middlewares: {}",
                    errors
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?;
            Ok(middleware)
        })
        .collect()
}

/// Renders a wire discovery error as a message.
/// Custom error payloads are not decoded: they are self-contained
/// `typed-schema-value`s that may reference host resources, which discovery
/// does not support.
fn format_wire_tool_error(error: &tool_wire::ToolError) -> String {
    match error {
        tool_wire::ToolError::InvalidToolName(name) => format!("invalid tool name `{name}`"),
        tool_wire::ToolError::InvalidCommandPath(path) => {
            format!("invalid command path `{}`", path.join(" "))
        }
        tool_wire::ToolError::InvalidInput(message) => format!("invalid input: {message}"),
        tool_wire::ToolError::ConstraintViolation(message) => {
            format!("constraint violation: {message}")
        }
        tool_wire::ToolError::InvalidResult(message) => format!("invalid result: {message}"),
        tool_wire::ToolError::CustomError(_) => "custom tool error".to_string(),
    }
}

fn find_exported_function(
    mut store: impl AsContextMut,
    instance: &Instance,
    interface_name: &str,
    function_name: &str,
) -> Option<Func> {
    let (_, exported_instance_id) = instance.get_export(&mut store, None, interface_name)?;
    let (_, func_id) =
        instance.get_export(&mut store, Some(&exported_instance_id), function_name)?;
    let func = instance.get_func(&mut store, func_id)?;
    Some(func)
}

#[derive(Clone)]
struct Host {
    pub table: Arc<Mutex<ResourceTable>>,
    pub wasi: Arc<Mutex<WasiCtx>>,
    pub io: Arc<Mutex<IoCtx>>,
    pub wasi_http: WasiHttpCtx,
    limits: StoreLimits,
}

impl IoView for Host {
    fn table(&mut self) -> &mut ResourceTable {
        Arc::get_mut(&mut self.table)
            .expect("ResourceTable is shared and cannot be borrowed mutably")
            .get_mut()
            .expect("ResourceTable mutex must never fail")
    }

    fn io_ctx(&mut self) -> &mut IoCtx {
        Arc::get_mut(&mut self.io)
            .expect("IoCtx is shared and cannot be borrowed mutably")
            .get_mut()
            .expect("IoCtx mutex must never fail")
    }

    fn io_data(&mut self) -> IoData<'_> {
        IoData {
            table: Arc::get_mut(&mut self.table)
                .expect("ResourceTable is shared and cannot be borrowed mutably")
                .get_mut()
                .expect("ResourceTable mutex must never fail"),
            io_ctx: Arc::get_mut(&mut self.io)
                .expect("IoCtx is shared and cannot be borrowed mutably")
                .get_mut()
                .expect("IoCtx mutex must never fail"),
        }
    }
}

impl WasiView for Host {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: Arc::get_mut(&mut self.wasi)
                .expect("WasiCtx is shared and cannot be borrowed mutably")
                .get_mut()
                .expect("WasiCtx mutex must never fail"),
            table: Arc::get_mut(&mut self.table)
                .expect("ResourceTable is shared and cannot be borrowed mutably")
                .get_mut()
                .expect("ResourceTable mutex must never fail"),
            io_ctx: Arc::get_mut(&mut self.io)
                .expect("IoCtx is shared and cannot be borrowed mutably")
                .get_mut()
                .expect("IoCtx mutex must never fail"),
        }
    }
}

impl WasiHttpView for Host {
    fn http(&mut self) -> WasiHttpCtxView<'_> {
        WasiHttpCtxView {
            ctx: &mut self.wasi_http,
            table: Arc::get_mut(&mut self.table)
                .expect("ResourceTable is shared and cannot be borrowed mutably")
                .get_mut()
                .expect("ResourceTable mutex must never fail"),
            hooks: default_hooks(),
        }
    }
}

impl QuotaTokenHandleDropper for Host {
    fn drop_quota_token_handle(
        &mut self,
        handle: wasmtime::component::Resource<QuotaTokenHandleRep>,
    ) {
        let _ = self.table().delete(handle);
    }
}

impl SecretHandleDropper for Host {
    fn drop_secret_handle(&mut self, handle: wasmtime::component::Resource<SecretHandleRep>) {
        let _ = self.table().delete(handle);
    }
}

impl PermissionCardHandleDropper for Host {
    fn drop_permission_card_handle(
        &mut self,
        handle: wasmtime::component::Resource<PermissionCardHandleRep>,
    ) {
        let _ = self.table().delete(handle);
    }
}

/// Whether the resource `resource_name` imported from interface
/// `interface_name` is the opaque `golem:core/types.quota-token`. It is matched
/// both at its defining interface and at the `golem:quota/types` interface that
/// re-exports (`use`s) it, so every linker instance binds it to the same host
/// resource type expected by the generated `wire` bindings.
fn is_quota_token_resource(interface_name: &str, resource_name: &str) -> bool {
    resource_name == "quota-token"
        && matches!(
            interface_name,
            "golem:core/types@2.0.0" | "golem:quota/types@1.5.0"
        )
}

/// Whether the resource `resource_name` imported from interface
/// `interface_name` is the opaque `golem:core/types.secret`. Like
/// `quota-token`, it can appear transitively inside schema value trees and must
/// use the same host resource representation as the generated wire bindings.
fn is_secret_resource(interface_name: &str, resource_name: &str) -> bool {
    resource_name == "secret"
        && matches!(
            interface_name,
            "golem:core/types@2.0.0"
                | "golem:secrets/types@0.1.0"
                | "golem:secrets/reveal@0.1.0"
                | "golem:secrets/disguise@0.1.0"
                | "golem:agent/durable-streams@2.0.0"
        )
}

fn is_schema_value_stream_resource(interface_name: &str, resource_name: &str) -> bool {
    interface_name == "golem:core/types@2.0.0" && resource_name == "schema-value-stream"
}

/// Whether the resource `resource_name` imported from interface
/// `interface_name` is the opaque `golem:core/types.permission-card`. Like
/// `secret`, it can appear transitively inside schema value trees and must use
/// the same host resource representation as the generated wire bindings.
fn is_permission_card_resource(interface_name: &str, resource_name: &str) -> bool {
    resource_name == "permission-card"
        && matches!(
            interface_name,
            "golem:core/types@2.0.0"
                | "golem:permissions/types@0.1.0"
                | "golem:permissions/inspect@0.1.0"
                | "golem:permissions/derive@0.1.0"
                | "golem:permissions/revoke@0.1.0"
                | "golem:permissions/wallet@0.1.0"
                | "golem:agent/host@2.0.0"
        )
}

fn dynamic_import(
    name: &str,
    engine: &Engine,
    root: &mut LinkerInstance<Host>,
    inst: &ComponentInstance,
) -> anyhow::Result<()> {
    if name.starts_with("wasi:cli")
        || name.starts_with("wasi:clocks")
        || name.starts_with("wasi:filesystem")
        || name.starts_with("wasi:io")
        || name.starts_with("wasi:random")
        || name.starts_with("wasi:sockets")
    {
        // These does not have to be mocked, we allow them through wasmtime-wasi
        Ok(())
    } else {
        let mut instance = root.instance(name)?;
        // (function_name, is_async) pairs to be mocked. Sync-ABI functions
        // are registered via `func_new_async`; async-ABI functions (declared
        // with `async` in WIT, lowered with `[async-lower]`) require
        // `func_new_concurrent` because the wasmtime typecheck verifies that
        // the host function's asyncness matches the component's.
        let mut functions: Vec<(ParsedFunctionName, bool)> = Vec::new();

        for (inner_name, inner_item) in inst.exports(engine) {
            let name = name.to_owned();
            let inner_name = inner_name.to_owned();

            match inner_item.ty {
                ComponentItem::ComponentFunc(fun) => {
                    let function_name = ParsedFunctionName::parse(format!(
                        "{name}.{{{inner_name}}}"
                    ))
                    .map_err(|err| anyhow!(format!("Unexpected linking error: {name}.{{{inner_name}}} is not a valid function name: {err}")))?;

                    functions.push((function_name, fun.async_()));
                }
                ComponentItem::CoreFunc(_) => {}
                ComponentItem::Module(_) => {}
                ComponentItem::Component(_) => {}
                ComponentItem::ComponentInstance(_) => {}
                ComponentItem::Type(_) => {}
                ComponentItem::Resource(_resource) => {
                    if is_quota_token_resource(&name, &inner_name) {
                        // The `quota-token` resource appears transitively in the
                        // `discover-agent-types` result type (via
                        // `agent-error` -> `typed-schema-value` ->
                        // `schema-value-tree` -> `quota-token-handle`). The host
                        // calls that export through the generated `wire` bindings,
                        // which map this resource to [`QuotaTokenHandleRep`]. The
                        // resource type registered here must use the same host
                        // type or `Func::typed` rejects the signature with a
                        // resource type mismatch. Agent discovery never produces
                        // or consumes real quota tokens, so a dummy registration
                        // with a no-op destructor is sufficient.
                        instance.resource(
                            &inner_name,
                            ResourceType::host::<QuotaTokenHandleRep>(),
                            |_store, _rep| Ok(()),
                        )?;
                    } else if is_secret_resource(&name, &inner_name) {
                        instance.resource(
                            &inner_name,
                            ResourceType::host::<SecretHandleRep>(),
                            |_store, _rep| Ok(()),
                        )?;
                    } else if is_schema_value_stream_resource(&name, &inner_name) {
                        instance.resource(
                            &inner_name,
                            ResourceType::host::<SchemaValueStreamHandleRep>(),
                            |_store, _rep| Ok(()),
                        )?;
                    } else if is_permission_card_resource(&name, &inner_name) {
                        instance.resource(
                            &inner_name,
                            ResourceType::host::<PermissionCardHandleRep>(),
                            |_store, _rep| Ok(()),
                        )?;
                    } else if &inner_name != "pollable"
                        && inner_name != "wasi-io-pollable"
                        && &inner_name != "input-stream"
                        && &inner_name != "output-stream"
                        && &inner_name != "incoming-value-async-body"
                        && &inner_name != "outgoing-value-body-async"
                    {
                        // TODO: figure out how to do this properly
                        instance.resource(
                            &inner_name,
                            ResourceType::host::<ResourceEntry>(),
                            |_store, _rep| Ok(()),
                        )?;
                    }
                }
            }
        }

        for (function_name, is_async) in functions {
            let function_name_for_closure = function_name.clone();
            let function_name_str = function_name.function.function_name();
            if is_async {
                instance.func_new_concurrent(
                    &function_name_str,
                    move |_accessor, _func_type, _params, _results| {
                        let function_name = function_name_for_closure.clone();
                        Box::pin(async move {
                            error!(
                                "External function called during component metadata discovery: {function_name}",
                            );
                            Err(wasmtime::Error::msg(format!(
                                "External function called during component metadata discovery: {function_name}"
                            )))
                        })
                    },
                )?;
            } else {
                instance.func_new_async(
                    &function_name_str,
                    move |_store, _func_type, _params, _results| {
                        let function_name = function_name_for_closure.clone();
                        Box::new(async move {
                            error!(
                                "External function called during component metadata discovery: {function_name}",
                            );
                            Err(wasmtime::Error::msg(format!(
                                "External function called during component metadata discovery: {function_name}"
                            )))
                        })
                    },
                )?;
            }
        }

        Ok(())
    }
}

#[allow(unused)]
struct ResourceEntry;

#[cfg(test)]
mod tests {
    use super::{
        ExtractedComponentMetadata, InstallationConfigField, InstallationConfigSchema,
        PROCESSOR_CONFIG_MAX_BYTES, PROCESSOR_CONFIG_MAX_DEPTH, decode_processor_config,
        schema_wire as wire,
    };
    use golem_schema::schema::wit::{DecodeError, encode_graph};
    use golem_schema::schema::{SchemaGraph, SchemaType};
    use test_r::test;

    #[test]
    fn processor_discovery_limits_wire_type_expansion() {
        for (levels, fanout, expected) in [
            (2, 2, None),
            (
                PROCESSOR_CONFIG_MAX_DEPTH,
                1,
                Some(DecodeError::ExpansionDepthLimit),
            ),
            (13, 2, Some(DecodeError::ExpansionSizeLimit)),
        ] {
            let mut graph = encode_graph(&SchemaGraph::anonymous(SchemaType::string())).unwrap();
            for child in 0..levels {
                graph.type_nodes.push(wire::SchemaTypeNode {
                    metadata: graph.type_nodes[0].metadata.clone(),
                    body: wire::SchemaTypeBody::TupleType(vec![child as _; fanout]),
                });
            }
            let declaration = decode_processor_config(InstallationConfigSchema {
                schema: graph,
                fields: vec![InstallationConfigField {
                    path: vec!["settings".into()],
                    value_type: levels as _,
                    default_value: None,
                }],
            });
            match expected {
                Some(expected) => assert_eq!(
                    declaration.unwrap_err().downcast::<DecodeError>().unwrap(),
                    expected
                ),
                None => assert_eq!(declaration.unwrap().fields.len(), 1),
            }
        }
    }

    #[test]
    fn processor_discovery_shares_budget_across_defaults() {
        let graph = encode_graph(&SchemaGraph::anonymous(SchemaType::string())).unwrap();
        let declaration = decode_processor_config(InstallationConfigSchema {
            schema: graph,
            fields: ["one", "two"]
                .into_iter()
                .map(|field| InstallationConfigField {
                    path: vec![field.into()],
                    value_type: 0,
                    default_value: Some(wire::SchemaValueTree {
                        root: 0,
                        value_nodes: vec![wire::SchemaValueNode::StringValue(
                            "x".repeat(PROCESSOR_CONFIG_MAX_BYTES / 2),
                        )],
                    }),
                })
                .collect(),
        });
        assert_eq!(
            declaration.unwrap_err().downcast::<DecodeError>().unwrap(),
            DecodeError::ExpansionSizeLimit
        );
    }

    #[test]
    fn deserializes_component_metadata_object() {
        let metadata: ExtractedComponentMetadata =
            serde_json::from_str(r#"{"agentTypes": [], "tools": [], "toolMiddlewares": []}"#)
                .unwrap();
        assert!(metadata.agent_types.is_empty());
        assert!(metadata.tools.is_empty());
        assert!(metadata.tool_middlewares.is_empty());
    }

    #[test]
    fn rejects_incomplete_component_metadata() {
        assert!(
            serde_json::from_str::<ExtractedComponentMetadata>(r#"{"agentTypes": []}"#).is_err()
        );
    }

    #[test]
    fn rejects_agent_type_array() {
        assert!(serde_json::from_str::<ExtractedComponentMetadata>("[]").is_err());
    }

    #[test]
    fn rejects_empty_object() {
        assert!(serde_json::from_str::<ExtractedComponentMetadata>("{}").is_err());
    }

    #[test]
    fn rejects_object_with_wrong_field_casing() {
        assert!(
            serde_json::from_str::<ExtractedComponentMetadata>(r#"{"agent_types": []}"#).is_err()
        );
    }

    #[test]
    fn serializes_as_camel_case_object() {
        let metadata = ExtractedComponentMetadata {
            agent_types: Vec::new(),
            tools: Vec::new(),
            tool_middlewares: Vec::new(),
            oplog_processor_config: None,
        };
        assert_eq!(
            serde_json::to_string(&metadata).unwrap(),
            r#"{"agentTypes":[],"tools":[],"toolMiddlewares":[]}"#
        );
    }
}

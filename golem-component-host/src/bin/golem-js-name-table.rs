// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1 (http://license.golem.cloud/LICENSE).

//! Writes the name table of a JavaScript guest template, such as `agent_guest.wasm` or
//! `oplog_processor_guest.wasm`.
//!
//! The `preinitializeJs` build step removes the core `name` sections, so trap backtraces of its
//! output show function indexes. This tool preinitializes the template the same way, keeping the
//! names, and writes the table that `wasm-rquickjs decode-names` resolves those indexes with. The
//! table depends only on the template, not on the application's JavaScript.

use anyhow::{Context, bail};
use camino::Utf8PathBuf;
use golem_component_host::javascript::preinitialize_js;
use golem_common::model::component::ComponentName;

/// An application module that satisfies the guest slot of the agent and oplog processor templates
/// of TypeScript (default export), Effect and Scala (named exports). Initialization only evaluates
/// it.
const STUB_APPLICATION: &str = r#"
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

#[allow(clippy::print_stdout, reason = "The tool reports the table digest on standard output")]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [guest, table] = args.as_slice() else {
        bail!("usage: golem-js-name-table <guest.wasm> <guest.names.json>");
    };
    let guest = Utf8PathBuf::from(guest);
    let table = Utf8PathBuf::from(table);
    let directory = tempfile::tempdir().context("Failed to create a temporary directory")?;
    let named = Utf8PathBuf::from_path_buf(directory.path().join("named.wasm"))
        .map_err(|path| anyhow::anyhow!("non-UTF-8 temporary path {}", path.display()))?;

    preinitialize_js(
        &ComponentName("name-table:guest".to_string()),
        &guest,
        &named,
        STUB_APPLICATION.to_string(),
        None,
        false,
    )
    .await?;
    let bytes = std::fs::read(&named).with_context(|| format!("Failed to read {named}"))?;
    let extracted = wasm_rquickjs::names::extract(&bytes)?;

    std::fs::write(&table, &extracted.table).with_context(|| format!("Failed to write {table}"))?;
    println!("{table}: BLAKE3 {}", extracted.digest.to_hex());
    Ok(())
}

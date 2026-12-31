// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1 (http://license.golem.cloud/LICENSE).

//! Writes the name table of a JavaScript guest template, such as `agent_guest.wasm` or
//! `oplog_processor_guest.wasm`.
//!
//! The `preinitializeJs` build step removes the core `name` sections, so trap backtraces of its
//! output show function indexes. `wasm-rquickjs decode-names` resolves those indexes with the
//! table that this tool writes. The table depends only on the template, not on the application's
//! JavaScript.

use anyhow::{Context, bail};
use camino::Utf8Path;
use golem_component_host::javascript::template_name_table;

#[allow(
    clippy::print_stdout,
    reason = "The tool reports the table digest on standard output"
)]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [template, table] = args.as_slice() else {
        bail!("usage: golem-js-name-table <guest.wasm> <guest.names.json>");
    };
    let extracted = template_name_table(Utf8Path::new(template)).await?;
    std::fs::write(table, &extracted.table).with_context(|| format!("Failed to write {table}"))?;
    println!("{table}: BLAKE3 {}", extracted.digest.to_hex());
    Ok(())
}

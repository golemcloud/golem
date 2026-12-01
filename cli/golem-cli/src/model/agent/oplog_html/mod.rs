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

use crate::model::agent::oplog::AgentOplogEntryView;
use crate::oplog_export::model::{OplogExportCoverage, OplogExportHeader, ReportEntry};
use anyhow::{Context, anyhow};
use serde::Serialize;
use std::io::Write;
use std::path::{Path, PathBuf};

/// The self-contained viewer page. It carries no external assets, so the generated file works
/// from a `file://` URL. The data document is embedded as JSON in a `<script type="application/json">`
/// element that the viewer reads on load.
const VIEWER_TEMPLATE: &str = include_str!("../oplog_viewer.html");
const DATA_PLACEHOLDER: &str = "__OPLOG_DATA__";
const TITLE_PLACEHOLDER: &str = "__OPLOG_TITLE__";

/// How the viewer page obtains its entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum OplogViewerMode {
    /// Every entry is embedded in the page.
    Static,
    /// The page loads entries page by page from the local viewer server
    /// (see `crate::command_handler::agent::oplog_serve`).
    Live,
    /// Every entry of an obfuscated export is embedded in the page.
    Export,
    /// The page loads obfuscated pages from the local viewer server.
    LiveExport,
}

/// The document embedded into the HTML oplog viewer. `entries` has the same shape as the
/// `agent.oplog` structured output documents, so the viewer can also load a `--format json` dump.
/// In live mode `entries` is empty and `from` and `query` are the initial position and server
/// query of the viewer.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OplogViewerDocument {
    pub mode: OplogViewerMode,
    pub agent_id: String,
    pub component_name: String,
    pub component_id: String,
    pub generated_at: String,
    pub cli_version: String,
    pub from: Option<u64>,
    pub query: Option<String>,
    /// Number of entries one page of the live API returns.
    pub page_size: u64,
    pub entries: Vec<AgentOplogEntryView>,
}

pub fn render_oplog_viewer_html(document: &OplogViewerDocument) -> anyhow::Result<String> {
    render_template(&document.agent_id, &serde_json::to_string(document)?)
}

/// The document of the served viewer of an obfuscated export. It holds no agent ID and no
/// component; the page shows the root reference of the header.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OplogLiveExportViewerDocument {
    pub mode: OplogViewerMode,
    pub header: OplogExportHeader,
    pub from: Option<u64>,
    pub query: Option<String>,
    pub page_size: u64,
}

pub fn render_oplog_live_export_viewer_html(
    document: &OplogLiveExportViewerDocument,
) -> anyhow::Result<String> {
    render_template(
        &document.header.root.label(),
        &serde_json::to_string(document)?,
    )
}

fn render_template(title: &str, json: &str) -> anyhow::Result<String> {
    let (prefix, suffix) = template_parts(title)?;
    Ok(format!("{prefix}{}{suffix}", escape_json_for_script(json)))
}

/// The template before the data placeholder, with the title, and the template after it. The
/// template is split before the title goes in, so a title that holds the data placeholder text
/// stays title text.
fn template_parts(title: &str) -> anyhow::Result<(String, &'static str)> {
    let split = VIEWER_TEMPLATE
        .find(DATA_PLACEHOLDER)
        .ok_or_else(|| anyhow!("the viewer template has no data placeholder"))?;
    Ok((
        VIEWER_TEMPLATE[..split].replacen(TITLE_PLACEHOLDER, &escape_html_text(title), 1),
        &VIEWER_TEMPLATE[split + DATA_PLACEHOLDER.len()..],
    ))
}

/// Writes the viewer page of an obfuscated export entry by entry into a temporary file next to
/// the target, and replaces the target only in [`OplogExportHtmlWriter::finish`]. A writer that is
/// dropped before `finish` deletes its temporary file and leaves the target unchanged.
pub struct OplogExportHtmlWriter {
    path: PathBuf,
    file: tempfile::NamedTempFile,
    suffix: &'static str,
    entries: usize,
}

#[cfg(unix)]
mod platform {
    use anyhow::Context;
    use std::path::Path;

    pub(super) fn temporary(parent: &Path) -> std::io::Result<tempfile::NamedTempFile> {
        tempfile::Builder::new()
            .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o666))
            .tempfile_in(parent)
    }

    pub(super) fn preserve_mode(file: &std::fs::File, path: &Path) -> anyhow::Result<()> {
        if let Ok(existing) = std::fs::metadata(path) {
            file.set_permissions(existing.permissions())
                .with_context(|| format!("failed to set the mode of {}", path.display()))?;
        }
        Ok(())
    }
}

#[cfg(not(unix))]
mod platform {
    use std::path::Path;

    pub(super) fn temporary(parent: &Path) -> std::io::Result<tempfile::NamedTempFile> {
        tempfile::NamedTempFile::new_in(parent)
    }

    pub(super) fn preserve_mode(_file: &std::fs::File, _path: &Path) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Creates the temporary file of an export to `path`, in the directory of `path`, and creates that
/// directory when it is missing. The file gets the mode that a plain write of `path` gives it. An
/// existing target keeps its mode. A new file gets 0666 under the umask, not the 0600 of a
/// temporary file. The export renames the file to `path` when it is complete.
pub(crate) fn export_temporary_file(path: &Path) -> anyhow::Result<tempfile::NamedTempFile> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
            parent.to_path_buf()
        }
        _ => PathBuf::from("."),
    };
    let file = platform::temporary(&parent)
        .with_context(|| format!("failed to create a temporary file in {}", parent.display()))?;
    platform::preserve_mode(file.as_file(), path)?;
    Ok(file)
}

impl OplogExportHtmlWriter {
    pub fn create(path: &Path, title: &str) -> anyhow::Result<Self> {
        let mut file = export_temporary_file(path)?;
        let (prefix, suffix) = template_parts(title)?;
        file.write_all(prefix.as_bytes())?;
        Ok(Self {
            path: path.to_path_buf(),
            file,
            suffix,
            entries: 0,
        })
    }

    fn write_json(&mut self, value: &impl Serialize) -> anyhow::Result<()> {
        let json = serde_json::to_string(value)?;
        self.file
            .write_all(escape_json_for_script(&json).as_bytes())?;
        Ok(())
    }

    pub fn header(&mut self, header: &OplogExportHeader) -> anyhow::Result<()> {
        self.file.write_all(br#"{"mode":"export","header":"#)?;
        self.write_json(header)?;
        self.file.write_all(br#","entries":["#)?;
        Ok(())
    }

    pub fn entry(&mut self, entry: &ReportEntry) -> anyhow::Result<()> {
        if self.entries > 0 {
            self.file.write_all(b",")?;
        }
        self.write_json(entry)?;
        self.entries += 1;
        Ok(())
    }

    /// Writes the coverage and the rest of the page, then replaces the target file.
    pub fn finish(mut self, coverage: &OplogExportCoverage) -> anyhow::Result<()> {
        self.file.write_all(br#"],"coverage":"#)?;
        self.write_json(coverage)?;
        self.file.write_all(b"}")?;
        self.file.write_all(self.suffix.as_bytes())?;
        self.file.as_file_mut().sync_all()?;
        self.file
            .persist(&self.path)
            .map_err(|error| anyhow!("failed to write {}: {}", self.path.display(), error.error))?;
        Ok(())
    }
}

/// Escapes the sequences that would terminate a `<script>` element or open a comment, using JSON
/// string escapes so the embedded document stays valid JSON.
fn escape_json_for_script(json: &str) -> String {
    json.replace("</", "<\\/").replace("<!--", "<\\u0021--")
}

fn escape_html_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests;
